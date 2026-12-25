//! Which devices of the owner get in: a file with one device in each line, that `pytty` reads
//! too.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

/// A device as Tailscale knows it, not as it calls itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Device {
    /// Its MagicDNS name with the tailnet.
    pub name: String,
    /// It never changes and no other device gets it, unlike the name.
    pub id: String,
    /// `None`: a device with tags has no user.
    pub login: Option<String>,
}

pub struct Devices {
    /// The entries of the command line.
    fixed: Vec<String>,
    file: Option<PathBuf>,
    /// The file is the one of the command line.
    is_named: bool,
    /// There is a list, also when its file is missing: then nobody gets in. Else an editor
    /// that writes the file again, or a wrong path, would let in all devices.
    listed: AtomicBool,
}

impl Devices {
    /// `named`: the file of the command line, which must exist. `usual`: the one that counts
    /// when it exists.
    pub fn new(fixed: Vec<String>, named: Option<PathBuf>, usual: Option<PathBuf>) -> Self {
        Self {
            listed: AtomicBool::new(!fixed.is_empty() || named.is_some()),
            is_named: named.is_some(),
            file: named.or(usual),
            fixed,
        }
    }

    /// The entries of now. `None`: there is no list, so each device of the owner gets in.
    fn entries(&self) -> io::Result<Option<Vec<String>>> {
        let mut all = self.fixed.clone();
        if let Some(file) = &self.file {
            match std::fs::read_to_string(file) {
                Ok(text) => {
                    self.listed.store(true, Ordering::Relaxed);
                    all.extend(parse(&text));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    // A link to a file that is gone was meant as a list.
                    self.listed.fetch_or(file.is_symlink(), Ordering::Relaxed);
                    if self.fixed.is_empty() && self.listed.load(Ordering::Relaxed) {
                        let why = format!("the list {} is missing", file.display());
                        return Err(io::Error::other(why));
                    }
                }
                Err(err) => {
                    let why = format!("cannot read the list {}: {err}", file.display());
                    return Err(io::Error::other(why));
                }
            }
        }
        Ok(self.listed.load(Ordering::Relaxed).then_some(all))
    }

    pub fn check(&self, device: &Device) -> io::Result<()> {
        match self.entries()? {
            Some(entries) if !entries.iter().any(|entry| matches(entry, device)) => {
                Err(io::Error::other("it is not in the list of devices"))
            }
            _ => Ok(()),
        }
    }

    /// The same for a device that is connected. It asks again after a second before it says no,
    /// because an editor can be writing the file.
    pub fn check_again(&self, device: &Device) -> io::Result<()> {
        self.check(device).or_else(|_| {
            thread::sleep(Duration::from_secs(1));
            self.check(device)
        })
    }

    /// The options that give the same list to another process.
    pub fn options(&self) -> Vec<OsString> {
        let fixed = self.fixed.iter().map(OsString::from);
        let mut all: Vec<_> = fixed.flat_map(|entry| ["--device".into(), entry]).collect();
        if let Some(file) = self.file.as_ref().filter(|_| self.is_named) {
            all.extend(["--devices".into(), file.into()]);
        }
        all
    }

    /// For the log at the start.
    pub fn describe(&self) -> String {
        match (self.entries(), &self.file) {
            (Ok(Some(entries)), _) => format!("only the devices of the list: {}", entries.len()),
            (Ok(None), Some(file)) => format!(
                "ALL devices of the owner, because there is no list in {}",
                file.display()
            ),
            (Ok(None), None) => "ALL devices of the owner, because there is no list".into(),
            (Err(err), _) => format!("nobody: {err}"),
        }
    }
}

/// One device in each line. A `#` starts a comment.
fn parse(text: &str) -> impl Iterator<Item = String> {
    // An editor of Windows can write the mark at the start.
    let lines = text.trim_start_matches('\u{feff}').lines();
    lines
        .map(|line| line.split('#').next().unwrap_or("").trim().to_owned())
        .filter(|entry| !entry.is_empty())
}

/// An entry is the id, the full name, or the name without the tailnet.
fn matches(entry: &str, device: &Device) -> bool {
    let name = device.name.trim_end_matches('.');
    let entry = entry.trim_end_matches('.');
    if entry.is_empty() {
        return false;
    }
    let short = name.split('.').next().unwrap_or("");
    entry == device.id || entry.eq_ignore_ascii_case(name) || entry.eq_ignore_ascii_case(short)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, id: &str) -> Device {
        Device {
            name: name.into(),
            id: id.into(),
            login: None,
        }
    }

    #[test]
    fn an_entry_is_an_id_or_a_name() {
        let phone = device("phone.tail1.ts.net.", "nAbc1CNTRL");
        for entry in [
            "nAbc1CNTRL",
            "phone",
            "Phone",
            "phone.tail1.ts.net",
            "phone.tail1.ts.net.",
        ] {
            assert!(matches(entry, &phone), "{entry}");
        }
        for entry in [
            "nabc1cntrl",
            "phon",
            "phone-1",
            "phone.tail1",
            "phone.tail2.ts.net",
            ".",
            "",
        ] {
            assert!(!matches(entry, &phone), "{entry}");
        }
        // An answer without a name or an id matches nothing.
        for entry in ["", ".", "phone"] {
            assert!(!matches(entry, &device("", "")), "{entry:?}");
        }
    }

    #[test]
    fn a_file_has_comments() {
        let text = "\u{feff}# mine\r\nphone  # the new one\r\n\r\n  nAbc1CNTRL\n#laptop\n";
        assert_eq!(parse(text).collect::<Vec<_>>(), ["phone", "nAbc1CNTRL"]);
    }

    #[test]
    fn the_file_counts_at_once_and_a_missing_one_lets_nobody_in() {
        let file = std::env::temp_dir().join(format!("tyttyy-devices-{}", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let (phone, server) = (
            device("phone.a.ts.net.", "n1"),
            device("db.a.ts.net.", "n2"),
        );
        let gets_in = |list: &Devices| [&phone, &server].map(|device| list.check(device).is_ok());

        let named = Devices::new(Vec::new(), Some(file.clone()), None);
        assert_eq!(gets_in(&named), [false, false], "a wrong path");
        let fixed = Devices::new(vec!["n2".into()], None, Some(file.clone()));
        assert_eq!(gets_in(&fixed), [false, true]);
        let usual = Devices::new(Vec::new(), None, Some(file.clone()));
        assert_eq!(gets_in(&usual), [true, true]);

        std::fs::write(&file, "phone\n").unwrap();
        assert_eq!(gets_in(&named), [true, false]);
        assert_eq!(gets_in(&fixed), [true, true]);
        assert_eq!(gets_in(&usual), [true, false]);
        std::fs::write(&file, "# nobody\n").unwrap();
        assert_eq!(gets_in(&usual), [false, false]);
        std::fs::write(&file, b"phone\n\xff\n").unwrap();
        assert_eq!(gets_in(&usual), [false, false], "not a text");
        std::fs::remove_file(&file).unwrap();
        assert_eq!(gets_in(&usual), [false, false], "it had a list");
        std::os::unix::fs::symlink("/no/such/list", &file).unwrap();
        let linked = Devices::new(Vec::new(), None, Some(file.clone()));
        assert_eq!(gets_in(&linked), [false, false], "a link to nothing");
        std::fs::remove_file(&file).unwrap();
    }
}
