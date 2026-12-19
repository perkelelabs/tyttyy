//! Streaming OSC 7501 (Program Status Protocol) parser and encoder.
//!
//! Validation rules match `pytty-vt`'s status parser:
//! - states: `idle`, `working`, `done`, `blocked`, `error`, `clear`
//! - kinds (only with `blocked`): `permission`, `question`, `auth`
//! - progress (only with `working` or `blocked`): `0..=100`
//! - `id`: up to 8 slash-separated segments of 1..=32 ASCII `[A-Za-z0-9_.+-]` bytes (max 128)
//! - `app`: 1..=32 ASCII `[A-Za-z0-9_.+-]` bytes
//! - `title` (max 192 bytes decoded) and `msg` (max 2048 bytes decoded): base64 UTF-8 without control chars

use base64::Engine;
use base64::engine::general_purpose::STANDARD_PAD_INDIFFERENT;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;

/// Feature-detection reply to `OSC 7501 ; ? ST`.
pub const PROGRAM_STATUS_REPLY: &[u8] = b"\x1b]7501;?\x1b\\";

const MAX_SEQUENCE: usize = 4096;
const MAX_TITLE: usize = 192;
const MAX_MSG: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProgramState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
    Clear,
}

impl ProgramState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Error => "error",
            Self::Clear => "clear",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "idle" => Some(Self::Idle),
            "working" => Some(Self::Working),
            "done" => Some(Self::Done),
            "blocked" => Some(Self::Blocked),
            "error" => Some(Self::Error),
            "clear" => Some(Self::Clear),
            _ => None,
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Working => 1,
            Self::Done => 2,
            Self::Blocked => 3,
            Self::Error => 4,
            Self::Clear => 5,
        }
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Idle),
            1 => Some(Self::Working),
            2 => Some(Self::Done),
            3 => Some(Self::Blocked),
            4 => Some(Self::Error),
            5 => Some(Self::Clear),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
}

impl BlockedKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Auth => "auth",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "permission" => Some(Self::Permission),
            "question" => Some(Self::Question),
            "auth" => Some(Self::Auth),
            _ => None,
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Permission => 0,
            Self::Question => 1,
            Self::Auth => 2,
        }
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Permission),
            1 => Some(Self::Question),
            2 => Some(Self::Auth),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramStatusReport {
    pub id: Option<String>,
    pub state: ProgramState,
    pub kind: Option<BlockedKind>,
    pub progress: Option<u8>,
    pub app: Option<String>,
    pub title: Option<String>,
    pub msg: Option<String>,
}

impl ProgramStatusReport {
    /// Construct a validated report from plain fields.
    pub fn new(
        id: Option<&str>,
        state: ProgramState,
        kind: Option<BlockedKind>,
        progress: Option<u8>,
        app: Option<&str>,
        title: Option<&str>,
        msg: Option<&str>,
    ) -> Result<Self, &'static str> {
        if let Some(id) = id
            && valid_id(id).is_none()
        {
            return Err("invalid status id");
        }
        if let Some(app) = app
            && !valid_app(app)
        {
            return Err("app must have 1 to 32 ASCII bytes in [A-Za-z0-9_.+-]");
        }
        let progress = match progress {
            Some(p) if p > 100 => return Err("progress must be 0..=100"),
            Some(p) if matches!(state, ProgramState::Working | ProgramState::Blocked) => Some(p),
            _ => None,
        };
        let title = match title {
            Some(t) if t.len() > MAX_TITLE => return Err("title is longer than 192 bytes"),
            Some(t) => Some(clean_text(t).ok_or("title has a control character")?),
            None => None,
        };
        let msg = match msg {
            Some(m) if m.len() > MAX_MSG => return Err("msg is longer than 2048 bytes"),
            Some(m) => Some(clean_text(m).ok_or("msg has a control character")?),
            None => None,
        };
        Ok(Self {
            id: id.map(str::to_owned),
            state,
            kind: kind.filter(|_| state == ProgramState::Blocked),
            progress,
            app: app.map(str::to_owned),
            title,
            msg,
        })
    }

    /// Encode this report back into an OSC 7501 escape sequence (`ESC ] 7501 ; ... ESC \`).
    pub fn to_osc_sequence(&self) -> Vec<u8> {
        let mut parts = Vec::with_capacity(7);
        parts.push(format!("state={}", self.state.as_str()));
        if let Some(id) = &self.id {
            parts.push(format!("id={id}"));
        }
        if self.state == ProgramState::Blocked
            && let Some(kind) = self.kind
        {
            parts.push(format!("kind={}", kind.as_str()));
        }
        if matches!(self.state, ProgramState::Working | ProgramState::Blocked)
            && let Some(progress) = self.progress
        {
            parts.push(format!("progress={progress}"));
        }
        if let Some(app) = &self.app {
            parts.push(format!("app={app}"));
        }
        if let Some(title) = &self.title {
            parts.push(format!("title={}", STANDARD_PAD_INDIFFERENT.encode(title)));
        }
        if let Some(msg) = &self.msg {
            parts.push(format!("msg={}", STANDARD_PAD_INDIFFERENT.encode(msg)));
        }
        format!("\x1b]7501;{}\x1b\\", parts.join(":")).into_bytes()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgramStatusSequence {
    Query,
    Report(ProgramStatusReport),
}

pub fn parse_program_status(body: &str) -> Option<ProgramStatusSequence> {
    if body.trim() == "?" {
        return Some(ProgramStatusSequence::Query);
    }
    if body.len() + "\x1b]7501;\x1b\\".len() > MAX_SEQUENCE {
        return None;
    }
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for pair in body.split(':') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        let valid_key =
            !key.is_empty() && key.len() <= 16 && key.bytes().all(|b| b.is_ascii_lowercase());
        let valid_value = value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b));
        if valid_key && valid_value {
            pairs.retain(|&(k, _)| k != key);
            pairs.push((key, value));
        }
    }
    let get = |key: &str| pairs.iter().find(|&&(k, _)| k == key).map(|&(_, v)| v);
    let state = ProgramState::parse(get("state")?)?;
    let id = match get("id") {
        Some(id) => Some(valid_id(id)?.to_owned()),
        None => None,
    };
    let kind = match state {
        ProgramState::Blocked => get("kind").and_then(BlockedKind::parse),
        _ => None,
    };
    let progress = matches!(state, ProgramState::Working | ProgramState::Blocked)
        .then(|| get("progress")?.parse::<u8>().ok().filter(|&p| p <= 100))
        .flatten();
    let app = get("app").filter(|a| valid_app(a)).map(str::to_owned);
    Some(ProgramStatusSequence::Report(ProgramStatusReport {
        id,
        state,
        kind,
        progress,
        app,
        title: decode_text(get("title"), 256, MAX_TITLE)?,
        msg: decode_text(get("msg"), 2732, MAX_MSG)?,
    }))
}

fn valid_app(app: &str) -> bool {
    (1..=32).contains(&app.len()) && app.bytes().all(id_byte)
}

fn valid_id(id: &str) -> Option<&str> {
    let valid = id.len() <= 128
        && id.split('/').count() <= 8
        && id
            .split('/')
            .all(|seg| (1..=32).contains(&seg.len()) && seg.bytes().all(id_byte));
    valid.then_some(id)
}

fn id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"_.+-".contains(&b)
}

#[expect(
    clippy::option_option,
    reason = "outer None discards report; inner None means field absent"
)]
fn decode_text(raw: Option<&str>, max_b64: usize, max_decoded: usize) -> Option<Option<String>> {
    let Some(raw) = raw else {
        return Some(None);
    };
    if raw.len() > max_b64 {
        return None;
    }
    let bytes = STANDARD_PAD_INDIFFERENT.decode(raw).ok()?;
    if bytes.len() > max_decoded {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    clean_text(&text).map(Some)
}

fn clean_text(text: &str) -> Option<String> {
    if text.chars().any(char::is_control) {
        return None;
    }
    Some(text.to_owned())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SniffState {
    #[default]
    Ground,
    Escape,
    Osc,
    SkipString,
}

/// Incremental scanner that extracts OSC 7501 sequences from raw PTY output chunks.
#[derive(Debug, Default)]
pub struct Osc7501Sniffer {
    state: SniffState,
    payload: Vec<u8>,
    capturing: bool,
}

impl Osc7501Sniffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed raw PTY bytes and return all valid OSC 7501 sequences found in order.
    pub fn scan(&mut self, bytes: &[u8]) -> Vec<ProgramStatusSequence> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            match self.state {
                SniffState::Ground => {
                    let Some(offset) = memchr::memchr(ESC, &bytes[i..]) else {
                        break;
                    };
                    i += offset + 1;
                    self.state = SniffState::Escape;
                }
                SniffState::Escape => {
                    let b = bytes[i];
                    i += 1;
                    match b {
                        b']' => {
                            self.state = SniffState::Osc;
                            self.payload.clear();
                            self.capturing = true;
                        }
                        b'P' | b'X' | b'^' | b'_' => {
                            self.state = SniffState::SkipString;
                        }
                        ESC => {
                            self.state = SniffState::Escape;
                        }
                        _ => {
                            self.state = SniffState::Ground;
                        }
                    }
                }
                SniffState::SkipString => {
                    let Some(offset) = memchr::memchr3(ESC, CAN, SUB, &bytes[i..]) else {
                        break;
                    };
                    let b = bytes[i + offset];
                    i += offset + 1;
                    self.state = if b == ESC {
                        SniffState::Escape
                    } else {
                        SniffState::Ground
                    };
                }
                SniffState::Osc => {
                    let run = bytes[i..]
                        .iter()
                        .position(|&b| b == BEL || b == ESC || b == CAN || b == SUB)
                        .unwrap_or(bytes.len() - i);
                    if self.capturing && run > 0 {
                        if self.payload.len() + run <= MAX_SEQUENCE {
                            self.payload.extend_from_slice(&bytes[i..i + run]);
                            // Early reject once we have a prefix that cannot be `7501;`.
                            if self.payload.len() >= 5 && !self.payload.starts_with(b"7501;") {
                                self.capturing = false;
                                self.payload.clear();
                            }
                        } else {
                            self.capturing = false;
                            self.payload.clear();
                        }
                    }
                    i += run;
                    let Some(&term) = bytes.get(i) else {
                        break;
                    };
                    i += 1;
                    match term {
                        CAN | SUB => {
                            self.capturing = false;
                            self.payload.clear();
                            self.state = SniffState::Ground;
                        }
                        BEL | ESC => {
                            if self.capturing
                                && let Some(body) = self.payload.strip_prefix(b"7501;")
                                && let Ok(text) = std::str::from_utf8(body)
                                && let Some(seq) = parse_program_status(text)
                            {
                                out.push(seq);
                            }
                            self.capturing = false;
                            self.payload.clear();
                            self.state = if term == ESC {
                                SniffState::Escape
                            } else {
                                SniffState::Ground
                            };
                        }
                        _ => unreachable!(),
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_encode_and_parse() {
        let report = ProgramStatusReport::new(
            Some("build/linux"),
            ProgramState::Blocked,
            Some(BlockedKind::Permission),
            Some(42),
            Some("claude-code"),
            Some("Build"),
            Some("Approve tool call?"),
        )
        .unwrap();
        let seq = report.to_osc_sequence();
        let mut sniffer = Osc7501Sniffer::new();
        let found = sniffer.scan(&seq);
        assert_eq!(found, vec![ProgramStatusSequence::Report(report)]);
    }

    #[test]
    fn split_chunks_and_bel_terminator() {
        let mut sniffer = Osc7501Sniffer::new();
        let full = b"hello \x1b]7501;state=working:progress=55:app=cargo\x07world";
        let mut found = Vec::new();
        for chunk in full.chunks(3) {
            found.extend(sniffer.scan(chunk));
        }
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0],
            ProgramStatusSequence::Report(ProgramStatusReport {
                id: None,
                state: ProgramState::Working,
                kind: None,
                progress: Some(55),
                app: Some("cargo".into()),
                title: None,
                msg: None,
            })
        );
    }

    #[test]
    fn query_and_clear_and_abort() {
        let mut sniffer = Osc7501Sniffer::new();
        assert_eq!(
            sniffer.scan(b"\x1b]7501;?\x1b\\"),
            vec![ProgramStatusSequence::Query]
        );
        assert_eq!(
            sniffer.scan(b"\x1b]7501;state=done\x18\x1b]7501;state=clear\x07"),
            vec![ProgramStatusSequence::Report(ProgramStatusReport {
                id: None,
                state: ProgramState::Clear,
                kind: None,
                progress: None,
                app: None,
                title: None,
                msg: None,
            })]
        );
    }

    #[test]
    fn ignores_osc_inside_dcs_and_invalid_reports() {
        let mut sniffer = Osc7501Sniffer::new();
        // BEL does not end a DCS string, so text inside DCS up to ST is ignored.
        // `msg=a` passes value char rules and fails base64 decoding, discarding the report.
        let data = b"\x1bPignored]7501;state=done\x07\x1b\\\x1b]7501;state=bogus\x07\x1b]7501;state=done:msg=a\x07";
        assert!(sniffer.scan(data).is_empty());
    }

    #[test]
    fn strips_kind_outside_blocked_and_progress_outside_active() {
        let seq = parse_program_status("state=done:kind=auth:progress=10").unwrap();
        assert_eq!(
            seq,
            ProgramStatusSequence::Report(ProgramStatusReport {
                id: None,
                state: ProgramState::Done,
                kind: None,
                progress: None,
                app: None,
                title: None,
                msg: None,
            })
        );
    }

    #[test]
    fn rejects_control_chars_in_decoded_msg() {
        let bad = STANDARD_PAD_INDIFFERENT.encode("hi\nthere");
        assert!(parse_program_status(&format!("state=done:msg={bad}")).is_none());
    }
}
