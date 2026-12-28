mod kms;
mod screen;

use anyhow::{bail, ensure, Context, Result};
use lock_common::{
    display,
    local::Local,
    status,
    vt::{read_keys, Approval, LocalAuth},
};
use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn signals() -> Result<()> {
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = stop as *const () as usize;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if libc::sigaction(sig, &action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let usage =
        "usage: lock-greeter probe /dev/dri/cardN | lock /dev/dri/cardN /absolute/start-labwc";
    let operation = args.next().context(usage)?;
    if operation == "-h" || operation == "--help" {
        println!("{usage}");
        return Ok(());
    }
    let card = PathBuf::from(args.next().context(usage)?);
    let name = card.file_name().and_then(|s| s.to_str()).unwrap_or("");
    ensure!(
        card.parent() == Some(Path::new("/dev/dri"))
            && name
                .strip_prefix("card")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit())),
        "select a DRM primary node such as /dev/dri/card0"
    );
    if operation == "probe" && args.next().is_none() {
        return kms::probe(&card);
    }
    ensure!(operation == "lock", "{usage}");
    let launcher = PathBuf::from(args.next().context(usage)?);
    ensure!(args.next().is_none(), "{usage}");
    ensure!(launcher.is_absolute(), "launcher must be an absolute path");
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::geteuid() },
        "run the greeter as the non-root owner"
    );
    signals()?;
    let mut local_auth = LocalAuth::enrolled()?;
    let mut approval = Local::bind()?;
    let vt = kms::Vt::enter()?;
    let mut output = kms::Output::open(&card)?;
    let mut display = display::Display::bind(display::Mode::Passive)?;
    let mut ssh_hint = status::ssh_unlock_hint();
    let mut ip_lines = status::interface_addr_lines();
    let mut status_at = Instant::now();
    output.draw(
        &display,
        local_auth
            .as_ref()
            .and_then(LocalAuth::challenge)
            .as_deref(),
        local_auth.as_ref().map(LocalAuth::prompt).as_deref(),
        &ssh_hint,
        &ip_lines,
    )?;
    vt.check()?;
    approval.activate()?;
    while !STOP.load(Ordering::Relaxed) {
        vt.check()?;
        let mut redraw = false;
        let mut local_approval = false;
        if status_at.elapsed() >= Duration::from_secs(5) {
            let next_hint = status::ssh_unlock_hint();
            let next_ips = status::interface_addr_lines();
            if next_hint != ssh_hint || next_ips != ip_lines {
                ssh_hint = next_hint;
                ip_lines = next_ips;
                redraw = true;
            }
            status_at = Instant::now();
        }
        if let Some(auth) = &mut local_auth {
            let mut bytes = Zeroizing::new([0u8; 256]);
            match auth.input(read_keys(0, &mut bytes[..])?) {
                Approval::Accepted => local_approval = true,
                Approval::Redraw => redraw = true,
                Approval::Unchanged => {}
            }
            if !local_approval {
                match auth.poll() {
                    Approval::Accepted => local_approval = true,
                    Approval::Redraw => redraw = true,
                    Approval::Unchanged => {}
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(30));
        }
        if local_approval || approval.poll() {
            if let Some(auth) = &mut local_auth {
                auth.reset_throttle();
            }
            // Close both sockets and all DRM FDs before the launcher can start.
            drop(approval);
            drop(display);
            let restore = output.restore();
            drop(output);
            restore.context("cannot finish DRM handoff")?;
            vt.restore()?;
            if !STOP.load(Ordering::Relaxed) {
                return Err(Command::new(&launcher).exec()).context("exec session launcher");
            }
            break;
        }
        match display.poll(Instant::now()) {
            display::Update::Redraw => redraw = true,
            display::Update::Unchanged => {}
            display::Update::Close => bail!("display receiver failed; session not launched"),
        }
        if redraw {
            output.draw(
                &display,
                local_auth
                    .as_ref()
                    .and_then(LocalAuth::challenge)
                    .as_deref(),
                local_auth.as_ref().map(LocalAuth::prompt).as_deref(),
                &ssh_hint,
                &ip_lines,
            )?;
        }
    }
    Ok(())
}
