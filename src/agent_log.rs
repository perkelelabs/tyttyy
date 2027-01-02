//! The log that a coding agent keeps of its conversation: which file it is for the agent that runs
//! in a session. A client names only the session, so it reads no other file.
//!
//! What an agent shows on its screen is not used here. Where a process does not say which
//! conversation it has, the answer is not `Sure`, and the client must not show it as if it were.

use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::json::Json;

/// The largest part of a file that is read here: the start, or a small state file.
const MAX_HEAD: u64 = 1 << 20;
/// Programs that can run an agent as a script.
#[cfg(unix)]
const RUNTIMES: [&str; 4] = ["node", "bun", "deno", "python3"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Certainty {
    /// The process names this conversation.
    Sure = 0,
    /// The only conversation that fits the process. Compare it with the screen.
    Likely = 1,
    /// The conversation has no file yet: nobody wrote a message.
    Empty = 2,
    /// Several fit, or none.
    Unknown = 3,
    /// No agent runs in the foreground of the session.
    NoAgent = 4,
}

impl Certainty {
    pub fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Sure,
            1 => Self::Likely,
            2 => Self::Empty,
            4 => Self::NoAgent,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentLog {
    /// `claude`, `codex` or `agy`.
    pub agent: String,
    pub certainty: Certainty,
    pub conversation: String,
    pub path: PathBuf,
    /// Which file it is, whatever its name: another one can take its place.
    pub file: String,
    pub size: u64,
    /// What the agent says that it does: `busy`, `idle`, `waiting`. Only Claude Code does.
    pub status: String,
}

impl AgentLog {
    fn new(agent: &str, certainty: Certainty) -> Self {
        Self {
            agent: agent.to_owned(),
            certainty,
            conversation: String::new(),
            path: PathBuf::new(),
            file: String::new(),
            size: 0,
            status: String::new(),
        }
    }

    fn at(agent: &str, certainty: Certainty, conversation: &str, path: PathBuf) -> Self {
        let mut log = Self::new(agent, certainty);
        conversation.clone_into(&mut log.conversation);
        match path.metadata().ok().filter(Metadata::is_file) {
            Some(info) => {
                log.file = identity(&info);
                log.size = info.len();
                log.path = path;
            }
            None => log.certainty = Certainty::Empty,
        }
        log
    }

    /// Looks at the size again. `false` when the file is gone or another one.
    pub fn refresh(&mut self) -> bool {
        match self.path.metadata() {
            Ok(info) if identity(&info) == self.file => {
                self.size = info.len();
                true
            }
            _ => false,
        }
    }

    /// The file, when it is still the same one.
    pub fn open(&self) -> io::Result<File> {
        let file = open_no_follow(&self.path)?;
        let info = file.metadata()?;
        if !info.is_file() || identity(&info) != self.file {
            return Err(io::Error::other("the log is another file now"));
        }
        Ok(file)
    }
}

#[cfg(unix)]
fn open_no_follow(path: &Path) -> io::Result<File> {
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    OpenOptions::new().read(true).custom_flags(flags).open(path)
}

/// Opens a link as the link itself, so that the check for a file refuses it.
#[cfg(windows)]
fn open_no_follow(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(unix)]
fn identity(info: &Metadata) -> String {
    format!("{:x}-{:x}", info.dev(), info.ino())
}

/// `std` gives no stable file id: the time of creation tells a replaced file apart.
#[cfg(windows)]
fn identity(info: &Metadata) -> String {
    use std::os::windows::fs::MetadataExt;
    format!("{:x}", info.creation_time())
}

/// Conversations have a UUID. Nothing else becomes a part of a path.
fn is_id(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, b)| match at {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn head(path: &Path) -> Option<String> {
    let mut text = Vec::new();
    let file = File::open(path).ok()?;
    file.take(MAX_HEAD).read_to_end(&mut text).ok()?;
    Some(String::from_utf8_lossy(&text).into_owned())
}

fn entries(folder: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries.map(|entry| entry.path())
}

fn modified(path: &Path) -> Option<SystemTime> {
    path.metadata().ok()?.modified().ok()
}

/// Finds the log of a session again and again. It remembers what does not change.
#[derive(Default)]
pub struct Finder {
    /// The directory of the conversation in each file of Codex; `None` when it is not one of
    /// its terminal program.
    codex: HashMap<PathBuf, Option<PathBuf>>,
}

impl Finder {
    /// `leader`: the process group in the foreground of the session. `hint`: the conversation that
    /// Codex shows on its screen.
    pub fn find(&mut self, leader: u32, hint: &str) -> AgentLog {
        let Some(process) = process::agent(leader) else {
            return AgentLog::new("", Certainty::NoAgent);
        };
        match process.agent {
            "claude" => claude(&process),
            "codex" => self.codex(&process, hint),
            _ => agy(&process),
        }
    }

    /// One process of Codex writes the files of all its terminals, so the one of a session has
    /// none open.
    fn codex(&mut self, process: &Process, hint: &str) -> AgentLog {
        let unknown = AgentLog::new("codex", Certainty::Unknown);
        let Some(data) = process.folder("CODEX_HOME", ".codex") else {
            return unknown;
        };
        let started = process.started.unwrap_or_else(SystemTime::now);
        let named = |path: &Path| {
            let stem = path.file_stem()?.to_str()?;
            let id = stem.get(stem.len().checked_sub(36)?..)?;
            (path.extension()? == "jsonl" && is_id(id)).then(|| id.to_owned())
        };
        let resumed = (process.args.iter())
            .skip_while(|arg| *arg != "resume")
            .find(|arg| is_id(arg));
        // Folders for the year, the month and the day.
        let days = entries(&data.join("sessions"))
            .flat_map(|year| entries(&year).collect::<Vec<_>>())
            .flat_map(|month| entries(&month).collect::<Vec<_>>());
        let mut found: Vec<(String, PathBuf)> = Vec::new();
        for path in days.flat_map(|day| entries(&day).collect::<Vec<_>>()) {
            let Some(id) = named(&path) else { continue };
            let fresh = || modified(&path).is_some_and(|time| time >= started);
            let resumed = resumed.is_some_and(|resumed| *resumed == id);
            if !hint.is_empty() {
                if id == hint && (resumed || self.fits(&path, process) || fresh()) {
                    return AgentLog::at("codex", Certainty::Sure, &id, path);
                }
            } else if resumed || (fresh() && self.fits(&path, process)) {
                found.push((id, path));
            }
        }
        match found.pop() {
            Some((id, path)) if found.is_empty() => {
                AgentLog::at("codex", Certainty::Likely, &id, path)
            }
            _ => unknown,
        }
    }

    /// Whether a terminal of Codex in the directory of `process` made the file.
    fn fits(&mut self, path: &Path, process: &Process) -> bool {
        let read = || {
            let text = head(path)?;
            let meta = Json::parse(text.lines().next()?)?;
            let meta = meta.get("payload")?;
            let origin = meta.get("originator")?.text()?;
            let cwd = meta.get("cwd")?.text()?;
            origin.contains("tui").then(|| PathBuf::from(cwd))
        };
        let cwd = self.codex.entry(path.to_owned()).or_insert_with(read);
        cwd.is_some() && *cwd == process.cwd
    }
}

/// The control socket that the program in the foreground names, such as one that runs an agent in a
/// container. Only the user of this process can be asked, because the environment of others cannot
/// be read.
pub fn control(leader: u32) -> Option<PathBuf> {
    let process = process::agent(leader)?;
    let path = PathBuf::from(process.variables.get("TYTTYY_CONTROL")?);
    path.is_absolute().then_some(path)
}

/// Claude Code writes what it does now to `sessions/<pid>.json`.
fn claude(process: &Process) -> AgentLog {
    let unknown = AgentLog::new("claude", Certainty::Unknown);
    let Some(data) = process.folder("CLAUDE_CONFIG_DIR", ".claude") else {
        return unknown;
    };
    let text = head(&data.join(format!("sessions/{}.json", process.pid)));
    let Some(session) = text.and_then(|text| Json::parse(&text)) else {
        return unknown;
    };
    let of = |key: &str| session.get(key).and_then(Json::text).unwrap_or("");
    // Else it is from an older process with this number.
    let started = of("procStart");
    let same = started.is_empty() || process.ticks.is_empty() || started == process.ticks;
    let id = of("sessionId");
    if !same || !is_id(id) {
        return unknown;
    }
    // The folder has the name of the directory where the conversation started, which is not
    // always the one of the process now.
    let name = format!("{id}.jsonl");
    let files = entries(&data.join("projects")).map(|folder| folder.join(&name));
    let newest = files
        .filter_map(|path| Some((modified(&path)?, path)))
        .max();
    let path = newest.map(|(_, path)| path).unwrap_or_default();
    let mut log = AgentLog::at("claude", Certainty::Sure, id, path);
    of("status").clone_into(&mut log.status);
    log
}

/// Antigravity has `presence/<conversation>.lock` open.
fn agy(process: &Process) -> AgentLog {
    let mut locks: Vec<PathBuf> = process::open_files(process.pid)
        .into_iter()
        .filter(|path| path.parent().is_some_and(|p| p.ends_with("presence")))
        .filter(|path| path.extension().is_some_and(|e| e == "lock"))
        .collect();
    locks.sort();
    locks.dedup();
    let [lock] = &locks[..] else {
        return AgentLog::new("agy", Certainty::Unknown);
    };
    let id = lock.file_stem().and_then(|name| name.to_str());
    let data = lock.parent().and_then(Path::parent);
    let (Some(id), Some(data)) = (id.filter(|id| is_id(id)), data) else {
        return AgentLog::new("agy", Certainty::Unknown);
    };
    let logs = data.join("brain").join(id).join(".system_generated/logs");
    // The other one has only the start of long texts.
    let path = ["transcript_full.jsonl", "transcript.jsonl"]
        .map(|name| logs.join(name))
        .into_iter()
        .find(|path| path.is_file())
        .unwrap_or_default();
    AgentLog::at("agy", Certainty::Sure, id, path)
}

#[derive(Debug, Default)]
struct Process {
    agent: &'static str,
    pid: u32,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    /// The variables that name a folder, where the system shows them.
    variables: HashMap<String, String>,
    /// When it started, as the system counts it.
    ticks: String,
    started: Option<SystemTime>,
}

impl Process {
    fn folder(&self, variable: &str, name: &str) -> Option<PathBuf> {
        let of = |key: &str| {
            let own = || std::env::var(key).ok();
            let value = match self.variables.is_empty() {
                true => own(),
                false => self.variables.get(key).cloned(),
            };
            value.filter(|value| value.starts_with('/'))
        };
        let folder = of(variable).map(PathBuf::from);
        folder.or_else(|| Some(PathBuf::from(of("HOME")?).join(name)))
    }
}

/// The agent that a command line starts, also through a runtime such as `node`.
#[cfg(unix)]
fn agent_of(name: &str, args: &[String]) -> Option<&'static str> {
    let base = |path: &str| {
        let name = path.rsplit('/').next().unwrap_or(path);
        let name = name.strip_suffix(".js").unwrap_or(name);
        match name {
            "claude" => Some("claude"),
            "codex" => Some("codex"),
            "agy" | "antigravity" => Some("agy"),
            _ => None,
        }
    };
    let program = args.first().map_or("", String::as_str);
    let runtime = RUNTIMES.contains(&program.rsplit('/').next().unwrap_or(""));
    let script = args.get(1).filter(|_| runtime);
    (base(name).or_else(|| base(program))).or_else(|| base(script?))
}

/// The agent nearest to the leader of its process group: a wrapper such as `env` can be the
/// leader, and an agent can start another one.
#[cfg(unix)]
fn nearest(
    leader: u32,
    parents: &HashMap<u32, u32>,
    agent: impl Fn(u32) -> Option<&'static str>,
) -> Option<(u32, &'static str)> {
    let mut level = vec![leader];
    for _ in 0..16 {
        let mut found = level.iter().filter_map(|pid| Some((*pid, agent(*pid)?)));
        if let Some(first) = found.next() {
            // Two next to each other: which one has the screen cannot be known.
            return found.next().is_none().then_some(first);
        }
        level = (parents.iter())
            .filter(|(pid, parent)| level.contains(parent) && *pid != *parent)
            .map(|(pid, _)| *pid)
            .collect();
    }
    None
}

#[cfg(target_os = "linux")]
mod process {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    /// The parent, the group and the start of a process.
    fn stat(pid: u32) -> Option<(u32, u32, String)> {
        let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The name can have spaces and brackets.
        let words: Vec<&str> = text[text.rfind(')')? + 1..].split_whitespace().collect();
        let number = |at: usize| words.get(at)?.parse().ok();
        Some((number(1)?, number(2)?, (*words.get(19)?).to_owned()))
    }

    fn texts(path: String) -> Vec<String> {
        let bytes = fs::read(path).unwrap_or_default();
        let parts = bytes.split(|b| *b == 0).filter(|part| !part.is_empty());
        parts
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect()
    }

    fn started(ticks: &str) -> Option<SystemTime> {
        let stat = fs::read_to_string("/proc/stat").ok()?;
        let boot = stat.lines().find_map(|line| line.strip_prefix("btime "))?;
        let ticks: u64 = ticks.parse().ok()?;
        let seconds = ticks / rustix::param::clock_ticks_per_second().max(1);
        Some(UNIX_EPOCH + Duration::from_secs(boot.trim().parse::<u64>().ok()? + seconds))
    }

    pub fn agent(leader: u32) -> Option<Process> {
        let pids = entries(Path::new("/proc"))
            .filter_map(|path| path.file_name()?.to_str()?.parse::<u32>().ok());
        let group = pids.filter_map(|pid| {
            let (parent, group, _) = stat(pid)?;
            (group == leader).then_some((pid, parent))
        });
        let args = |pid: u32| texts(format!("/proc/{pid}/cmdline"));
        let (pid, agent) = nearest(leader, &group.collect(), |pid| {
            let name = fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
            agent_of(name.trim(), &args(pid))
        })?;
        let ticks = stat(pid)?.2;
        let variables = texts(format!("/proc/{pid}/environ")).into_iter();
        let wanted = ["HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "TYTTYY_CONTROL"];
        let variables = variables
            .filter_map(|text| {
                text.split_once('=')
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
            })
            .filter(|(key, _)| wanted.contains(&key.as_str()));
        Some(Process {
            agent,
            pid,
            args: args(pid),
            cwd: fs::read_link(format!("/proc/{pid}/cwd")).ok(),
            variables: variables.collect(),
            started: started(&ticks),
            ticks,
        })
    }

    pub fn open_files(pid: u32) -> Vec<PathBuf> {
        entries(Path::new(&format!("/proc/{pid}/fd")))
            .filter_map(|file| fs::read_link(file).ok())
            .collect()
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
mod process {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    fn output(program: &str, args: &[&str]) -> String {
        let output = Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        output.map_or_else(
            |_| String::new(),
            |output| String::from_utf8_lossy(&output.stdout).into_owned(),
        )
    }

    /// `[[days-]hours:]minutes:seconds`
    fn age(text: &str) -> Option<Duration> {
        let (days, rest) = text.split_once('-').unwrap_or(("0", text));
        let clock = rest.split(':').try_fold(0, |sum: u64, part| {
            Some(sum * 60 + part.parse::<u64>().ok()?)
        })?;
        Some(Duration::from_secs(
            days.parse::<u64>().ok()? * 86400 + clock,
        ))
    }

    pub fn agent(leader: u32) -> Option<Process> {
        let table = output(
            "/bin/ps",
            &["-axww", "-o", "pid=,ppid=,pgid=,etime=,command="],
        );
        let mut parents = HashMap::new();
        let mut rows = HashMap::new();
        for line in table.lines() {
            let mut words = line.split_whitespace();
            let mut number = || words.next()?.parse::<u32>().ok();
            let (Some(pid), Some(parent), Some(group)) = (number(), number(), number()) else {
                continue;
            };
            if group == leader {
                let age = words.next().and_then(age);
                parents.insert(pid, parent);
                rows.insert(pid, (age, words.map(str::to_owned).collect::<Vec<_>>()));
            }
        }
        let (pid, agent) = nearest(leader, &parents, |pid| agent_of("", &rows.get(&pid)?.1))?;
        let (age, args) = rows.remove(&pid)?;
        Some(Process {
            agent,
            pid,
            args,
            cwd: crate::pty::process_cwd(pid),
            // The age has whole seconds.
            started: age
                .and_then(|age| SystemTime::now().checked_sub(age + Duration::from_secs(1))),
            ..Process::default()
        })
    }

    pub fn open_files(pid: u32) -> Vec<PathBuf> {
        let list = output(
            "/usr/sbin/lsof",
            &["-n", "-P", "-Fn", "-p", &pid.to_string()],
        );
        let names = list.lines().filter_map(|line| line.strip_prefix('n'));
        names.map(PathBuf::from).collect()
    }
}

/// Not ported: no agent is found on Windows yet.
#[cfg(windows)]
mod process {
    use super::*;

    pub fn agent(_leader: u32) -> Option<Process> {
        None
    }

    pub fn open_files(_pid: u32) -> Vec<PathBuf> {
        Vec::new()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;

    const A: &str = "01a2a979-287c-70f0-b250-da16011ecc19";
    const B: &str = "01a2a978-53b0-7083-9806-d0a2f0d4e834";

    struct Home(PathBuf);

    impl Home {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("tyttyy-log-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }

        fn write(&self, path: &str, text: &str) -> PathBuf {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        fn process(&self, agent: &'static str) -> Process {
            let home = self.0.to_str().unwrap().to_owned();
            Process {
                agent,
                pid: 7,
                variables: HashMap::from([("HOME".to_owned(), home)]),
                ticks: "42".to_owned(),
                cwd: Some("/work".into()),
                started: Some(SystemTime::now() - Duration::from_secs(5)),
                ..Process::default()
            }
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn claude_names_its_conversation() {
        let home = Home::new("claude");
        let process = home.process("claude");
        assert_eq!(claude(&process).certainty, Certainty::Unknown);
        let session = |id: &str, start: &str| {
            let text = format!(
                r#"{{"pid":7,"sessionId":"{id}","procStart":"{start}","status":"waiting","peerFeatures":[]}}"#
            );
            home.write(".claude/sessions/7.json", &text);
            claude(&process)
        };
        assert_eq!(session(A, "42").certainty, Certainty::Empty);
        let file = home.write(&format!(".claude/projects/-work/{A}.jsonl"), "12345");
        home.write(&format!(".claude/projects/-work/{B}.jsonl"), "other");
        let log = session(A, "42");
        assert_eq!((log.certainty, log.size), (Certainty::Sure, 5));
        assert_eq!((log.path, log.status.as_str()), (file, "waiting"));
        assert_eq!(session(A, "41").certainty, Certainty::Unknown, "old number");
        assert_eq!(session("../../secret", "42").certainty, Certainty::Unknown);
        assert_eq!(session(B, "42").conversation, B, "after /clear");
    }

    #[test]
    fn codex_is_known_by_its_screen_or_when_only_one_fits() {
        let home = Home::new("codex");
        let mut process = home.process("codex");
        let add = |id: &str, origin: &str, cwd: &str| {
            let text = format!(
                r#"{{"type":"session_meta","payload":{{"originator":"{origin}","cwd":"{cwd}"}}}}"#
            );
            let path = format!(".codex/sessions/2026/12/24/rollout-2026-12-24T21-13-39-{id}.jsonl");
            home.write(&path, &(text + "\n"))
        };
        let find = |process: &Process, hint: &str| Finder::default().codex(process, hint);
        assert_eq!(find(&process, "").certainty, Certainty::Unknown);
        let first = add(A, "codex-tui", "/work");
        add(
            "01a2a978-53b0-7083-9806-d0a2f0d4e835",
            "codex_exec",
            "/work",
        );
        add("01a2a978-53b0-7083-9806-d0a2f0d4e836", "codex-tui", "/else");
        let log = find(&process, "");
        assert_eq!(
            (log.certainty, &log.path),
            (Certainty::Likely, &first),
            "one"
        );
        assert_eq!(find(&process, A).certainty, Certainty::Sure);
        add(B, "codex-tui", "/work");
        assert_eq!(find(&process, "").certainty, Certainty::Unknown, "two");
        assert_eq!(find(&process, B).conversation, B);

        // An old conversation that nobody goes on with.
        process.started = Some(SystemTime::now() + Duration::from_secs(60));
        assert_eq!(find(&process, "").certainty, Certainty::Unknown);
        process.args = ["codex", "resume", A].map(str::to_owned).to_vec();
        assert_eq!(find(&process, "").conversation, A);
    }

    #[test]
    fn a_log_that_was_replaced_is_not_read() {
        let home = Home::new("replaced");
        let path = home.write("log.jsonl", "one");
        let mut log = AgentLog::at("agy", Certainty::Sure, A, path.clone());
        assert!(log.open().is_ok() && log.refresh());
        fs::rename(home.write("next", "two"), &path).unwrap();
        assert!(log.open().is_err() && !log.refresh());
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
        assert!(log.open().is_err());
    }

    #[test]
    fn the_agent_is_the_one_nearest_to_the_leader() {
        let args = |line: &str| line.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(
            agent_of("MainThread", &args("node /usr/bin/codex resume")),
            Some("codex")
        );
        assert_eq!(agent_of("vim", &args("vim claude")), None);
        assert_eq!(agent_of("2.1.358", &args("claude")), Some("claude"));
        let parents = HashMap::from([(1, 0), (2, 1), (3, 2), (4, 3)]);
        let agent = |pid| match pid {
            3 => Some("agy"),
            4 => Some("claude"),
            _ => None,
        };
        assert_eq!(nearest(1, &parents, agent), Some((3, "agy")));
        let parents = HashMap::from([(3, 1), (4, 1)]);
        assert_eq!(nearest(1, &parents, agent), None);
    }
}
