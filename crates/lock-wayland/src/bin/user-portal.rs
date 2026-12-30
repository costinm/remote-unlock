//! One-shot shared Documents import. Runs as USER, never as the bar.
use anyhow::{ensure, Context, Result};
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use std::{
    ffi::CString,
    fs::{self, File},
    io::{self, Read},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd},
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            net::UnixStream,
        },
    },
    path::{Component, Path},
};

const DOCUMENTS: &str = "/home/user/Documents";
const EXPORTS: &str = "/run/mesh-documents";
const LIMIT: u64 = 64 * 1024 * 1024;

fn main() -> Result<()> {
    let input = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let uid = unsafe { libc::geteuid() };
    let system: u32 = std::env::var("MESH_SYSTEM_UID")
        .unwrap_or_else(|_| "1000".into())
        .parse()?;
    ensure!(
        system != 0 && lock_common::ipc::peer_uid(&input)? == system,
        "wrong launcher"
    );
    let home = fs::symlink_metadata("/home/user")?;
    ensure!(
        uid != 0
            && uid != system
            && !(10000..=19999).contains(&uid)
            && uid == unsafe { libc::getuid() }
            && uid == unsafe { libc::getegid() }
            && home.is_dir()
            && home.uid() == uid
            && home.gid() == uid
            && home.mode() & 0o077 == 0
            && std::env::var("HOME").as_deref() == Ok("/home/user"),
        "expected private USER home"
    );
    mesh_bus::portal::documents::serve(input, |target, uri| {
        export(Path::new(DOCUMENTS), Path::new(EXPORTS), target, uri)
    })
}

// Linux POSIX access ACL on fresh objects only. The named UID has
// search permission on its directory and read permission on its copy.
fn grant(file: &File, uid: u32, owner: u16, access: u16) -> Result<()> {
    let mut acl = 2u32.to_le_bytes().to_vec();
    let none = u32::MAX;
    for (tag, perm, id) in [
        (1u16, owner, none),
        (2, access, uid),
        (4, 0, none),
        (16, access, none),
        (32, 0, none),
    ] {
        acl.extend(tag.to_le_bytes());
        acl.extend(perm.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    // SAFETY: the borrowed descriptor and ACL buffer live throughout the call.
    if unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            c"system.posix_acl_access".as_ptr(),
            acl.as_ptr().cast(),
            acl.len(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn export(root: &Path, out: &Path, uid: u32, uri: &str) -> Result<String> {
    let owner = unsafe { libc::geteuid() };
    ensure!(
        (10000..=19999).contains(&uid) && uid != owner,
        "invalid recipient"
    );
    let meta = fs::symlink_metadata(out)?;
    ensure!(
        meta.is_dir() && meta.uid() == owner && meta.mode() & 0o7777 == 0o711,
        "unsafe export directory"
    );
    let raw = uri.strip_prefix("file:///").context("local files only")?;
    ensure!(!raw.contains(['?', '#']), "unexpected URI suffix");
    let decoded = percent_decode_str(raw).decode_utf8()?;
    let absolute = Path::new("/").join(decoded.as_ref());
    let relative = absolute.strip_prefix(root)?;
    ensure!(
        relative
            .components()
            .all(|c| matches!(c, Component::Normal(_))),
        "outside Documents"
    );
    let name = relative
        .file_name()
        .and_then(|n| n.to_str())
        .context("missing filename")?;
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)?;
    ensure!(dir.metadata()?.uid() == owner, "wrong Documents owner");
    let path = CString::new(relative.to_str().context("invalid path")?)?;
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_XDEV;
    // SAFETY: path and how are initialized and the dirfd remains open.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir.as_raw_fd(),
            path.as_ptr(),
            &how,
            size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: successful openat2 returned a new owned descriptor.
    let source = unsafe { File::from_raw_fd(fd as i32) };
    let info = source.metadata()?;
    ensure!(
        info.is_file() && info.uid() == owner && info.nlink() == 1 && info.len() <= LIMIT,
        "expected a single regular document up to 64 MiB"
    );
    let temp = tempfile::Builder::new()
        .prefix("doc-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(out)?;
    let mut copy = File::create_new(temp.path().join(name))?;
    ensure!(
        io::copy(&mut source.take(LIMIT + 1), &mut copy)? == info.len(),
        "document changed"
    );
    grant(&copy, uid, 4, 4)?;
    grant(&File::open(temp.path())?, uid, 7, 1)?;
    let path = temp.keep();
    Ok(format!(
        "file://{}/{}",
        path.display(),
        utf8_percent_encode(name, NON_ALPHANUMERIC)
    ))
}

#[test]
fn confines_imports_and_keeps_original_private() -> Result<()> {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let base = tempfile::tempdir()?;
    let docs = base.path().join("Documents");
    let out = base.path().join("exports");
    fs::create_dir(&docs)?;
    fs::create_dir(&out)?;
    fs::set_permissions(&out, fs::Permissions::from_mode(0o711))?;
    let file = docs.join("a b");
    fs::write(&file, "selected")?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    let uid = if unsafe { libc::geteuid() } == 10001 {
        10002
    } else {
        10001
    };
    let select = |name| {
        export(
            &docs,
            &out,
            uid,
            &format!("file://{}/{name}", docs.display()),
        )
    };
    symlink(&file, docs.join("link"))?;
    for name in ["link", "%2e%2e/secret", "a%20b#fragment"] {
        assert!(select(name).is_err());
    }
    let uri = select("a%20b")?;
    let decoded = percent_decode_str(uri.strip_prefix("file://").unwrap()).decode_utf8()?;
    let copy = Path::new(decoded.as_ref());
    assert!(copy.starts_with(&out));
    assert_eq!(fs::read_to_string(copy)?, "selected");
    assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
    assert_eq!(copy.metadata()?.mode() & 0o777, 0o440);
    assert_eq!(copy.parent().unwrap().metadata()?.mode() & 0o777, 0o710);
    Ok(())
}
