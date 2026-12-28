//! Synergy-style prefix keyboard focus router (`Ctrl+] 0..9`, `q` to quit).

use anyhow::{bail, Result};

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Write(usize, Vec<u8>),
    Focus(usize),
    Quit,
}

pub fn parse_prefix(spec: &str) -> Result<u8> {
    match spec.to_ascii_lowercase().as_str() {
        "ctrl-]" => Ok(0x1d),
        "ctrl-u" => Ok(0x15),
        "ctrl-a" => Ok(0x01),
        "ctrl-\\" => Ok(0x1c),
        "ctrl-^" => Ok(0x1e),
        "ctrl-g" => Ok(0x07),
        _ => bail!(
            "unsupported prefix '{spec}' (use ctrl-], ctrl-u, ctrl-a, ctrl-\\, ctrl-^, or ctrl-g)"
        ),
    }
}

pub struct FocusRouter {
    prefix: u8,
    armed: bool,
    active: usize,
}

impl FocusRouter {
    pub fn new(prefix: u8, initial_active: usize) -> Self {
        Self {
            prefix,
            armed: false,
            active: initial_active,
        }
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn set_active(&mut self, target: usize) {
        self.active = target;
    }

    pub fn feed(&mut self, bytes: &[u8], available: impl Fn(usize) -> bool) -> Vec<Action> {
        let mut actions: Vec<Action> = Vec::new();
        for &b in bytes {
            if self.armed {
                self.armed = false;
                if b == self.prefix {
                    push_byte(&mut actions, self.active, b);
                } else if b.is_ascii_digit() {
                    let target = usize::from(b - b'0');
                    if available(target) && target != self.active {
                        self.active = target;
                        actions.push(Action::Focus(target));
                    }
                } else if matches!(b, b'q' | b'Q') {
                    actions.push(Action::Quit);
                    return actions;
                }
                continue;
            }
            if b == self.prefix {
                self.armed = true;
                continue;
            }
            push_byte(&mut actions, self.active, b);
        }
        actions
    }
}

fn push_byte(actions: &mut Vec<Action>, target: usize, b: u8) {
    if let Some(Action::Write(prev, buf)) = actions.last_mut() {
        if *prev == target {
            buf.push(b);
            return;
        }
    }
    actions.push(Action::Write(target, vec![b]));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_focus_escapes_literal_prefix_and_quits() {
        let mut r = FocusRouter::new(parse_prefix("ctrl-]").unwrap(), 0);
        assert_eq!(
            r.feed(b"hi\x1d1abc\x1d\x1d\x1d0z", |t| t <= 2),
            vec![
                Action::Write(0, b"hi".to_vec()),
                Action::Focus(1),
                Action::Write(1, b"abc\x1d".to_vec()),
                Action::Focus(0),
                Action::Write(0, b"z".to_vec()),
            ]
        );
        assert_eq!(r.active(), 0);

        // Unavailable target is ignored without changing focus.
        assert_eq!(
            r.feed(b"\x1d5x", |t| t <= 1),
            vec![Action::Write(0, b"x".to_vec())]
        );
        assert_eq!(r.active(), 0);

        // Quit chord stops processing further bytes.
        assert_eq!(r.feed(b"\x1dqextra", |_| true), vec![Action::Quit]);
    }
}
