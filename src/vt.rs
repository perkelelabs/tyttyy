//! Headless terminal emulation wrapper over `libghostty-vt`.
//!
//! Keeps screen state, modes, title, pwd, and the last OSC 7501 status report inside
//! each holder process, and serializes snapshots as portable VT escape sequences.

use std::cell::RefCell;
use std::rc::Rc;

use libghostty_vt::Terminal;
use libghostty_vt::alloc::Allocator;
use libghostty_vt::fmt::{Format, Formatter, FormatterOptions};
use libghostty_vt::screen::Screen;

use crate::osc::{
    BlockedKind, Osc7501Sniffer, PROGRAM_STATUS_REPLY, ProgramState, ProgramStatusReport,
    ProgramStatusSequence,
};
use crate::proto::PtySize;

#[derive(Default)]
struct Effects {
    replies: Vec<u8>,
    title: String,
    pwd: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeedOutcome {
    pub replies: Vec<u8>,
    pub status_changed: bool,
    pub status: Option<ProgramStatusReport>,
}

/// A state and what it needs from the user.
type Work = (ProgramState, Option<BlockedKind>);

fn work(report: &ProgramStatusReport) -> Work {
    match report.state {
        ProgramState::Clear => (ProgramState::Idle, None),
        state => (state, report.kind),
    }
}

/// Headless VT state owned by one holder session.
///
/// `Send` is safe because all `Rc` callback handles stay strictly inside this struct,
/// matching `pytty-vt`'s invariant. `HolderVt` is not `Sync`.
pub struct HolderVt {
    effects: Rc<RefCell<Effects>>,
    sniffer: Osc7501Sniffer,
    last_status: Option<ProgramStatusReport>,
    /// See [`crate::proto::SessionSummary::status_unix_ms`].
    status_unix_ms: u64,
    /// The last report without an `id`: what the program itself does.
    main_work: Work,
    term: Terminal<'static, 'static>,
}

// SAFETY: libghostty-vt keeps no thread-local state, and every handle including the `Rc`
// clones captured by callbacks is owned solely by this `HolderVt`.
unsafe impl Send for HolderVt {}

impl HolderVt {
    pub fn new(size: PtySize) -> Result<Self, String> {
        let cols = size.cols.max(1);
        let rows = size.rows.max(1);
        // Not `malloc` of libc, the default of the engine: see the allocator in `lib.rs`.
        let mut term = Terminal::new_with_alloc(&Allocator::GLOBAL, cols, rows)
            .map_err(|e| format!("vt init: {e}"))?;
        let effects = Rc::new(RefCell::new(Effects::default()));

        {
            let effects = effects.clone();
            term.on_pty_write(move |_, data| effects.borrow_mut().replies.extend_from_slice(data))
                .map_err(|e| format!("vt on_pty_write: {e}"))?;
        }
        {
            let effects = effects.clone();
            term.on_title_changed(move |term| {
                if let Ok(title) = term.title() {
                    effects.borrow_mut().title = title.to_owned();
                }
            })
            .map_err(|e| format!("vt on_title_changed: {e}"))?;
        }
        {
            let effects = effects.clone();
            term.on_pwd_changed(move |term| {
                if let Ok(pwd) = term.pwd() {
                    effects.borrow_mut().pwd = pwd.to_owned();
                }
            })
            .map_err(|e| format!("vt on_pwd_changed: {e}"))?;
        }

        term.set_terminfo_name("xterm-256color")
            .map_err(|e| format!("vt terminfo: {e}"))?;

        Ok(Self {
            effects,
            sniffer: Osc7501Sniffer::new(),
            last_status: None,
            status_unix_ms: 0,
            main_work: (ProgramState::Idle, None),
            term,
        })
    }

    /// Feed raw PTY output bytes into the sniffer and VT engine.
    pub fn feed(&mut self, bytes: &[u8]) -> FeedOutcome {
        let mut replies = Vec::new();
        let mut status_changed = false;

        for seq in self.sniffer.scan(bytes) {
            match seq {
                ProgramStatusSequence::Query => {
                    replies.extend_from_slice(PROGRAM_STATUS_REPLY);
                }
                ProgramStatusSequence::Report(report) => {
                    if self.apply_status(report) {
                        status_changed = true;
                    }
                }
            }
        }

        self.term.vt_write(bytes);
        {
            let mut fx = self.effects.borrow_mut();
            if !fx.replies.is_empty() {
                replies.append(&mut fx.replies);
            }
        }

        FeedOutcome {
            replies,
            status_changed,
            status: self.last_status.clone(),
        }
    }

    /// Apply a status report directly (for example from `tyttyy report`).
    /// Returns `true` if the stored status changed.
    pub fn apply_status(&mut self, report: ProgramStatusReport) -> bool {
        let (id, work) = (report.id.clone(), work(&report));
        let next = if matches!(report.state, ProgramState::Clear) {
            None
        } else {
            Some(report)
        };
        if self.last_status == next {
            return false;
        }
        if self.begins_or_ends_work(id, work) {
            self.status_unix_ms = crate::paths::now_unix_ms();
        }
        self.last_status = next;
        true
    }

    /// Whether `next` begins or ends work, or begins to need the user. When the user sees a
    /// result, a client reports `idle` or `clear` in its place: that is no work, so the
    /// result keeps the time of its end. Work in the background, which has an `id`, counts
    /// only when it needs the user.
    fn begins_or_ends_work(&mut self, id: Option<String>, next: Work) -> bool {
        if id.is_some() {
            let last = self.last_status.as_ref().filter(|last| last.id == id);
            return next.0 == ProgramState::Blocked && last.map(work) != Some(next);
        }
        let last = std::mem::replace(&mut self.main_work, next);
        last != next && (next.0 != ProgramState::Idle || last.0 == ProgramState::Working)
    }

    pub fn status_unix_ms(&self) -> u64 {
        self.status_unix_ms
    }

    /// The status came with a session that this holder took over, which does not say when
    /// its work began or ended.
    pub fn forget_status_time(&mut self) {
        self.status_unix_ms = 0;
    }

    pub fn resize(&mut self, size: PtySize) {
        let cols = size.cols.max(1);
        let rows = size.rows.max(1);
        let cell_w = if cols > 0 {
            u32::from(size.pixel_width) / u32::from(cols)
        } else {
            0
        };
        let cell_h = if rows > 0 {
            u32::from(size.pixel_height) / u32::from(rows)
        } else {
            0
        };
        let _ = self.term.resize(cols, rows, cell_w, cell_h);
    }

    pub fn alt_screen(&self) -> bool {
        matches!(self.term.active_screen(), Ok(Screen::Alternate))
    }

    pub fn title(&self) -> String {
        self.term
            .title()
            .ok()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.effects.borrow().title.clone())
    }

    pub fn pwd(&self) -> String {
        self.term
            .pwd()
            .ok()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.effects.borrow().pwd.clone())
    }

    pub fn status(&self) -> Option<&ProgramStatusReport> {
        self.last_status.as_ref()
    }

    pub fn cursor_pos(&self) -> (u16, u16) {
        (
            self.term.cursor_x().unwrap_or(0),
            self.term.cursor_y().unwrap_or(0),
        )
    }

    /// Serialize the current screen and non-screen state as portable VT escape sequences.
    pub fn snapshot_vt(&self) -> Vec<u8> {
        let mut out = Vec::new();
        // Reset attributes/scroll region and select the right screen cleanly before replay.
        if self.alt_screen() {
            out.extend_from_slice(b"\x1b[?1049h\x1b[0m\x1b[r\x1b[2J\x1b[H");
        } else {
            out.extend_from_slice(b"\x1b[?1049l\x1b[0m\x1b[r\x1b[2J\x1b[H");
        }

        let opts = FormatterOptions::new()
            .with_format(Format::Vt)
            .with_palette(true)
            .with_modes(true)
            .with_scrolling_region(true)
            .with_tabstops(true)
            .with_pwd(true)
            .with_keyboard(true)
            .with_cursor(true)
            .with_style(true)
            .with_hyperlink(true)
            .with_protection(true)
            .with_kitty_keyboard(true)
            .with_charsets(true);

        if let Ok(mut fmt) = Formatter::new(&self.term, opts)
            && let Ok(bytes) = fmt.format_alloc(Some(&Allocator::GLOBAL))
        {
            out.extend_from_slice(&bytes);
        }

        let title = self.title();
        if !title.is_empty() {
            out.extend_from_slice(format!("\x1b]2;{title}\x1b\\").as_bytes());
        }

        // Only emit PWD explicitly if non-empty and not already carried.
        let pwd = self.pwd();
        if !pwd.is_empty() && !memchr::memmem::find(&out, b"\x1b]7;").is_some() {
            out.extend_from_slice(format!("\x1b]7;{pwd}\x1b\\").as_bytes());
        }

        if let Some(status) = &self.last_status {
            out.extend_from_slice(&status.to_osc_sequence());
        }

        out
    }

    /// Plain-text dump of the active screen and scrollback.
    pub fn history_plain(&self) -> Vec<u8> {
        let opts = FormatterOptions::new()
            .with_format(Format::Plain)
            .with_unwrap(true)
            .with_trim(true);
        Formatter::new(&self.term, opts)
            .and_then(|mut fmt| fmt.format_alloc(Some(&Allocator::GLOBAL)))
            .map(|b| b.to_vec())
            .unwrap_or_default()
    }

    /// VT-formatted dump of the active screen and scrollback.
    pub fn history_vt(&self) -> Vec<u8> {
        let opts = FormatterOptions::new()
            .with_format(Format::Vt)
            .with_unwrap(false)
            .with_trim(false);
        Formatter::new(&self.term, opts)
            .and_then(|mut fmt| fmt.format_alloc(Some(&Allocator::GLOBAL)))
            .map(|b| b.to_vec())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_roundtrips_primary_state_and_metadata() {
        let size = PtySize {
            rows: 10,
            cols: 40,
            pixel_width: 0,
            pixel_height: 0,
        };
        let mut src = HolderVt::new(size).unwrap();
        let outcome = src.feed(
            b"\x1b]2;My Title\x1b\\\x1b]7;file://host/tmp/work\x1b\\\
              \x1b]7501;state=working:progress=60:app=cargo\x1b\\\
              \x1b[32mhello\x1b[0m world\r\nsecond line",
        );
        assert!(outcome.status_changed);
        assert_eq!(src.title(), "My Title");
        assert_eq!(src.pwd(), "file://host/tmp/work");
        assert_eq!(src.status().unwrap().state, ProgramState::Working);
        let src_plain = String::from_utf8_lossy(&src.history_plain()).into_owned();
        assert!(src_plain.contains("hello world"));
        assert!(src_plain.contains("second line"));

        let snap = src.snapshot_vt();
        let mut dst = HolderVt::new(size).unwrap();
        let _ = dst.feed(&snap);
        let dst_plain = String::from_utf8_lossy(&dst.history_plain()).into_owned();
        assert!(dst_plain.contains("hello world"), "dst_plain={dst_plain:?}");
        assert!(dst_plain.contains("second line"), "dst_plain={dst_plain:?}");
        assert_eq!(dst.title(), "My Title");
        assert_eq!(dst.pwd(), "file://host/tmp/work");
        assert_eq!(dst.status().unwrap().state, ProgramState::Working);
        assert_eq!(dst.status().unwrap().progress, Some(60));
        assert!(!dst.alt_screen());
        assert_eq!(dst.cursor_pos(), src.cursor_pos());
    }

    #[test]
    fn snapshot_roundtrips_alt_screen() {
        let size = PtySize {
            rows: 10,
            cols: 40,
            pixel_width: 0,
            pixel_height: 0,
        };
        let mut src = HolderVt::new(size).unwrap();
        let _ = src.feed(b"primary text\x1b[?1049h\x1b[2J\x1b[3;5HALT VIEW");
        assert!(src.alt_screen());

        let snap = src.snapshot_vt();
        let mut dst = HolderVt::new(size).unwrap();
        let _ = dst.feed(&snap);
        assert!(dst.alt_screen());
        let dst_plain = String::from_utf8_lossy(&dst.history_plain()).into_owned();
        assert!(dst_plain.contains("ALT VIEW"), "dst_plain={dst_plain:?}");
        assert!(
            !dst_plain.contains("primary text"),
            "dst_plain={dst_plain:?}"
        );
    }

    #[test]
    fn the_status_time_follows_the_work_and_not_the_looks_of_the_user() {
        let mut vt = HolderVt::new(PtySize::default()).unwrap();
        // Whether `report` sets a new time.
        let mut sets = |report: &str| {
            vt.status_unix_ms = 1;
            assert!(
                vt.feed(format!("\x1b]7501;{report}\x1b\\").as_bytes())
                    .status_changed,
                "{report}"
            );
            vt.status_unix_ms() != 1
        };
        assert!(!sets("state=idle"), "nothing worked yet");
        assert!(sets("state=working:progress=1"));
        assert!(!sets("state=working:progress=2"));
        assert!(sets("state=blocked:kind=permission"));
        assert!(sets("state=blocked:kind=question"));
        assert!(sets("state=working"));
        assert!(sets("state=done"));
        assert!(!sets("state=idle"), "the user saw the result");
        assert!(sets("state=working"));
        assert!(sets("state=idle"), "stopped");
        assert!(sets("state=error"));
        assert!(!sets("state=clear"));
        assert!(sets("state=working"));
        assert!(sets("state=clear"));

        assert!(sets("state=working"));
        assert!(!sets("state=working:id=task"));
        assert!(sets("state=blocked:id=task:kind=question"));
        assert!(!sets("state=done:id=task"));
        assert!(!sets("state=working"), "the program worked all the time");
        assert!(sets("state=done"));
    }

    #[test]
    fn osc_7501_query_generates_reply() {
        let mut vt = HolderVt::new(PtySize::default()).unwrap();
        let outcome = vt.feed(b"\x1b]7501;?\x1b\\");
        assert_eq!(outcome.replies, PROGRAM_STATUS_REPLY);
    }
}
