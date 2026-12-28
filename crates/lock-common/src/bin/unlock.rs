use anyhow::{bail, ensure, Context, Result};
use std::{ffi::OsString, path::PathBuf};
use zeroize::Zeroizing;

const USAGE: &str = "usage: unlock
       unlock lock | -l
       unlock pin [--force]
       unlock ocra init [--force]
       unlock ocra respond KEYFILE CHALLENGE

  (no args):            approve active lock via /run/user/<uid>/seat-local/lock.sock
  lock, -l:             request that the managed session lock
  pin [--force]:        enroll local PIN/passphrase (~/.config/remote-unlock/pin.hash)
  ocra init [--force]:  generate offline OCRA key (~/.config/remote-unlock/ocra.key)
  ocra respond:         compute 8-digit OCRA response for an 8-digit challenge";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Unlock,
    Lock,
    Help,
    Pin { force: bool },
    OcraInit { force: bool },
    OcraRespond { keyfile: PathBuf, challenge: String },
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Command> {
    let Some(first) = args.next() else {
        return Ok(Command::Unlock);
    };
    if first == "-h" || first == "--help" {
        return Ok(Command::Help);
    }
    if first == "lock" || first == "-l" {
        ensure!(args.next().is_none(), "{USAGE}");
        return Ok(Command::Lock);
    }
    if first == "pin" {
        let force = match args.next() {
            None => false,
            Some(arg) if arg == "--force" => true,
            Some(arg) if arg == "-h" || arg == "--help" => return Ok(Command::Help),
            _ => bail!("{USAGE}"),
        };
        ensure!(args.next().is_none(), "{USAGE}");
        return Ok(Command::Pin { force });
    }
    if first == "ocra" {
        let sub = args.next().context(USAGE)?;
        if sub == "-h" || sub == "--help" {
            return Ok(Command::Help);
        }
        if sub == "init" {
            let force = match args.next() {
                None => false,
                Some(arg) if arg == "--force" => true,
                Some(arg) if arg == "-h" || arg == "--help" => return Ok(Command::Help),
                _ => bail!("{USAGE}"),
            };
            ensure!(args.next().is_none(), "{USAGE}");
            return Ok(Command::OcraInit { force });
        }
        if sub == "respond" {
            let keyfile = PathBuf::from(args.next().context(USAGE)?);
            let challenge = args
                .next()
                .context(USAGE)?
                .into_string()
                .map_err(|_| anyhow::anyhow!("CHALLENGE must be 8 ASCII digits"))?;
            ensure!(args.next().is_none(), "{USAGE}");
            return Ok(Command::OcraRespond { keyfile, challenge });
        }
    }
    bail!("{USAGE}");
}

fn main() -> Result<()> {
    match parse(std::env::args_os().skip(1))? {
        Command::Unlock => lock_common::request_unlock(),
        Command::Lock => lock_common::request_lock(),
        Command::Help => {
            println!("{USAGE}");
            Ok(())
        }
        Command::Pin { force } => lock_common::auth::enroll_pin(force),
        Command::OcraInit { force } => lock_common::auth::enroll_ocra(force),
        Command::OcraRespond { keyfile, challenge } => {
            let question = lock_common::ocra::parse_challenge(&challenge)
                .context("CHALLENGE must be 8 ASCII digits (e.g. 1234-5678 or 12345678)")?;
            let key = lock_common::ocra::read_key(&keyfile)?;
            let code = Zeroizing::new(lock_common::ocra::code(&key, question));
            println!(
                "{}",
                std::str::from_utf8(code.as_slice()).expect("ASCII digits")
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Command> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn parses_unlock_pin_and_ocra_commands() {
        assert_eq!(run(&[]).unwrap(), Command::Unlock);
        assert_eq!(run(&["lock"]).unwrap(), Command::Lock);
        assert_eq!(run(&["-l"]).unwrap(), Command::Lock);
        assert_eq!(run(&["--help"]).unwrap(), Command::Help);
        assert_eq!(run(&["pin"]).unwrap(), Command::Pin { force: false });
        assert_eq!(
            run(&["pin", "--force"]).unwrap(),
            Command::Pin { force: true }
        );
        assert_eq!(
            run(&["ocra", "init"]).unwrap(),
            Command::OcraInit { force: false }
        );
        assert_eq!(
            run(&["ocra", "init", "--force"]).unwrap(),
            Command::OcraInit { force: true }
        );
        assert_eq!(
            run(&["ocra", "respond", "/tmp/k", "1234-5678"]).unwrap(),
            Command::OcraRespond {
                keyfile: PathBuf::from("/tmp/k"),
                challenge: "1234-5678".into(),
            }
        );
        for bad in [
            &["extra"][..],
            &["lock", "extra"][..],
            &["pin", "--bad"][..],
            &["ocra"][..],
            &["ocra", "respond", "/tmp/k"][..],
            &["ocra", "respond", "/tmp/k", "1234-5678", "extra"][..],
        ] {
            assert!(run(bad).is_err(), "{bad:?}");
        }
    }
}
