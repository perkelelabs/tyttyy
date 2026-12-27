//! Which devices of the owner get in: a file with one device in each line, that `pytty` reads
//! too.

use std::ffi::OsString;
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

const MAX_LIST: u64 = 256 << 10;

/// A device as Tailscale knows it, not as it calls itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Device {
    /// Its MagicDNS name with the tailnet.
    pub name: String,
    /// It never changes and no other device gets it, unlike the name.
    pub id: String,
    /// `None`: a device with tags has no user.
    pub login: Option<String>,
    pub user_id: u64,
}

pub struct Devices {
    /// The entries of the command line.
    fixed: Vec<String>,
    file: Option<PathBuf>,
    /// Only the id of a device counts, not its name.
    ids_only: bool,
}

impl Devices {
    pub fn new(fixed: Vec<String>, named: Option<PathBuf>, usual: Option<PathBuf>) -> Self {
        Self {
            file: named.or(usual),
            fixed,
            ids_only: false,
        }
    }

    /// Only an id lets a device in: its user can give it any name, also one that another
    /// device has in the list.
    pub fn only_ids(mut self) -> Self {
        self.ids_only = true;
        self
    }

    fn entries(&self) -> io::Result<Vec<String>> {
        let path = self.file.as_ref().ok_or_else(|| {
            io::Error::other(
                "set --devices /path/to/tyttyy/devices and add one Tailscale device ID per line",
            )
        })?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        // Not to wait for a pipe or a terminal that has the name of the list.
        #[cfg(unix)]
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        let file = options
            .open(path)
            .map_err(|err| {
                io::Error::new(err.kind(), format!(
                    "{}: {err}. To allow a device, add its Tailscale ID on its own line in this file",
                    path.display()
                ))
            })?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("expected a regular devices file"));
        }
        let mut text = String::new();
        if file.take(MAX_LIST + 1).read_to_string(&mut text)? > MAX_LIST as usize {
            return Err(io::Error::other("devices file too large"));
        }
        let mut all = self.fixed.clone();
        all.extend(parse(&text));
        if !all.iter().all(|entry| valid_entry(entry)) {
            return Err(io::Error::other("invalid devices entry"));
        }
        Ok(all)
    }

    pub fn check(&self, device: &Device) -> io::Result<()> {
        let listed = |entry: &String| match self.ids_only {
            true => *entry == device.id,
            false => matches(entry, device),
        };
        if self.entries()?.iter().any(listed) {
            Ok(())
        } else {
            Err(io::Error::other("it is not in the list of devices"))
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
        if let Some(file) = &self.file {
            all.push("--devices".into());
            all.push(file.into());
        }
        if self.ids_only {
            all.push("--ids-only".into());
        }
        all
    }

    /// For the log at the start.
    pub fn describe(&self) -> String {
        match self.entries() {
            Ok(entries) => format!("only the devices of the list: {}", entries.len()),
            Err(err) => format!("nobody: {err}"),
        }
    }
}

pub(crate) fn valid_entry(entry: &str) -> bool {
    let entry = entry.strip_suffix('.').unwrap_or(entry);
    entry.len() <= 253
        && entry.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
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
    // A DNS label that looks like a stable ID cannot stand in for that ID.
    let lower = entry.trim_end_matches('.').to_ascii_lowercase();
    if lower.starts_with('n') && lower.ends_with("cntrl") {
        return entry == device.id;
    }
    let name = device.name.trim_end_matches('.');
    let entry = entry.trim_end_matches('.');
    if entry.is_empty() {
        return false;
    }
    let short = name.split('.').next().unwrap_or("");
    entry == device.id || entry.eq_ignore_ascii_case(name) || entry.eq_ignore_ascii_case(short)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn device(name: &str, id: &str) -> Device {
        Device {
            name: name.into(),
            id: id.into(),
            login: None,
            user_id: 0,
        }
    }

    #[test]
    fn a_list_of_ids_takes_no_name() {
        let device = device("abc123.tail1.ts.net.", "nXyz9CNTRL");
        let empty = std::env::temp_dir().join(format!("tyttyy-ids-{}", std::process::id()));
        std::fs::write(&empty, "").unwrap();
        let list = |entry: &str| Devices::new(vec![entry.into()], Some(empty.clone()), None);
        assert!(list("abc123").check(&device).is_ok());
        assert!(list("abc123").only_ids().check(&device).is_err());
        assert!(list("nXyz9CNTRL").only_ids().check(&device).is_ok());
        let _ = std::fs::remove_file(&empty);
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
        let impostor = device("nabc1cntrl.tail1.ts.net.", "nOtherCNTRL");
        assert!(!matches("nAbc1CNTRL", &impostor));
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
        assert_eq!(gets_in(&fixed), [false, false]);
        let usual = Devices::new(Vec::new(), None, Some(file.clone()));
        assert_eq!(gets_in(&usual), [false, false]);
        assert_eq!(gets_in(&Devices::new(vec![], None, None)), [false, false]);
        let both = Devices::new(vec!["n2".into()], Some(file.clone()), None);
        assert_eq!(gets_in(&both), [false, false]);
        std::fs::write(&file, "phone\nbad entry").unwrap();
        assert_eq!(gets_in(&both), [false, false]);
        std::fs::write(&file, "phone\n".repeat(MAX_LIST as usize / 6 + 1)).unwrap();
        assert_eq!(gets_in(&both), [false, false]);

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
        let parent = Devices::new(vec!["n2".into()], None, Some(file.join("devices")));
        assert_eq!(gets_in(&parent), [false, false], "a broken directory link");
        std::fs::remove_file(&file).unwrap();
    }
}
