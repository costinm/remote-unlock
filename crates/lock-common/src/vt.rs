//! Local raw-VT PIN/OCRA input, separate from remote display and input.

use crate::auth::{self, SubmitOutcome, Verdict};
use anyhow::{ensure, Context, Result};
use std::{io, time::Instant};
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    Unchanged,
    Redraw,
    Accepted,
}

pub struct LocalAuth {
    verifier: auth::Verifier,
    bytes: Zeroizing<Vec<u8>>,
    overflow: bool,
    rejected: bool,
}

impl LocalAuth {
    pub fn enrolled() -> Result<Option<Self>> {
        let Some(credentials) = auth::load_selected(false)? else {
            return Ok(None);
        };
        Ok(Some(Self::new(credentials)?))
    }

    fn new(credentials: auth::Credentials) -> Result<Self> {
        Ok(Self {
            verifier: auth::Verifier::new(credentials)?,
            bytes: Zeroizing::new(Vec::with_capacity(1024)),
            overflow: false,
            rejected: false,
        })
    }

    pub fn clear(&mut self) {
        self.bytes.zeroize();
        self.overflow = false;
    }

    pub fn challenge(&self) -> Option<String> {
        self.verifier.challenge().map(|c| format!("OCRA: {c}"))
    }

    pub fn prompt(&self) -> String {
        if self.verifier.is_unavailable() {
            return "Verifier unavailable; use remote approval".into();
        }
        if self.verifier.is_pending() {
            return "Checking...".into();
        }
        if self.rejected && self.bytes.is_empty() {
            return "Not accepted; try again".into();
        }
        format!(
            "{}: {}",
            self.verifier.prompt_label(),
            "*".repeat(self.bytes.len().min(32))
        )
    }

    pub fn reset_throttle(&mut self) {
        self.verifier.reset_throttle();
    }

    pub fn input(&mut self, keys: &[u8]) -> Approval {
        let now = Instant::now();
        if !self.verifier.can_submit(now) {
            return Approval::Unchanged;
        }
        if keys.contains(&0x1b) {
            // Cancel the entry, including any bytes of a VT escape sequence
            // delivered with the Escape key.
            self.clear();
            self.rejected = false;
            return Approval::Redraw;
        }
        let mut changed = false;
        for &byte in keys {
            match byte {
                b'\r' | b'\n' if !self.bytes.is_empty() => {
                    let candidate = if self.overflow {
                        None
                    } else {
                        std::str::from_utf8(&self.bytes)
                            .ok()
                            .map(|value| Zeroizing::new(value.to_owned()))
                    };
                    self.clear();
                    let Some(candidate) = candidate else {
                        self.rejected = true;
                        return Approval::Redraw;
                    };
                    return match self.verifier.submit(candidate, now) {
                        SubmitOutcome::Accepted => Approval::Accepted,
                        SubmitOutcome::Pending | SubmitOutcome::Unavailable => {
                            self.rejected = false;
                            Approval::Redraw
                        }
                        SubmitOutcome::Rejected => {
                            self.rejected = true;
                            Approval::Redraw
                        }
                        SubmitOutcome::Blocked => Approval::Unchanged,
                    };
                }
                0x08 | 0x7f if !self.bytes.is_empty() => {
                    let last = self
                        .bytes
                        .iter()
                        .rposition(|byte| byte & 0xc0 != 0x80)
                        .unwrap_or(0);
                    self.bytes[last..].zeroize();
                    self.bytes.truncate(last);
                    changed = true;
                }
                0x20..=0x7e | 0x80..=0xff if self.bytes.len() < 1024 => {
                    self.bytes.push(byte);
                    changed = true;
                }
                0x20..=0x7e | 0x80..=0xff => self.overflow = true,
                _ => {}
            }
        }
        if changed {
            Approval::Redraw
        } else {
            Approval::Unchanged
        }
    }

    pub fn poll(&mut self) -> Approval {
        match self.verifier.tick(Instant::now()) {
            Verdict::Accepted => Approval::Accepted,
            Verdict::Rejected => {
                self.rejected = true;
                Approval::Redraw
            }
            Verdict::Redraw | Verdict::Unavailable => Approval::Redraw,
            Verdict::Idle | Verdict::Pending => Approval::Unchanged,
        }
    }
}

pub fn read_keys(fd: libc::c_int, bytes: &mut [u8]) -> Result<&[u8]> {
    let mut tty = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut tty, 1, 30) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(&[]);
        }
        return Err(error.into());
    }
    ensure!(
        tty.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) == 0,
        "console disconnected"
    );
    if tty.revents & libc::POLLIN == 0 {
        return Ok(&[]);
    }
    let count = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) };
    if count < 0 {
        return Err(io::Error::last_os_error()).context("read console");
    }
    ensure!(count != 0, "console EOF");
    Ok(&bytes[..count as usize])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocra;
    use std::time::Duration;

    #[test]
    fn vt_masks_entry_and_accepts_pin() -> Result<()> {
        let now = Instant::now();
        let pin = auth::PinHash::hash("fixture", 10, 8, 1)?;
        let mut gate = LocalAuth {
            verifier: auth::Verifier::new_with_throttle(
                auth::Credentials {
                    pin: Some(pin),
                    ocra: None,
                },
                auth::Throttle::in_memory(now),
                now,
            )?,
            bytes: Zeroizing::new(Vec::with_capacity(1024)),
            overflow: false,
            rejected: false,
        };
        assert_eq!(gate.input(b"wrong"), Approval::Redraw);
        assert_eq!(gate.prompt(), "PIN: *****");
        assert_eq!(gate.input(b"\r"), Approval::Redraw);
        assert_eq!(await_verdict(&mut gate), Approval::Redraw);
        assert!(gate.prompt().contains("Not accepted"));
        assert_eq!(
            gate.input(b"fixture\r"),
            Approval::Unchanged,
            "retry delay was bypassed"
        );
        gate.reset_throttle();
        gate.input(b"incorrect\x1b");
        assert_eq!(gate.input(b"fixture\r"), Approval::Redraw);
        assert_eq!(await_verdict(&mut gate), Approval::Accepted);
        Ok(())
    }

    #[test]
    fn vt_accepts_ocra_synchronously() -> Result<()> {
        let now = Instant::now();
        let key = Zeroizing::new(*b"12345678901234567890123456789012");
        let mut gate = LocalAuth {
            verifier: auth::Verifier::new_with_throttle(
                auth::Credentials {
                    pin: None,
                    ocra: Some(key.clone()),
                },
                auth::Throttle::in_memory(now),
                now,
            )?,
            bytes: Zeroizing::new(Vec::with_capacity(1024)),
            overflow: false,
            rejected: false,
        };
        let shown = gate.challenge().unwrap();
        let question = ocra::parse_challenge(shown.strip_prefix("OCRA: ").unwrap()).unwrap();
        let mut response = ocra::code(&key, question).to_vec();
        response.push(b'\r');
        assert_eq!(gate.input(&response), Approval::Accepted);
        Ok(())
    }

    fn await_verdict(gate: &mut LocalAuth) -> Approval {
        let start = Instant::now();
        loop {
            let verdict = gate.poll();
            if verdict != Approval::Unchanged {
                return verdict;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
