use anyhow::{bail, Result};
use lock_common::bar;

const USAGE: &str = "usage: barctl apps | windows | notifications | lock | unlock
       barctl open FILE|URL
       barctl idle <status | keep [SECONDS] [--wake] [--reason TEXT] | wake | lock | dpms <on|off>>";

fn main() -> Result<()> {
    let args = std::env::args_os()
        .skip(1)
        .map(|a| {
            a.into_string()
                .map_err(|_| anyhow::anyhow!("arguments must be UTF-8"))
        })
        .collect::<Result<Vec<_>>>()?;
    match args.as_slice() {
        [cmd, target] if cmd == "open" => {
            let status = bar::open(target)?;
            if status != 0 {
                bail!("open failed (status {status})");
            }
            Ok(())
        }
        [command, rest @ ..] if command == "idle" => bar::run_idle(rest),
        [command] => match command.as_str() {
            "apps" => bar::open_search(true),
            "windows" => bar::open_search(false),
            "notifications" => bar::open_notifications(),
            "lock" => lock_common::request_lock(),
            "unlock" => lock_common::request_unlock(),
            "-h" | "--help" | "help" => {
                println!("{USAGE}");
                Ok(())
            }
            _ => bail!("{USAGE}"),
        },
        _ => bail!("{USAGE}"),
    }
}
