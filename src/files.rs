//! The files of this machine that a client asks for: names by a pattern, and what a process has
//! open.

use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::proto::FileInfo;

/// The most files in one answer.
const MAX_FILES: usize = 4096;

/// `~` or `$NAME` at the start of a path: the home directory, or a variable of this process.
/// `None` when it is not set, or when the path is not absolute.
pub fn expand(path: &str) -> Option<String> {
    let (first, rest) = path.split_at(path.find('/').unwrap_or(path.len()));
    let start = match first.strip_prefix('$') {
        Some(name) => std::env::var(name).ok()?,
        None if first == "~" => std::env::var("HOME").ok()?,
        None => first.to_owned(),
    };
    let path = format!("{start}{rest}");
    path.starts_with('/').then_some(path)
}

/// Whether `name` is `pattern`, where each `*` stands for any text.
fn matches(pattern: &str, name: &str) -> bool {
    let Some((start, rest)) = pattern.split_once('*') else {
        return pattern == name;
    };
    let Some(mut name) = name.strip_prefix(start) else {
        return false;
    };
    let mut parts: Vec<&str> = rest.split('*').collect();
    let end = parts.pop().unwrap_or("");
    for part in parts {
        let Some(at) = name.find(part) else {
            return false;
        };
        name = &name[at + part.len()..];
    }
    name.ends_with(end)
}

fn info(path: &Path) -> Option<FileInfo> {
    let meta = path.metadata().ok()?;
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH);
    Some(FileInfo {
        path: path.to_str()?.to_owned(),
        is_dir: meta.is_dir(),
        size: meta.len(),
        modified_ms: modified.unwrap_or_default().as_millis() as u64,
    })
}

/// The files and folders that `patterns` name, those of the first one first. A `*` is a part of
/// one name.
pub fn find(patterns: &[String]) -> Vec<FileInfo> {
    let mut found = Vec::new();
    for pattern in patterns.iter().filter_map(|pattern| expand(pattern)) {
        let mut paths = vec![PathBuf::from("/")];
        for part in pattern.split('/').filter(|part| !part.is_empty()) {
            if !part.contains('*') {
                for path in &mut paths {
                    path.push(part);
                }
                continue;
            }
            let mut next = Vec::new();
            for folder in &paths {
                for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                    if entry.file_name().to_str().is_some_and(|n| matches(part, n)) {
                        next.push(entry.path());
                    }
                }
            }
            next.sort_unstable();
            paths = next;
        }
        let room = MAX_FILES - found.len();
        found.extend(paths.iter().filter_map(|path| info(path)).take(room));
    }
    found
}

/// The regular files that the process `pid` has open.
pub fn open_files(pid: u32) -> io::Result<Vec<FileInfo>> {
    let files = open_paths(pid)?.into_iter().filter(|p| p.is_absolute());
    let files = files.filter(|path| path.is_file());
    Ok(files.filter_map(|path| info(&path)).collect())
}

#[cfg(target_os = "linux")]
fn open_paths(pid: u32) -> io::Result<Vec<PathBuf>> {
    let files = std::fs::read_dir(format!("/proc/{pid}/fd"))?;
    let files = files.flatten();
    Ok(files
        .filter_map(|file| std::fs::read_link(file.path()).ok())
        .collect())
}

#[cfg(not(target_os = "linux"))]
fn open_paths(pid: u32) -> io::Result<Vec<PathBuf>> {
    let output = std::process::Command::new("/usr/sbin/lsof")
        .args(["-n", "-P", "-Fn", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .output()?;
    let lines = String::from_utf8_lossy(&output.stdout);
    let names = lines.lines().filter_map(|line| line.strip_prefix('n'));
    Ok(names.map(PathBuf::from).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_star_is_any_text() {
        for (pattern, name, is) in [
            ("a", "a", true),
            ("a", "ab", false),
            ("*", ".x", true),
            ("*-id.jsonl", "r-1-id.jsonl", true),
            ("*-id.jsonl", "id.jsonl", false),
            ("a*b*c", "a-b-b-c", true),
            ("a*b*c", "a-c", false),
            ("ab*ba", "aba", false),
            ("a*a", "a", false),
        ] {
            assert_eq!(matches(pattern, name), is, "{pattern} {name}");
        }
    }

    #[test]
    fn a_path_starts_at_the_home_or_a_variable() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand("~/a"), Some(format!("{home}/a")));
        assert_eq!(expand("$HOME"), Some(home));
        assert_eq!(expand("$TYTTYY_NO_SUCH/a"), None);
        assert_eq!(expand("a/b"), None);
        assert_eq!(expand("/a/~"), Some("/a/~".to_owned()));
    }

    #[test]
    fn finds_in_folders_and_open_files() {
        let dir = std::env::temp_dir().join(format!("tyttyy-find-{}", std::process::id()));
        for day in ["1", "2"] {
            std::fs::create_dir_all(dir.join(day)).unwrap();
        }
        std::fs::write(dir.join("2/a-x.jsonl"), "12345").unwrap();
        let root = dir.to_str().unwrap();
        let ask = |pattern: &str| find(&[format!("{root}/{pattern}")]);
        let found = ask("*/*-x.jsonl");
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].size, found[0].is_dir), (5, false));
        assert!(found[0].path.ends_with("/2/a-x.jsonl") && found[0].modified_ms > 0);
        assert_eq!(ask("*").iter().filter(|f| f.is_dir).count(), 2);
        assert!(ask("3/x").is_empty());

        let _open = std::fs::File::open(dir.join("2/a-x.jsonl")).unwrap();
        let open = open_files(std::process::id()).unwrap();
        assert!(open.iter().any(|f| f.path.ends_with("/2/a-x.jsonl")));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
