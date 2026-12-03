//! Files only their owner may read, created without following a link.

/// `O_CREAT | O_EXCL`, mode 0600 on Unix: a link or file already at `path`
/// is an error, never opened. Windows has no mode bits here.
///
/// # Errors
/// The open's I/O error; [`std::io::ErrorKind::AlreadyExists`] when
/// anything, a dangling link included, is at `path`.
pub(crate) fn create(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    owner_only().create_new(true).open(path)
}

/// Open `path` for writing, creating it 0600 if absent. A link at `path`
/// is refused (`O_NOFOLLOW` on Unix), never followed.
///
/// # Errors
/// The open's I/O error.
#[cfg(feature = "cache")]
pub(crate) fn open_or_create(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut opts = owner_only();
    opts.create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NOFOLLOW);
    opts.open(path)
}

/// Write access, mode 0600 on Unix for a file the open creates.
fn owner_only() -> std::fs::OpenOptions {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts
}

#[cfg(any(
    feature = "admin",
    feature = "tenancy",
    feature = "csrf",
    feature = "sse"
))]
/// The 32+ byte key saved at `path`, else a new random one saved there
/// owner-only. `what` and `var` name it in the one INFO line each logs.
pub(crate) fn load_or_create_key_file(
    path: &std::path::Path,
    what: &str,
    var: &str,
) -> std::io::Result<Vec<u8>> {
    match std::fs::read(path) {
        Ok(bytes) if bytes.len() >= 32 => {
            restrict_session_secret_perms(path);
            tracing::info!(target: "rustango::session", path = %path.display(), "loaded persisted {what} from disk");
            return Ok(bytes);
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        // An existing key we cannot read must never be replaced: it may
        // seal data that a new key could not open.
        Err(e) => return Err(e),
    }
    let mut buf = vec![0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut buf);
    if let Some(parent) = path.parent() {
        create_private_dir(parent);
    }
    let on_disk = persist_secret(path, &buf)?;
    tracing::info!(
        target: "rustango::session", path = %path.display(),
        "generated new {what} and persisted to disk (set {var} to override; \
         this message only fires on first boot)",
    );
    // Another first boot may have won; everyone uses its key.
    Ok(on_disk)
}

#[cfg(any(
    feature = "admin",
    feature = "tenancy",
    feature = "csrf",
    feature = "sse"
))]
/// Publish `bytes` at `path` unless another boot got there first, and
/// return the key that is on disk. The temp file has a unique name, is
/// owner-only from creation, and is never opened through a link.
fn persist_secret(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Write as _;
    let mut nonce = [0u8; 8];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce);
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".{}.{suffix}.tmp", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    let mut file = create(&tmp)?;
    let published = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| publish_first(&tmp, path));
    let _ = std::fs::remove_file(&tmp);
    let won = published?;
    sync_parent(path);
    if won {
        return Ok(bytes.to_vec());
    }
    let on_disk = std::fs::read(path)?;
    if on_disk.len() >= 32 {
        return Ok(on_disk);
    }
    Err(std::io::Error::other("session secret file is too short"))
}

#[cfg(any(
    feature = "admin",
    feature = "tenancy",
    feature = "csrf",
    feature = "sse"
))]
/// Link `tmp` at `path` only if nothing is there: `false` when another
/// writer already published. A filesystem without hard links falls back
/// to a check-then-rename.
fn publish_first(tmp: &std::path::Path, path: &std::path::Path) -> std::io::Result<bool> {
    match std::fs::hard_link(tmp, path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // A stale short file (the loader skipped it) is replaced.
            match std::fs::read(path)? {
                b if b.len() >= 32 => Ok(false),
                _ => std::fs::rename(tmp, path).map(|()| true),
            }
        }
        Err(_) if std::fs::symlink_metadata(path).is_ok() => Ok(false),
        Err(_) => std::fs::rename(tmp, path).map(|()| true),
    }
}

#[cfg(any(
    feature = "admin",
    feature = "tenancy",
    feature = "csrf",
    feature = "sse"
))]
/// Create `dir` (and missing parents) owner-only on Unix.
fn create_private_dir(dir: &std::path::Path) {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    let _ = b.create(dir);
}

#[cfg(any(
    feature = "admin",
    feature = "tenancy",
    feature = "csrf",
    feature = "sse"
))]
/// Flush the directory entry so a crash cannot lose the published name.
fn sync_parent(path: &std::path::Path) {
    #[cfg(unix)]
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(any(
    feature = "admin",
    feature = "tenancy",
    feature = "csrf",
    feature = "sse"
))]
/// Make a saved secret other users can read owner-only, and say so. A
/// link is left alone: its target may be shared on purpose. Windows needs
/// its own ACL work.
#[cfg(unix)]
fn restrict_session_secret_perms(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        let loose = std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0);
        if loose {
            tracing::warn!(
                target: "rustango::session", path = %path.display(),
                "session secret link points to a file other users can read; not changed. \
                 Restrict it and rotate the key",
            );
        }
        return;
    }
    let mut perms = meta.permissions();
    if perms.mode() & 0o077 == 0 {
        return;
    }
    tracing::warn!(
        target: "rustango::session", path = %path.display(),
        mode = format!("{:o}", perms.mode() & 0o777),
        "session secret file was readable by other users; setting it to 0600. \
         Rotate the key: it may have been read",
    );
    perms.set_mode(0o600);
    let _ = std::fs::set_permissions(path, perms);
}

#[cfg(any(
    feature = "admin",
    feature = "tenancy",
    feature = "csrf",
    feature = "sse"
))]
#[cfg(not(unix))]
fn restrict_session_secret_perms(_path: &std::path::Path) {
    // No portable equivalent.
}

#[cfg(all(test, unix, feature = "cache"))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    /// A new file is 0600; an existing one opens without truncating.
    #[test]
    fn open_or_create_is_owner_only_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        drop(super::open_or_create(&path).unwrap());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::write(&path, "kept").unwrap();
        drop(super::open_or_create(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
    }

    /// A link at the path is refused, and its target never created.
    #[test]
    fn open_or_create_refuses_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let (link, target) = (dir.path().join("l"), dir.path().join("t"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(super::open_or_create(&link).is_err());
        assert!(!target.exists());
    }
}
