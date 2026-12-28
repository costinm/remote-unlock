use crate::screen;
use anyhow::{ensure, Context, Result};
use drm::{
    buffer::{Buffer, DrmFourcc},
    control::{connector, crtc, dumbbuffer::DumbBuffer, framebuffer, Device as _, ModeTypeFlags},
    Device as _,
};
use lock_common::display::Display;
use std::{
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsFd, BorrowedFd},
        unix::fs::{FileTypeExt, OpenOptionsExt},
    },
    path::Path,
};

struct Card(File);
impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl drm::Device for Card {}
impl drm::control::Device for Card {}

fn open(path: &Path, write: bool) -> Result<Card> {
    let file = OpenOptions::new()
        .read(true)
        .write(write)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    ensure!(
        file.metadata()?.file_type().is_char_device(),
        "not a DRM node"
    );
    Ok(Card(file))
}

pub fn probe(path: &Path) -> Result<()> {
    let card = open(path, false)?;
    println!("{}: read-only probe (no modeset)", path.display());
    for handle in card.resource_handles()?.connectors() {
        let info = card.get_connector(*handle, false)?;
        let modes: Vec<_> = info.modes().iter().map(|m| m.size()).collect();
        println!("{info}: {:?} {modes:?}", info.state());
    }
    Ok(())
}

pub struct Output {
    card: Card,
    connector: connector::Handle,
    previous: crtc::Info,
    previous_connector: bool,
    buffer: DumbBuffer,
    fb: framebuffer::Handle,
    changed: bool,
}

impl Output {
    pub fn open(path: &Path) -> Result<Self> {
        let card = open(path, true)?;
        card.acquire_master_lock().context(
            "acquire DRM master (requires an idle card and suitable device permissions)",
        )?;
        let resources = card.resource_handles()?;
        let mut connected = Vec::new();
        for handle in resources.connectors() {
            let output = card.get_connector(*handle, true)?;
            if output.state() == connector::State::Connected {
                connected.push(output);
            }
        }
        ensure!(
            connected.len() == 1,
            "prototype requires exactly one connected output"
        );
        let output = connected.pop().unwrap();
        let mode = *output
            .modes()
            .iter()
            .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
            .or_else(|| output.modes().first())
            .context("no display mode")?;
        let active = output
            .current_encoder()
            .map(|e| card.get_encoder(e))
            .transpose()?
            .and_then(|e| e.crtc());
        let mut selected = active;
        if selected.is_none() {
            'pick: for encoder in output.encoders() {
                let info = card.get_encoder(*encoder)?;
                for crtc in resources.filter_crtcs(info.possible_crtcs()) {
                    if card.get_crtc(crtc)?.mode().is_none() {
                        selected = Some(crtc);
                        break 'pick;
                    }
                }
            }
        }
        let previous = card.get_crtc(selected.context("no usable display controller")?)?;
        let (w, h) = mode.size();
        ensure!(
            (320..=7680).contains(&w) && (200..=4320).contains(&h),
            "unsupported display size {w}x{h}"
        );
        let buffer = card.create_dumb_buffer((w.into(), h.into()), DrmFourcc::Xrgb8888, 32)?;
        let fb = card.add_framebuffer(&buffer, 24, 32)?;
        // Initialize the framebuffer before exposing it to scanout.
        let mut this = Self {
            card,
            connector: output.handle(),
            previous,
            previous_connector: active.is_some(),
            buffer,
            fb,
            changed: false,
        };
        this.card
            .map_dumb_buffer(&mut this.buffer)?
            .as_mut()
            .fill(0);
        this.card
            .set_crtc(
                this.previous.handle(),
                Some(fb),
                (0, 0),
                &[this.connector],
                Some(mode),
            )
            .context("enable DRM scanout")?;
        this.changed = true;
        Ok(this)
    }

    pub fn draw(
        &mut self,
        display: &Display,
        challenge: Option<&str>,
        prompt: Option<&str>,
        ssh_hint: &str,
        ip_lines: &[String],
    ) -> Result<()> {
        let (w, h) = self.buffer.size();
        let pitch = self.buffer.pitch();
        let mut map = self.card.map_dumb_buffer(&mut self.buffer)?;
        screen::draw(
            map.as_mut(),
            w as usize,
            h as usize,
            pitch as usize,
            &display.url,
            display.connected(),
            &display.text,
            challenge,
            prompt,
            ssh_hint,
            ip_lines,
        )
    }

    pub fn restore(&mut self) -> io::Result<()> {
        if self.changed {
            let crtc = self.previous.handle();
            let saved = self.previous.framebuffer().zip(self.previous.mode());
            let restored = self.previous_connector
                && saved.is_some_and(|(fb, mode)| {
                    self.card
                        .set_crtc(
                            crtc,
                            Some(fb),
                            self.previous.position(),
                            &[self.connector],
                            Some(mode),
                        )
                        .is_ok()
                });
            if !restored {
                self.card.set_crtc(crtc, None, (0, 0), &[], None)?;
            }
            self.changed = false;
        }
        Ok(())
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        let _ = self.restore();
        let _ = self.card.destroy_framebuffer(self.fb);
        // Closing the card FD also releases the GEM object and any DRM master.
    }
}

const KDSETMODE: libc::Ioctl = 0x4b3a;
const KDGETMODE: libc::Ioctl = 0x4b3b;
const VT_GETSTATE: libc::Ioctl = 0x5603;
const KD_GRAPHICS: libc::c_int = 1;

pub struct Vt {
    number: u32,
    saved: Option<libc::c_int>,
    termios: Option<libc::termios>,
}

fn ioctl(result: libc::c_int) -> Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

impl Vt {
    pub fn enter() -> Result<Self> {
        // 0 must be the inherited, foreground controlling Linux VT, not an SSH PTY.
        let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
        ioctl(unsafe { libc::fstat(0, &mut stat) })?;
        let number = libc::minor(stat.st_rdev);
        ensure!(
            stat.st_mode & libc::S_IFMT == libc::S_IFCHR
                && libc::major(stat.st_rdev) == 4
                && (1..=63).contains(&number),
            "run from a dedicated Linux VT"
        );
        let mut vt = Self {
            number,
            saved: None,
            termios: None,
        };
        vt.check()?;
        let mut mode = 0;
        ioctl(unsafe { libc::ioctl(0, KDGETMODE, &mut mode) }).context("read VT mode")?;
        ensure!(mode == 0, "VT is not in text mode");
        ioctl(unsafe { libc::ioctl(0, KDSETMODE, KD_GRAPHICS) })
            .context("enter VT graphics mode")?;
        vt.saved = Some(mode);
        let mut saved = unsafe { std::mem::zeroed() };
        ioctl(unsafe { libc::tcgetattr(0, &mut saved) })?;
        let mut raw = saved;
        unsafe { libc::cfmakeraw(&mut raw) };
        ioctl(unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &raw) })?;
        vt.termios = Some(saved);
        Ok(vt)
    }

    pub fn check(&self) -> Result<()> {
        let mut state = [0u16; 3]; // Linux struct vt_stat.
        ioctl(unsafe { libc::ioctl(0, VT_GETSTATE, state.as_mut_ptr()) })?;
        ensure!(
            unsafe {
                libc::tcgetpgrp(0) == libc::getpgrp() && libc::tcgetsid(0) == libc::getsid(0)
            } && u32::from(state[0]) == self.number,
            "greeter lost its foreground VT; session not launched"
        );
        Ok(())
    }

    pub fn restore(mut self) -> Result<()> {
        self.restore_mode()?;
        self.check()?;
        self.restore_input()
    }

    fn restore_mode(&mut self) -> Result<()> {
        if let Some(mode) = self.saved {
            ioctl(unsafe { libc::ioctl(0, KDSETMODE, mode) }).context("restore VT text mode")?;
            self.saved = None;
        }
        Ok(())
    }

    fn restore_input(&mut self) -> Result<()> {
        if let Some(saved) = &self.termios {
            ioctl(unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, saved) })
                .context("restore VT input and discard queued keys")?;
            self.termios = None;
        }
        Ok(())
    }
}

impl Drop for Vt {
    fn drop(&mut self) {
        let _ = self.restore_mode();
        let _ = self.restore_input();
    }
}
