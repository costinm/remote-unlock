//! Shared local authentication: `scrypt` PHC PIN/passphrase and offline OCRA.

use crate::ocra;
use anyhow::{bail, ensure, Context, Result};
use base64ct::{Base64Unpadded, Encoding};
use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const MAX_PIN_FILE: u64 = 4096;
const DEFAULT_LOG_N: u8 = 15;
const DEFAULT_R: u32 = 8;
const DEFAULT_P: u32 = 1;
const MIN_LOG_N: u8 = 10;
const MAX_LOG_N: u8 = 18;
const MAX_R: u32 = 16;
const MAX_P: u32 = 4;
const SALT_LEN: usize = 16;
const DK_LEN: usize = 32;

const STATE_FILE: &[u8] = b"auth.state\0";
const MAX_BACKOFF: Duration = Duration::from_secs(30);

pub fn config_dir() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(p) if Path::new(&p).is_absolute() => PathBuf::from(p),
        Some(_) => bail!("XDG_CONFIG_HOME must be absolute"),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?).join(".config"),
    };
    Ok(base.join("remote-unlock"))
}

pub fn pin_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("pin.hash"))
}

pub fn ocra_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("ocra.key"))
}

#[derive(Clone)]
pub struct PinHash {
    log_n: u8,
    r: u32,
    p: u32,
    salt: Vec<u8>,
    dk: [u8; DK_LEN],
}

impl PinHash {
    pub fn hash(secret: &str, log_n: u8, r: u32, p: u32) -> Result<Self> {
        ensure!(
            !secret.is_empty() && secret.len() <= 1024,
            "PIN/passphrase must be nonempty and at most 1024 bytes"
        );
        ensure!(
            (MIN_LOG_N..=MAX_LOG_N).contains(&log_n)
                && (1..=MAX_R).contains(&r)
                && (1..=MAX_P).contains(&p),
            "unsupported scrypt parameters"
        );
        let mut salt = vec![0u8; SALT_LEN];
        getrandom::fill(&mut salt)
            .map_err(|e| anyhow::anyhow!("OS randomness unavailable: {e}"))?;
        let params = scrypt::Params::new(log_n, r, p, DK_LEN)
            .map_err(|e| anyhow::anyhow!("invalid scrypt parameters: {e}"))?;
        let mut dk = Zeroizing::new([0u8; DK_LEN]);
        scrypt::scrypt(secret.as_bytes(), &salt, &params, dk.as_mut())
            .map_err(|e| anyhow::anyhow!("scrypt derivation failed: {e}"))?;
        Ok(Self {
            log_n,
            r,
            p,
            salt,
            dk: *dk,
        })
    }

    pub fn to_phc(&self) -> String {
        format!(
            "$scrypt$ln={},r={},p={}${}${}\n",
            self.log_n,
            self.r,
            self.p,
            Base64Unpadded::encode_string(&self.salt),
            Base64Unpadded::encode_string(&self.dk),
        )
    }

    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input
            .strip_suffix("\r\n")
            .or_else(|| input.strip_suffix('\n'))
            .unwrap_or(input);
        ensure!(
            !trimmed.contains('\n') && !trimmed.contains('\r'),
            "malformed PIN hash"
        );
        let parts: Vec<_> = trimmed.split('$').collect();
        ensure!(
            parts.len() == 5 && parts[0].is_empty() && parts[1] == "scrypt",
            "malformed PIN hash"
        );
        let mut log_n = None;
        let mut r = None;
        let mut p = None;
        for item in parts[2].split(',') {
            if let Some(v) = item.strip_prefix("ln=") {
                ensure!(log_n.is_none(), "malformed PIN hash");
                log_n = Some(v.parse::<u8>().context("malformed PIN hash")?);
            } else if let Some(v) = item.strip_prefix("r=") {
                ensure!(r.is_none(), "malformed PIN hash");
                r = Some(v.parse::<u32>().context("malformed PIN hash")?);
            } else if let Some(v) = item.strip_prefix("p=") {
                ensure!(p.is_none(), "malformed PIN hash");
                p = Some(v.parse::<u32>().context("malformed PIN hash")?);
            } else {
                bail!("malformed PIN hash");
            }
        }
        let (Some(log_n), Some(r), Some(p)) = (log_n, r, p) else {
            bail!("malformed PIN hash");
        };
        ensure!(
            (MIN_LOG_N..=MAX_LOG_N).contains(&log_n)
                && (1..=MAX_R).contains(&r)
                && (1..=MAX_P).contains(&p),
            "malformed PIN hash: unsupported scrypt cost"
        );
        scrypt::Params::new(log_n, r, p, DK_LEN)
            .map_err(|_| anyhow::anyhow!("malformed PIN hash"))?;
        let salt = Base64Unpadded::decode_vec(parts[3])
            .map_err(|_| anyhow::anyhow!("malformed PIN hash"))?;
        let dk_vec = Base64Unpadded::decode_vec(parts[4])
            .map_err(|_| anyhow::anyhow!("malformed PIN hash"))?;
        ensure!(
            (SALT_LEN..=64).contains(&salt.len()) && dk_vec.len() == DK_LEN,
            "malformed PIN hash"
        );
        let dk: [u8; DK_LEN] = dk_vec.try_into().expect("checked length");
        Ok(Self {
            log_n,
            r,
            p,
            salt,
            dk,
        })
    }

    pub fn verify(&self, candidate: &str) -> bool {
        if candidate.is_empty() || candidate.len() > 1024 {
            return false;
        }
        let Ok(params) = scrypt::Params::new(self.log_n, self.r, self.p, DK_LEN) else {
            return false;
        };
        let mut derived = Zeroizing::new([0u8; DK_LEN]);
        if scrypt::scrypt(candidate.as_bytes(), &self.salt, &params, derived.as_mut()).is_err() {
            return false;
        }
        bool::from(derived.as_slice().ct_eq(&self.dk))
    }
}

pub fn load_pin(path: &Path) -> Result<PinHash> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("open local PIN hash; run 'unlock pin' first")?;
    let m = f.metadata()?;
    if !m.is_file()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || m.len() > MAX_PIN_FILE
    {
        bail!("PIN hash must be an owned regular file, mode 0600, at most 4 KiB");
    }
    let mut text = String::new();
    (&mut f)
        .take(MAX_PIN_FILE + 1)
        .read_to_string(&mut text)
        .context("malformed PIN hash")?;
    ensure!(text.len() as u64 <= MAX_PIN_FILE, "PIN hash too large");
    PinHash::parse(&text)
}

pub fn initialize_pin(path: &Path, force: bool) -> Result<()> {
    if !force && std::fs::symlink_metadata(path).is_ok() {
        bail!(
            "PIN already enrolled at {} (pass --force to replace)",
            path.display()
        );
    }
    let password = Zeroizing::new(rpassword::prompt_password("New local PIN/passphrase: ")?);
    let confirmation = Zeroizing::new(rpassword::prompt_password("Repeat PIN/passphrase: ")?);
    if password.is_empty() || password.len() > 1024 || *password != *confirmation {
        bail!("entries must match, be nonempty and at most 1024 bytes");
    }
    let parent = path.parent().context("no config parent")?;
    if !parent.exists() {
        std::fs::create_dir_all(parent)?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let phc = PinHash::hash(&password, DEFAULT_LOG_N, DEFAULT_R, DEFAULT_P)?.to_phc();
    if !force {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(phc.as_bytes())?;
        file.sync_all()?;
        return Ok(());
    }
    let tmp = parent.join(format!(".pin.hash.tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let write = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(phc.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write
}

pub fn enroll_pin(force: bool) -> Result<()> {
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::geteuid() },
        "enroll as the non-root locker user"
    );
    let path = pin_path()?;
    initialize_pin(&path, force)?;
    println!("Enrolled local PIN/passphrase: {}", path.display());
    Ok(())
}

pub fn enroll_ocra(force: bool) -> Result<()> {
    let uid = unsafe { libc::getuid() };
    ensure!(
        uid != 0 && uid == unsafe { libc::geteuid() },
        "enroll as the non-root locker user"
    );
    let path = ocra_path()?;
    ocra::generate_key(&path, force)?;
    println!(
        "Enrolled OCRA key ({}): {}\nCopy this 32-byte key file privately to your offline responder.",
        ocra::SUITE,
        path.display()
    );
    Ok(())
}

pub struct Credentials {
    pub pin: Option<PinHash>,
    pub ocra: Option<ocra::Key>,
}

pub fn load_selected(required: bool) -> Result<Option<Credentials>> {
    load_selected_from(&pin_path()?, &ocra_path()?, required)
}

pub fn load_selected_from(
    pin_file: &Path,
    ocra_file: &Path,
    required: bool,
) -> Result<Option<Credentials>> {
    // lstat, not exists(): a dangling symlink is present and must be refused.
    let pin = match std::fs::symlink_metadata(pin_file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
        Ok(_) => Some(load_pin(pin_file)?),
    };
    let ocra = match std::fs::symlink_metadata(ocra_file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
        Ok(_) => Some(ocra::read_key(ocra_file)?),
    };
    if pin.is_none() && ocra.is_none() {
        if required {
            bail!("no local credential enrolled; run 'unlock pin' first");
        }
        return Ok(None);
    }
    Ok(Some(Credentials { pin, ocra }))
}

pub struct Throttle {
    dir: Option<File>,
    failures: u32,
    retry_at: Instant,
}

impl Throttle {
    pub fn load() -> Self {
        Self::load_with_dir(crate::local::directory(true).ok(), Instant::now())
    }

    #[cfg(test)]
    pub(crate) fn in_memory(now: Instant) -> Self {
        Self {
            dir: None,
            failures: 0,
            retry_at: now,
        }
    }

    pub(crate) fn load_with_dir(dir: Option<File>, now: Instant) -> Self {
        let mut throttle = Self {
            dir,
            failures: 0,
            retry_at: now,
        };
        let Some(ref d) = throttle.dir else {
            return throttle;
        };
        let fd = unsafe {
            libc::openat(
                d.as_raw_fd(),
                STATE_FILE.as_ptr().cast(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::NotFound {
                throttle.failures = 5;
                throttle.retry_at = now + MAX_BACKOFF;
            }
            return throttle;
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        let parsed = (|| -> Option<(u32, u64)> {
            let meta = file.metadata().ok()?;
            if !meta.is_file()
                || meta.uid() != unsafe { libc::geteuid() }
                || meta.mode() & 0o077 != 0
                || meta.len() > 128
            {
                return None;
            }
            let mut text = String::new();
            (&mut file).take(129).read_to_string(&mut text).ok()?;
            let mut parts = text.split_whitespace();
            let failures = parts.next()?.parse::<u32>().ok()?;
            let unlock_after_ms = parts.next()?.parse::<u64>().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some((failures, unlock_after_ms))
        })();
        match parsed {
            Some((failures, unlock_after_ms)) => {
                throttle.failures = failures;
                let now_ms = unix_ms();
                let wait =
                    Duration::from_millis(unlock_after_ms.saturating_sub(now_ms)).min(MAX_BACKOFF);
                throttle.retry_at = now + wait;
            }
            None => {
                // Corrupt or tampered state fails safe with maximum backoff.
                throttle.failures = 5;
                throttle.retry_at = now + MAX_BACKOFF;
            }
        }
        throttle
    }

    pub fn delay_for(failures: u32) -> Duration {
        match failures {
            0 => Duration::ZERO,
            1 => Duration::from_secs(1),
            2 => Duration::from_secs(2),
            3 => Duration::from_secs(5),
            4 => Duration::from_secs(15),
            _ => MAX_BACKOFF,
        }
    }

    pub fn ready(&self, now: Instant) -> bool {
        now >= self.retry_at
    }

    pub fn record_failure(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        let delay = Self::delay_for(self.failures);
        self.retry_at = now + delay;
        self.persist(delay);
    }

    pub fn reset(&mut self) {
        self.failures = 0;
        self.retry_at = Instant::now();
        if let Some(ref d) = self.dir {
            unsafe {
                libc::unlinkat(d.as_raw_fd(), STATE_FILE.as_ptr().cast(), 0);
            }
        }
    }

    fn persist(&self, delay: Duration) {
        let Some(ref d) = self.dir else {
            return;
        };
        let unlock_after_ms = unix_ms().saturating_add(delay.as_millis() as u64);
        let payload = format!("{} {unlock_after_ms}\n", self.failures);
        let Ok(tmp) = CString::new(format!("auth.state.tmp.{}", std::process::id())) else {
            return;
        };
        unsafe {
            libc::unlinkat(d.as_raw_fd(), tmp.as_ptr(), 0);
        }
        let fd = unsafe {
            libc::openat(
                d.as_raw_fd(),
                tmp.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return;
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        if file.write_all(payload.as_bytes()).is_ok() {
            drop(file);
            unsafe {
                libc::renameat(
                    d.as_raw_fd(),
                    tmp.as_ptr(),
                    d.as_raw_fd(),
                    STATE_FILE.as_ptr().cast(),
                );
            }
        } else {
            drop(file);
            unsafe {
                libc::unlinkat(d.as_raw_fd(), tmp.as_ptr(), 0);
            }
        }
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    Accepted,
    Pending,
    Rejected,
    Blocked,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Idle,
    Pending,
    Accepted,
    Rejected,
    Redraw,
    Unavailable,
}

pub struct Verifier {
    has_pin: bool,
    ocra: Option<ocra::Challenge>,
    attempts: Option<mpsc::SyncSender<Zeroizing<String>>>,
    verdicts: Option<mpsc::Receiver<bool>>,
    throttle: Throttle,
    pending: bool,
    unavailable: bool,
}

impl Verifier {
    pub fn new(credentials: Credentials) -> Result<Self> {
        Self::new_with_throttle(credentials, Throttle::load(), Instant::now())
    }

    pub(crate) fn new_with_throttle(
        credentials: Credentials,
        throttle: Throttle,
        now: Instant,
    ) -> Result<Self> {
        let has_pin = credentials.pin.is_some();
        let (attempts, verdicts) = if let Some(pin) = credentials.pin {
            let (attempts, requests) = mpsc::sync_channel::<Zeroizing<String>>(1);
            let (responses, verdicts) = mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("local-pin-verifier".into())
                .spawn(move || {
                    while let Ok(candidate) = requests.recv() {
                        if responses.send(pin.verify(&candidate)).is_err() {
                            break;
                        }
                    }
                })?;
            (Some(attempts), Some(verdicts))
        } else {
            (None, None)
        };
        let ocra = credentials
            .ocra
            .map(|key| ocra::Challenge::new(key, now))
            .transpose()?;
        Ok(Self {
            has_pin,
            ocra,
            attempts,
            verdicts,
            throttle,
            pending: false,
            unavailable: false,
        })
    }

    pub fn has_pin(&self) -> bool {
        self.has_pin
    }

    pub fn has_ocra(&self) -> bool {
        self.ocra.is_some()
    }

    pub fn challenge(&self) -> Option<String> {
        self.ocra.as_ref().map(ocra::Challenge::display)
    }

    pub fn prompt_label(&self) -> &'static str {
        match (self.has_pin, self.has_ocra()) {
            (true, true) => "PIN or OCRA",
            (true, false) => "PIN",
            (false, true) => "OCRA code",
            (false, false) => "Code",
        }
    }

    pub fn method_summary(&self) -> &'static str {
        match (self.has_pin, self.has_ocra()) {
            (true, true) => "local PIN + OCRA",
            (true, false) => "local PIN",
            (false, true) => "offline OCRA",
            (false, false) => "none",
        }
    }

    pub fn is_pending(&self) -> bool {
        self.pending
    }

    pub fn is_unavailable(&self) -> bool {
        self.unavailable
    }

    pub fn can_submit(&self, now: Instant) -> bool {
        !self.pending && !self.unavailable && self.throttle.ready(now)
    }

    pub fn reset_throttle(&mut self) {
        self.throttle.reset();
    }

    pub fn submit(&mut self, candidate: Zeroizing<String>, now: Instant) -> SubmitOutcome {
        if !self.can_submit(now) {
            return SubmitOutcome::Blocked;
        }
        if let Some(ocra) = &mut self.ocra {
            if ocra.check_match(candidate.as_bytes(), now) {
                self.throttle.reset();
                return SubmitOutcome::Accepted;
            }
        }
        if let Some(attempts) = &self.attempts {
            if attempts.try_send(candidate).is_ok() {
                self.pending = true;
                return SubmitOutcome::Pending;
            }
            self.unavailable = true;
            return SubmitOutcome::Unavailable;
        }
        self.throttle.record_failure(now);
        if let Some(ocra) = &mut self.ocra {
            let _ = ocra.record_failure(now);
        }
        SubmitOutcome::Rejected
    }

    pub fn tick(&mut self, now: Instant) -> Verdict {
        if self.pending {
            let Some(verdicts) = &self.verdicts else {
                self.pending = false;
                self.unavailable = true;
                return Verdict::Unavailable;
            };
            return match verdicts.try_recv() {
                Ok(true) => {
                    self.pending = false;
                    self.throttle.reset();
                    Verdict::Accepted
                }
                Ok(false) => {
                    self.pending = false;
                    self.throttle.record_failure(now);
                    if let Some(ocra) = &mut self.ocra {
                        let _ = ocra.record_failure(now);
                    }
                    Verdict::Rejected
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending = false;
                    self.unavailable = true;
                    Verdict::Unavailable
                }
                Err(mpsc::TryRecvError::Empty) => Verdict::Pending,
            };
        }
        if let Some(ocra) = &mut self.ocra {
            if ocra.refresh_if_needed(now).unwrap_or(false) {
                return Verdict::Redraw;
            }
        }
        Verdict::Idle
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn phc_roundtrip_bounds_and_verify() {
        let pin = PinHash::hash("1234", 10, 8, 1).unwrap();
        let encoded = pin.to_phc();
        assert!(encoded.starts_with("$scrypt$ln=10,r=8,p=1$"));
        let parsed = PinHash::parse(&encoded).unwrap();
        assert!(parsed.verify("1234"));
        assert!(!parsed.verify("1235"));
        assert!(!parsed.verify(""));
        assert!(!parsed.verify(&"x".repeat(1025)));

        for bad in [
            "not-phc",
            "$argon2id$ln=10,r=8,p=1$aa$bb",
            "$scrypt$ln=19,r=8,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "$scrypt$ln=9,r=8,p=1$AAAAAAAAAAAAAAAAAAAAAA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "$scrypt$ln=10,r=8,p=1$short$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "$scrypt$ln=10,r=8,p=1$AAAAAAAAAAAAAAAAAAAAAA$short",
        ] {
            assert!(PinHash::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unusable_files_rejected_before_lock() {
        let dir = std::env::temp_dir().join(format!("ru-auth-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let pin_file = dir.join("pin.hash");
        let ocra_file = dir.join("ocra.key");

        assert!(load_selected_from(&pin_file, &ocra_file, false)
            .unwrap()
            .is_none());
        assert!(load_selected_from(&pin_file, &ocra_file, true).is_err());

        // Dangling symlink must fail closed.
        symlink(dir.join("missing"), &pin_file).unwrap();
        assert!(load_selected_from(&pin_file, &ocra_file, false).is_err());
        std::fs::remove_file(&pin_file).unwrap();

        let phc = PinHash::hash("fixture", 10, 8, 1).unwrap().to_phc();
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pin_file)
            .unwrap();
        f.write_all(phc.as_bytes()).unwrap();
        let creds = load_selected_from(&pin_file, &ocra_file, false)
            .unwrap()
            .unwrap();
        assert!(creds.pin.is_some() && creds.ocra.is_none());

        std::fs::set_permissions(&pin_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_selected_from(&pin_file, &ocra_file, false).is_err());
        std::fs::set_permissions(&pin_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        std::fs::write(&pin_file, "corrupt").unwrap();
        assert!(load_selected_from(&pin_file, &ocra_file, false).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn throttle_escalates_persists_and_resets() {
        let dir = std::env::temp_dir().join(format!("ru-throttle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let now = Instant::now();
        let mut t = Throttle::load_with_dir(Some(File::open(&dir).unwrap()), now);
        assert!(t.ready(now));
        t.record_failure(now);
        assert!(!t.ready(now));
        assert!(t.ready(now + Duration::from_secs(1)));

        // Reload in a fresh instance: failure count and active backoff persist.
        let mut reloaded = Throttle::load_with_dir(Some(File::open(&dir).unwrap()), now);
        assert_eq!(reloaded.failures, 1);
        assert!(!reloaded.ready(now));
        reloaded.record_failure(now);
        assert_eq!(reloaded.failures, 2);
        assert!(!reloaded.ready(now + Duration::from_secs(1)));
        assert!(reloaded.ready(now + Duration::from_secs(2)));

        reloaded.reset();
        assert!(!dir.join("auth.state").exists());
        let after_reset = Throttle::load_with_dir(Some(File::open(&dir).unwrap()), now);
        assert_eq!(after_reset.failures, 0);
        assert!(after_reset.ready(now));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verifier_supports_combined_pin_and_ocra() {
        let now = Instant::now();
        let key = Zeroizing::new(*b"12345678901234567890123456789012");
        let pin = PinHash::hash("4242", 10, 8, 1).unwrap();

        // OCRA accepts synchronously without waiting for scrypt.
        let mut v = Verifier::new_with_throttle(
            Credentials {
                pin: Some(pin.clone()),
                ocra: Some(key.clone()),
            },
            Throttle::in_memory(now),
            now,
        )
        .unwrap();
        assert_eq!(v.prompt_label(), "PIN or OCRA");
        let q = v.ocra.as_ref().unwrap().question();
        let ocra_code = String::from_utf8(ocra::code(&key, q).to_vec()).unwrap();
        assert_eq!(
            v.submit(Zeroizing::new(ocra_code), now),
            SubmitOutcome::Accepted
        );

        // PIN succeeds via background worker when OCRA doesn't match.
        let mut v = Verifier::new_with_throttle(
            Credentials {
                pin: Some(pin),
                ocra: Some(key),
            },
            Throttle::in_memory(now),
            now,
        )
        .unwrap();
        assert_eq!(
            v.submit(Zeroizing::new("wrong".into()), now),
            SubmitOutcome::Pending
        );
        let verdict = await_verdict(&mut v);
        assert_eq!(verdict, Verdict::Rejected);
        assert!(!v.can_submit(now));
        let later = now + Duration::from_secs(2);
        assert_eq!(
            v.submit(Zeroizing::new("4242".into()), later),
            SubmitOutcome::Pending
        );
        assert_eq!(await_verdict(&mut v), Verdict::Accepted);
    }

    fn await_verdict(v: &mut Verifier) -> Verdict {
        let start = Instant::now();
        loop {
            match v.tick(Instant::now()) {
                Verdict::Pending => {
                    assert!(start.elapsed() < Duration::from_secs(5));
                    std::thread::sleep(Duration::from_millis(2));
                }
                other => return other,
            }
        }
    }
}
