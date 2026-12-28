use lock_common::bar;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let mut arg = args.next();
    let literal = arg.as_deref() == Some(std::ffi::OsStr::new("--"));
    if literal {
        arg = args.next();
    }
    let target = match arg.as_ref().and_then(|s| s.to_str()) {
        Some("--help" | "--manual") if !literal => {
            println!("Usage: xdg-open FILE|URL\nOpen one target in the running desktop session.");
            return ExitCode::SUCCESS;
        }
        Some("--version") if !literal => {
            println!("xdg-open (barctl) {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some(s) if !s.is_empty() && (literal || !s.starts_with('-')) && args.next().is_none() => s,
        _ => {
            lock_common::log_error!("Usage: xdg-open FILE|URL");
            return ExitCode::FAILURE;
        }
    };
    match bar::open(target) {
        Ok(0) => ExitCode::SUCCESS,
        Ok(code) => {
            lock_common::log_error!(
                "xdg-open: {}",
                match code {
                    2 => "file not found",
                    3 => "no available application for this target",
                    _ => "open failed or cancelled",
                }
            );
            ExitCode::from(code)
        }
        Err(err) => {
            lock_common::log_error!("xdg-open: {err:#}");
            ExitCode::from(4)
        }
    }
}
