//! Documents that the clients of a machine share, such as the order of its sessions in a
//! user interface. tyttyy keeps them and gives their contents no meaning.
//!
//! A document has a version. A client replaces a document only when it names the version that
//! it has read, so two clients cannot overwrite the change of each other without a notice.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::paths;

/// Longer contents are refused: each change goes to every client.
pub const MAX_DOCUMENT: usize = 4 << 20;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Document {
    /// 0: there is no document with the name.
    pub version: u64,
    pub data: Vec<u8>,
}

pub fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join("documents")
}

fn file(state_dir: &Path, name: &str) -> io::Result<PathBuf> {
    if !paths::valid_session_id(name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a document name has letters, digits, - and _",
        ));
    }
    Ok(dir(state_dir).join(name))
}

/// The names of the documents of the machine.
pub fn names(state_dir: &Path) -> Vec<String> {
    let entries = fs::read_dir(dir(state_dir)).into_iter().flatten().flatten();
    entries
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| paths::valid_session_id(name))
        .collect()
}

pub fn read(state_dir: &Path, name: &str) -> io::Result<Document> {
    let bytes = match fs::read(file(state_dir, name)?) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Document::default()),
        Err(err) => return Err(err),
    };
    // The first line is the version.
    let end = bytes.iter().position(|b| *b == b'\n');
    let version = end
        .and_then(|end| std::str::from_utf8(&bytes[..end]).ok())
        .and_then(|line| line.parse().ok());
    match (version, end) {
        (Some(version), Some(end)) => Ok(Document {
            version,
            data: bytes[end + 1..].to_vec(),
        }),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the document {name} has no version"),
        )),
    }
}

/// Replace the version `base` with `data`. The new version is `base + 1`. `Err` in the result
/// is the document that another client wrote in the meantime: nothing changed then.
pub fn replace(
    state_dir: &Path,
    name: &str,
    base: u64,
    data: &[u8],
) -> io::Result<Result<u64, Document>> {
    let path = file(state_dir, name)?;
    if data.len() > MAX_DOCUMENT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the document is too large",
        ));
    }
    paths::ensure_private_dir(&dir(state_dir))?;
    // Fronts are processes of their own. The lock file has a dot, so it is no document.
    let _lock = lock(&dir(state_dir).join(".lock"))?;
    let now = read(state_dir, name)?;
    if now.version != base {
        return Ok(Err(now));
    }
    let version = base + 1;
    let new = dir(state_dir).join(format!(".{name}.new"));
    let mut out = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&new)?;
    out.write_all(format!("{version}\n").as_bytes())?;
    out.write_all(data)?;
    out.sync_data()?;
    fs::rename(&new, &path)?;
    Ok(Ok(version))
}

fn lock(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tyttyy-doc-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn only_the_client_that_has_the_last_version_can_replace() {
        let dir = state("replace");
        assert_eq!(read(&dir, "spaces").unwrap(), Document::default());
        assert_eq!(replace(&dir, "spaces", 0, b"a\nb").unwrap(), Ok(1));
        let now = Document {
            version: 1,
            data: b"a\nb".to_vec(),
        };
        assert_eq!(replace(&dir, "spaces", 0, b"c").unwrap(), Err(now.clone()));
        assert_eq!(read(&dir, "spaces").unwrap(), now);
        assert_eq!(replace(&dir, "spaces", 1, b"").unwrap(), Ok(2));
        assert_eq!(read(&dir, "spaces").unwrap().version, 2);
        assert_eq!(names(&dir), ["spaces"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_name_is_no_path() {
        let dir = state("name");
        for name in ["", "../x", "a/b", ".lock"] {
            assert!(read(&dir, name).is_err(), "{name}");
            assert!(replace(&dir, name, 0, b"").is_err(), "{name}");
        }
    }
}
