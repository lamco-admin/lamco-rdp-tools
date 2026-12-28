//! The certificates servers have shown before, as SSH keeps host keys.
//!
//! One line per server: `HOST:PORT SHA256`, the fingerprint `rdpsee cert` prints. A server
//! whose certificate changed gets a new line, and the last one counts, so a single append is
//! all that is ever written and two runs at once can't damage each other's.

use std::{
    fs::OpenOptions,
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};

use crate::{
    cert::{hex_lower, parse_sha256},
    connection::Destination,
};

const PATH_ENV: &str = "RDPDO_KNOWN_CERTIFICATES";

pub(crate) type Fingerprint = [u8; 32];

#[derive(Debug, Clone)]
pub(crate) struct KnownCertificates {
    path: PathBuf,
}

impl KnownCertificates {
    /// The file `RDPDO_KNOWN_CERTIFICATES` names, or `rdpdo/known_certificates` in the
    /// user's configuration directory. `None` for a user who has none.
    pub(crate) fn of_user() -> Option<Self> {
        std::env::var_os(PATH_ENV)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                crate::paths::config_dir().map(|dir| dir.join("rdpdo").join("known_certificates"))
            })
            .map(Self::at)
    }

    pub(crate) fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The fingerprint remembered for `server`. A file that can't be read or understood is
    /// an error and not an unknown server, which would be trusted.
    pub(crate) fn of(&self, server: &Destination) -> Result<Option<Fingerprint>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", self.path.display()));
            }
        };
        let wanted = key(server);
        let mut found = None;
        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let entry = line
                .split_once(char::is_whitespace)
                .and_then(|(name, sha256)| Some((name, parse_sha256(sha256).ok()?)));
            let Some((name, sha256)) = entry else {
                bail!(
                    "{} line {}: expected HOST:PORT and a SHA-256 fingerprint",
                    self.path.display(),
                    number + 1
                );
            };
            if name == wanted {
                found = Some(sha256);
            }
        }
        Ok(found)
    }

    pub(crate) fn remember(&self, server: &Destination, sha256: &Fingerprint) -> Result<()> {
        self.append(&format!("{} {}\n", key(server), hex_lower(sha256)))
            .with_context(|| format!("write {}", self.path.display()))
    }

    fn append(&self, line: &str) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&self.path)?.write_all(line.as_bytes())
    }
}

/// Host names don't tell upper from lower case.
fn key(server: &Destination) -> String {
    server.addr_string().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> KnownCertificates {
        let dir = std::env::temp_dir().join(format!("rdpdo-known-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        KnownCertificates::at(dir.join("rdpdo").join("known_certificates"))
    }

    fn server(text: &str) -> Destination {
        text.parse().unwrap()
    }

    #[test]
    fn the_last_certificate_of_a_server_counts() {
        let known = scratch("last");
        assert_eq!(known.of(&server("Host")).unwrap(), None);
        known.remember(&server("Host"), &[1; 32]).unwrap();
        known.remember(&server("host:3390"), &[2; 32]).unwrap();
        assert_eq!(known.of(&server("hOST")).unwrap(), Some([1; 32]));
        known.remember(&server("host"), &[3; 32]).unwrap();
        assert_eq!(known.of(&server("host")).unwrap(), Some([3; 32]));
        assert_eq!(known.of(&server("host:3390")).unwrap(), Some([2; 32]));
        assert_eq!(known.of(&server("host:3391")).unwrap(), None);
    }

    #[test]
    fn a_file_that_makes_no_sense_isnt_taken_for_an_unknown_server() {
        let known = scratch("broken");
        known.remember(&server("host"), &[1; 32]).unwrap();
        let mut text = std::fs::read_to_string(known.path()).unwrap();
        text.insert_str(0, "# a comment\n\nother:3389 0123\n");
        std::fs::write(known.path(), text).unwrap();
        let error = known.of(&server("host")).unwrap_err().to_string();
        assert!(error.contains("line 3"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_can_write_the_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let known = scratch("mode");
        known.remember(&server("host"), &[1; 32]).unwrap();
        let mode = std::fs::metadata(known.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
