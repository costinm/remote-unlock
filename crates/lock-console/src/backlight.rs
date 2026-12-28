use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
};

const VT_GETSTATE: libc::Ioctl = 0x5603;

pub struct Backlight {
    brightness: File,
    vt: u16,
    saved: Option<u32>,
}

impl Backlight {
    pub fn open(fd: libc::c_int) -> Option<Self> {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut stat) } != 0 || libc::major(stat.st_rdev) != 4 {
            return None;
        }
        let vt = libc::minor(stat.st_rdev);
        if !(1..=63).contains(&vt) {
            return None;
        }
        // With multiple controllers we can't tell which one lights this VT.
        let mut devices = fs::read_dir("/sys/class/backlight").ok()?;
        let device = devices.next()?.ok()?;
        if devices.next().is_some() {
            return None;
        }
        let brightness = File::options()
            .read(true)
            .write(true)
            .open(device.path().join("brightness"))
            .ok()?;
        Some(Self {
            brightness,
            vt: vt as u16,
            saved: None,
        })
    }

    fn foreground(&self, fd: libc::c_int) -> bool {
        // Linux struct vt_stat: active VT, signal, and allocated VT mask.
        let mut state = [0u16; 3];
        (unsafe { libc::ioctl(fd, VT_GETSTATE, state.as_mut_ptr()) }) == 0 && state[0] == self.vt
    }

    pub fn blank(&mut self, fd: libc::c_int) -> io::Result<()> {
        if self.saved.is_some() || !self.foreground(fd) {
            return Ok(());
        }
        self.brightness.seek(SeekFrom::Start(0))?;
        let mut value = String::new();
        self.brightness.read_to_string(&mut value)?;
        let value: u32 = value.trim().parse().map_err(io::Error::other)?;
        if value != 0 {
            self.write_level(0)?;
            self.saved = Some(value);
        }
        Ok(())
    }

    pub fn restore_on_switch(&mut self, fd: libc::c_int) -> io::Result<()> {
        if self.saved.is_some() && !self.foreground(fd) {
            self.restore()?;
        }
        Ok(())
    }

    pub fn restore(&mut self) -> io::Result<()> {
        if let Some(value) = self.saved {
            self.write_level(value)?;
            self.saved = None;
        }
        Ok(())
    }

    fn write_level(&mut self, level: u32) -> io::Result<()> {
        self.brightness.seek(SeekFrom::Start(0))?;
        self.brightness.write_all(format!("{level}\n").as_bytes())
    }
}

impl Drop for Backlight {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            lock_common::log_error!("Could not restore console backlight: {error}");
        }
    }
}
