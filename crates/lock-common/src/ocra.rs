//! Offline RFC 6287 OCRA challenge-response (`OCRA-1:HOTP-SHA256-8:QN08`).

use anyhow::{bail, ensure, Context, Result};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::{
    fs::OpenOptions,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

pub const SUITE: &str = "OCRA-1:HOTP-SHA256-8:QN08";
const CHALLENGE_SPACE: u32 = 100_000_000;
const TTL: Duration = Duration::from_secs(120);
const MAX_ATTEMPTS: u8 = 3;

pub type Key = Zeroizing<[u8; 32]>;
pub type Code = [u8; 8];

/// Generate an unbiased 8-digit decimal challenge (`0..100_000_000`).
pub fn challenge() -> Result<u32> {
    const LIMIT: u32 = u32::MAX - (u32::MAX % CHALLENGE_SPACE);
    loop {
        let mut bytes = [0u8; 4];
        getrandom::fill(&mut bytes)
            .map_err(|e| anyhow::anyhow!("OS randomness unavailable: {e}"))?;
        let sample = u32::from_be_bytes(bytes);
        if sample < LIMIT {
            return Ok(sample % CHALLENGE_SPACE);
        }
    }
}

/// Format an 8-digit challenge as `XXXX-XXXX` for display.
pub fn format_challenge(question: u32) -> String {
    format!("{:04}-{:04}", question / 10_000, question % 10_000)
}

/// Parse an 8-digit ASCII challenge (`12345678` or `1234-5678`).
pub fn parse_challenge(input: &str) -> Option<u32> {
    let digits = match input.as_bytes() {
        [a, b, c, d, b'-', e, f, g, h] => [*a, *b, *c, *d, *e, *f, *g, *h],
        [a, b, c, d, e, f, g, h] => [*a, *b, *c, *d, *e, *f, *g, *h],
        _ => return None,
    };
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(&digits).ok()?.parse().ok()
}

/// Compute an 8-digit RFC 6287 OCRA-SHA256 response.
pub fn response(key: &[u8; 32], suite: &str, question: u128, extra: &[u8]) -> Code {
    // RFC 6287 appendices A/B: decimal number -> minimal hex nibbles,
    // then pad on the right to 128 bytes (including any odd nibble).
    let bits = 128 - question.leading_zeros();
    let nibbles = bits.div_ceil(4);
    let mut q = [0u8; 128];
    let offset = (nibbles % 2) * 4;
    let packed = (question << offset).to_be_bytes();
    let len = nibbles.div_ceil(2) as usize;
    q[..len].copy_from_slice(&packed[packed.len() - len..]);

    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(suite.as_bytes());
    mac.update(&[0]);
    mac.update(&q);
    mac.update(extra);
    let hash = mac.finalize().into_bytes();
    let offset = (hash[31] & 0xf) as usize;
    let mut value = u32::from_be_bytes(hash[offset..offset + 4].try_into().unwrap());
    value &= 0x7fff_ffff;
    let mut out = [b'0'; 8];
    for digit in out.iter_mut().rev() {
        *digit += (value % 10) as u8;
        value /= 10;
    }
    out
}

/// Compute the 8-digit response for the default `QN08` suite.
pub fn code(key: &[u8; 32], question: u32) -> Code {
    response(key, SUITE, u128::from(question), &[])
}

/// Load a private 32-byte raw OCRA key file (owned, regular, mode 0600, no symlink).
pub fn read_key(path: &Path) -> Result<Key> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open OCRA key {}", path.display()))?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.len() != 32
    {
        bail!("OCRA key must be an owned regular file, mode 0600, with exactly 32 raw bytes");
    }
    let mut key = Zeroizing::new([0u8; 32]);
    file.read_exact(key.as_mut())?;
    ensure!(file.read(&mut [0])? == 0, "OCRA key length changed");
    Ok(key)
}

/// Generate a fresh 32-byte raw OCRA key. Refuses to overwrite unless `force` is true.
pub fn generate_key(path: &Path, force: bool) -> Result<()> {
    let parent = path.parent().context("no config parent")?;
    if !parent.exists() {
        std::fs::create_dir_all(parent)?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let mut key = Zeroizing::new([0u8; 32]);
    getrandom::fill(key.as_mut()).map_err(|e| anyhow::anyhow!("OS randomness unavailable: {e}"))?;
    if !force {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("create OCRA key {}", path.display()))?;
        file.write_all(key.as_slice())?;
        file.sync_all()?;
        return Ok(());
    }
    let tmp = parent.join(format!(".ocra.key.tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let write = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(key.as_slice())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write.with_context(|| format!("replace OCRA key {}", path.display()))
}

pub struct Challenge {
    key: Key,
    question: u32,
    expected: Zeroizing<Code>,
    expires: Instant,
    left: u8,
}

impl Challenge {
    pub fn new(key: Key, now: Instant) -> Result<Self> {
        let question = challenge()?;
        let expected = Zeroizing::new(code(&key, question));
        Ok(Self {
            key,
            question,
            expected,
            expires: now + TTL,
            left: MAX_ATTEMPTS,
        })
    }

    pub fn display(&self) -> String {
        format_challenge(self.question)
    }

    #[cfg(test)]
    pub(crate) fn question(&self) -> u32 {
        self.question
    }

    /// Rotate to a fresh random challenge if expired or exhausted.
    pub fn refresh_if_needed(&mut self, now: Instant) -> Result<bool> {
        if self.left > 0 && now < self.expires {
            return Ok(false);
        }
        let question = challenge()?;
        self.question = question;
        *self.expected = code(&self.key, question);
        self.expires = now + TTL;
        self.left = MAX_ATTEMPTS;
        Ok(true)
    }

    /// Check if `candidate` matches the active challenge without consuming an
    /// attempt on mismatch (useful when falling back to PIN verification).
    pub fn check_match(&mut self, candidate: &[u8], now: Instant) -> bool {
        if self.left == 0 || now >= self.expires {
            self.left = 0;
            self.expected.zeroize();
            return false;
        }
        if bool::from(self.expected.as_slice().ct_eq(candidate)) {
            self.left = 0;
            self.expected.zeroize();
            true
        } else {
            false
        }
    }

    /// Record a failed local authentication attempt and rotate if exhausted or expired.
    pub fn record_failure(&mut self, now: Instant) -> Result<bool> {
        self.left = self.left.saturating_sub(1);
        if self.left == 0 {
            self.expected.zeroize();
        }
        self.refresh_if_needed(now)
    }

    /// Verify a candidate against the currently displayed challenge.
    pub fn verify(&mut self, candidate: &[u8], now: Instant) -> bool {
        if self.check_match(candidate, now) {
            true
        } else {
            self.left = self.left.saturating_sub(1);
            if self.left == 0 {
                self.expected.zeroize();
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_KEY: &[u8; 32] = b"12345678901234567890123456789012";

    #[test]
    fn rfc_6287_appendix_c1_sha256() {
        let pin = [
            0x71, 0x10, 0xed, 0xa4, 0xd0, 0x9e, 0x06, 0x2a, 0xa5, 0xe4, 0xa3, 0x90, 0xb0, 0xa5,
            0x72, 0xac, 0x0d, 0x2c, 0x02, 0x20,
        ];
        for (question, expected) in [
            (0, b"83238735"),
            (11_111_111, b"01501458"),
            (22_222_222, b"17957585"),
        ] {
            assert_eq!(
                &response(TEST_KEY, "OCRA-1:HOTP-SHA256-8:QN08-PSHA1", question, &pin),
                expected
            );
        }
    }

    #[test]
    fn parse_and_format_8_digit_challenges() {
        assert_eq!(format_challenge(42), "0000-0042");
        assert_eq!(format_challenge(12_345_678), "1234-5678");
        assert_eq!(parse_challenge("00000042"), Some(42));
        assert_eq!(parse_challenge("0000-0042"), Some(42));
        assert_eq!(parse_challenge("9999-9999"), Some(99_999_999));
        for bad in ["42", "1234-567", "12345-678", "1234-567a", " 12345678"] {
            assert_eq!(parse_challenge(bad), None, "{bad}");
        }
        assert!(challenge().unwrap() < CHALLENGE_SPACE);
    }

    #[test]
    fn challenge_rotates_on_expiry_and_attempt_exhaustion() {
        let now = Instant::now();
        let mut gate = Challenge::new(Zeroizing::new(*TEST_KEY), now).unwrap();
        let q = gate.question();
        let valid = code(TEST_KEY, q);

        assert!(!gate.verify(b"00000000", now));
        assert!(!gate.verify(b"00000001", now));
        assert!(!gate.verify(b"00000002", now));
        // Exhausted after 3 failed attempts; even the old valid code fails.
        assert!(!gate.verify(&valid, now));
        assert!(gate.refresh_if_needed(now).unwrap());
        let next_valid = code(TEST_KEY, gate.question());
        assert!(!gate.verify(&next_valid, now + TTL));
        assert!(gate.refresh_if_needed(now + TTL).unwrap());
        let fresh_valid = code(TEST_KEY, gate.question());
        assert!(gate.verify(&fresh_valid, now + TTL));
        // Consumed on acceptance.
        assert!(!gate.verify(&fresh_valid, now + TTL));
    }

    #[test]
    fn key_generation_and_strict_permissions() {
        let dir = std::env::temp_dir().join(format!("ru-ocra-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("ocra.key");
        generate_key(&path, false).unwrap();
        // Never overwrites existing key unless forced.
        assert!(generate_key(&path, false).is_err());
        let key = read_key(&path).unwrap();
        assert_eq!(key.len(), 32);
        generate_key(&path, true).unwrap();
        assert_eq!(read_key(&path).unwrap().len(), 32);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_key(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link.key");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(read_key(&link).is_err());
        std::fs::write(&path, b"short").unwrap();
        assert!(read_key(&path).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
