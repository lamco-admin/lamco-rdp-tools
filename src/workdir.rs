//! The one per-user directory for rdpdo's own scratch output: failure screenshots,
//! diff images and the clipboard staging directory.
//!
//! Fixed names directly under a shared temp directory let another local user
//! pre-create or symlink them, and `/tmp` doesn't exist on Windows. The directory
//! is `$XDG_RUNTIME_DIR/rdpdo` when that is set, otherwise
//! `<temp dir>/rdpdo-<user>`, and on Unix it is private to the user (mode 0700).

use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// Where the scratch directory goes, from the environment values that decide it.
fn dir_path(xdg_runtime_dir: Option<OsString>, temp_dir: &Path, user: Option<&str>) -> PathBuf {
    if let Some(runtime) = xdg_runtime_dir.filter(|v| !v.is_empty()) {
        return Path::new(&runtime).join("rdpdo");
    }
    // The name is a single path component, so keep it to characters that can't
    // escape the temp directory or need quoting.
    let name: String = user
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let name = name.trim_start_matches('.');
    let name = if name.is_empty() { "user" } else { name };
    temp_dir.join(format!("rdpdo-{name}"))
}

fn current_user() -> Option<String> {
    ["USER", "USERNAME", "LOGNAME"]
        .iter()
        .find_map(|var| std::env::var(var).ok().filter(|v| !v.is_empty()))
}

/// Create `path` as a directory only the current user can use. An existing
/// directory is accepted only when it is a real directory (not a symlink) that
/// is closed to other users and owned by us.
fn prepare_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }

        let unsafe_dir = |why: &str| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} {why}", path.display()),
            )
        };
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_dir() {
            return Err(unsafe_dir("is not a directory"));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(unsafe_dir("is open to other users"));
        }
        // A file we create there shows who we are: it can't be created in a
        // directory that isn't ours, and as root it exposes the owner mismatch.
        let probe = path.join(format!(".probe-{}", std::process::id()));
        let probe_file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        let ours = probe_file.metadata()?.uid() == meta.uid();
        drop(probe_file);
        std::fs::remove_file(&probe)?;
        if ours {
            Ok(())
        } else {
            Err(unsafe_dir("belongs to another user"))
        }
    }
    #[cfg(not(unix))]
    {
        // The Windows temp directory is already per-user.
        std::fs::create_dir_all(path)
    }
}

/// The scratch directory, created on first use.
pub(crate) fn scratch_dir() -> io::Result<&'static Path> {
    static DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    let resolved = DIR.get_or_init(|| {
        let path = dir_path(
            std::env::var_os("XDG_RUNTIME_DIR"),
            &std::env::temp_dir(),
            current_user().as_deref(),
        );
        prepare_dir(&path)
            .map(|()| path)
            .map_err(|e| format!("can't use scratch directory: {e}"))
    });
    match resolved {
        Ok(path) => Ok(path.as_path()),
        Err(message) => Err(io::Error::other(message.clone())),
    }
}

/// A file path inside the scratch directory. When the directory can't be used a
/// warning is printed once and the plain path is still returned, so a failed
/// save is reported where the caller reports it rather than writing somewhere shared.
pub(crate) fn scratch_file(name: &str) -> PathBuf {
    match scratch_dir() {
        Ok(dir) => dir.join(name),
        Err(e) => {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| eprintln!("warning: {e}"));
            PathBuf::from(name)
        }
    }
}

/// A subdirectory of the scratch directory, created if needed.
pub(crate) fn scratch_subdir(name: &str) -> PathBuf {
    let path = scratch_file(name);
    if scratch_dir().is_ok() {
        let _ = std::fs::create_dir_all(&path);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_dir_wins_when_set() {
        let path = dir_path(
            Some(OsString::from("/run/user/1000")),
            Path::new("/tmp"),
            Some("greg"),
        );
        assert_eq!(path, Path::new("/run/user/1000").join("rdpdo"));
    }

    #[test]
    fn temp_dir_gets_a_per_user_name() {
        let temp = Path::new("tempdir");
        assert_eq!(dir_path(None, temp, Some("greg")), temp.join("rdpdo-greg"));
        // An empty runtime dir counts as unset.
        assert_eq!(
            dir_path(Some(OsString::new()), temp, Some("greg")),
            temp.join("rdpdo-greg")
        );
    }

    #[test]
    fn user_name_cannot_escape_the_temp_dir() {
        let temp = Path::new("tempdir");
        assert_eq!(
            dir_path(None, temp, Some("../../etc")),
            temp.join("rdpdo-etc")
        );
        assert_eq!(dir_path(None, temp, Some("..")), temp.join("rdpdo-user"));
        assert_eq!(dir_path(None, temp, None), temp.join("rdpdo-user"));
    }

    fn fresh_base(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("rdpdo-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn prepare_dir_creates_and_reuses_a_directory() {
        let base = fresh_base("create");
        let dir = base.join("rdpdo");
        prepare_dir(&dir).unwrap();
        assert!(dir.is_dir());
        prepare_dir(&dir).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn prepare_dir_is_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;

        let base = fresh_base("mode");
        let dir = base.join("rdpdo");
        prepare_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn prepare_dir_rejects_an_open_directory() {
        use std::os::unix::fs::PermissionsExt;

        let base = fresh_base("open");
        let dir = base.join("rdpdo");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = prepare_dir(&dir).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn prepare_dir_rejects_a_symlink() {
        let base = fresh_base("link");
        let target = base.join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let link = base.join("rdpdo");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = prepare_dir(&link).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
