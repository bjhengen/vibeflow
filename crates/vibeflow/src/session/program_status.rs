//! OSC 7501 program status reports: a program in a tab says what it is doing.
//!
//! The parameters are whatever a program printed, so they are hostile input.
//! A malformed pair is skipped, except that a malformed `id` voids the report;
//! a report over any limit is discarded whole.

use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;

use crate::session::tracker::TabState;

/// The answer to `OSC 7501 ; ?`. Nothing in it comes from a report.
pub const QUERY_REPLY: &[u8] =
    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\";

const MAX_SEQUENCE_LEN: usize = 4096;
/// `ESC ] 7501 ;` and a two-byte terminator.
const FRAMING_LEN: usize = 9;
const MAX_KEY_LEN: usize = 16;
const MAX_APP_LEN: usize = 32;
const MAX_ID_LEN: usize = 128;
const MAX_ID_SEGMENT_LEN: usize = 32;
const MAX_ID_LEVELS: usize = 8;
const MAX_MSG_ENCODED: usize = 2732;
const MAX_MSG_DECODED: usize = 2048;
const MAX_TITLE_ENCODED: usize = 256;
const MAX_TITLE_DECODED: usize = 192;

/// Standard base64, with or without padding.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramState {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

/// `id` is `None` for the root record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Report {
    Set {
        id: Option<String>,
        state: ProgramState,
    },
    Clear {
        id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Query,
    Report(Report),
}

/// `params` is the OSC body after `7501;`.
///
/// `kind`, `progress`, `app`, `msg` and `title` are not kept. The limits on
/// `app`, `msg` and `title`, and the encoding of the last two, are still
/// checked, because the protocol discards the whole report on a bad one.
pub fn parse(params: &str) -> Option<Message> {
    if params == "?" {
        return Some(Message::Query);
    }
    if params.len() + FRAMING_LEN > MAX_SEQUENCE_LEN {
        return None;
    }

    let mut state = None;
    let mut id = None;
    for pair in params.split(':') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        // `id` is never skipped for its bytes: the report would then address
        // the root record. The grammar check below rejects it instead.
        if key.is_empty() || (key != "id" && !value.bytes().all(is_value_byte)) {
            continue;
        }
        if key.len() > MAX_KEY_LEN {
            return None;
        }
        match key {
            "state" => state = Some(value),
            "id" if id_over_limit(value) => return None,
            "id" => id = Some(value),
            "app" if value.len() > MAX_APP_LEN => return None,
            "msg" => check_text(value, MAX_MSG_ENCODED, MAX_MSG_DECODED)?,
            "title" => check_text(value, MAX_TITLE_ENCODED, MAX_TITLE_DECODED)?,
            _ => {}
        }
    }

    // A bad id must not fall back to the root record and overwrite it.
    if id.is_some_and(|id| !id.split('/').all(is_segment)) {
        return None;
    }
    let id = id.map(str::to_owned);
    let state = match state? {
        "idle" => ProgramState::Idle,
        "working" => ProgramState::Working,
        "blocked" => ProgramState::Blocked,
        "done" => ProgramState::Done,
        "error" => ProgramState::Error,
        "clear" => return Some(Message::Report(Report::Clear { id })),
        _ => return None,
    };
    Some(Message::Report(Report::Set { id, state }))
}

fn is_value_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b)
}

fn id_over_limit(id: &str) -> bool {
    id.len() > MAX_ID_LEN
        || id.split('/').count() > MAX_ID_LEVELS
        || id.split('/').any(|s| s.len() > MAX_ID_SEGMENT_LEN)
}

fn is_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
}

/// `Some` if `value` is base64 of one line of UTF-8 within both limits.
fn check_text(value: &str, max_encoded: usize, max_decoded: usize) -> Option<()> {
    if value.len() > max_encoded {
        return None;
    }
    let bytes = BASE64.decode(value).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    (bytes.len() <= max_decoded && !text.chars().any(char::is_control)).then_some(())
}

pub const MAX_RECORDS: usize = 256;

#[derive(Debug)]
struct Record {
    id: Option<String>,
    state: ProgramState,
    /// When the record was last updated; the lowest is evicted first.
    seq: u64,
}

/// Who the records belong to, since a program can die without saying so.
///
/// It is set by each `Set` from the foreground process group it was read with:
///
/// - `Program`: a program's own group. Once another group is in the foreground
///   the program has ended: only done and error are kept.
/// - `Shell`: the shell's group, so the command was not in the foreground yet
///   or has already left. The records pass to the next group seen.
/// - `Unknown`: the group could not be read and no earlier one is held, so
///   nothing is seen to leave.
/// - `Gone`: the program ended. What is left is replaced by the next `Set`.
///
/// Typing turns done and error into idle for `Program` and `Unknown`, and
/// removes every record for `Shell` and `Gone`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Holder {
    Program(i32),
    Shell(i32),
    #[default]
    Unknown,
    Gone,
}

/// The records of one tab, and what they make the tab show.
#[derive(Debug, Default)]
pub struct StatusStore {
    records: Vec<Record>,
    holder: Holder,
    /// The group that last reported, unless it was the shell. Kept apart from
    /// the holder: a program that cleared its records is still running.
    muted_group: Option<i32>,
    next_seq: u64,
}

/// A process group that is not positive could not be read.
fn readable(group: Option<i32>) -> Option<i32> {
    group.filter(|&g| g > 0)
}

impl StatusStore {
    /// `foreground`: the tab's foreground process group now, if readable.
    /// `shell`: the process group of the tab's own shell (its child pid).
    pub fn apply(&mut self, report: Report, foreground: Option<i32>, shell: Option<i32>) {
        // The previous program may have left since the last periodic check,
        // and what it was doing must not pass to this one.
        self.foreground_is(foreground);
        let foreground = readable(foreground);
        if let Some(group) = foreground.filter(|&g| Some(g) != shell) {
            self.muted_group = Some(group);
        }
        match report {
            Report::Set { id, state } => {
                if self.holder == Holder::Gone {
                    self.records.clear();
                }
                self.holder = match foreground {
                    // Forgetting a known holder would leave its records for ever.
                    None => match self.holder {
                        known @ (Holder::Program(_) | Holder::Shell(_)) => known,
                        Holder::Unknown | Holder::Gone => Holder::Unknown,
                    },
                    Some(g) if Some(g) == shell => Holder::Shell(g),
                    Some(g) => Holder::Program(g),
                };
                self.set(id, state);
            }
            Report::Clear { id: None } => self.records.clear(),
            Report::Clear { id: Some(id) } => self.records.retain(|r| {
                let cleared =
                    r.id.as_deref()
                        .and_then(|other| other.strip_prefix(id.as_str()))
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
                !cleared
            }),
        }
    }

    fn set(&mut self, id: Option<String>, state: ProgramState) {
        self.next_seq += 1;
        let seq = self.next_seq;
        if let Some(record) = self.records.iter_mut().find(|r| r.id == id) {
            record.state = state;
            record.seq = seq;
            return;
        }
        if self.records.len() >= MAX_RECORDS {
            let oldest = self.records.iter().enumerate().min_by_key(|(_, r)| r.seq);
            if let Some((index, _)) = oldest {
                self.records.swap_remove(index);
            }
        }
        self.records.push(Record { id, state, seq });
    }

    /// The foreground group seen by the periodic check.
    pub fn foreground_is(&mut self, foreground: Option<i32>) {
        let Some(group) = readable(foreground) else {
            return;
        };
        if self.muted_group != Some(group) {
            self.muted_group = None;
        }
        match self.holder {
            Holder::Program(held) if held != group => self.program_ended(),
            Holder::Shell(held) if held != group => self.holder = Holder::Program(group),
            _ => {}
        }
    }

    /// OSC 133 `A`, or the shell died: the program is no longer running.
    pub fn program_ended(&mut self) {
        self.records
            .retain(|r| matches!(r.state, ProgramState::Done | ProgramState::Error));
        self.holder = Holder::Gone;
    }

    /// RIS: remove every record.
    pub fn reset(&mut self) {
        self.records.clear();
    }

    /// The user typed or pasted into the tab.
    pub fn user_input(&mut self) {
        match self.holder {
            Holder::Program(_) | Holder::Unknown => {
                for record in &mut self.records {
                    if matches!(record.state, ProgramState::Done | ProgramState::Error) {
                        record.state = ProgramState::Idle;
                    }
                }
            }
            Holder::Shell(_) | Holder::Gone => self.records.clear(),
        }
    }

    /// Another signal has something newer to show: drop what a gone program left.
    pub fn yield_leftovers(&mut self) {
        if self.holder == Holder::Gone {
            self.records.clear();
        }
    }

    /// A program that may still be running has a record, so OSC 1338 is ignored.
    #[must_use]
    pub fn is_live(&self) -> bool {
        !self.records.is_empty() && self.holder != Holder::Gone
    }

    /// The heuristic must not guess about the group now in the foreground.
    #[must_use]
    pub fn heuristic_muted(&self) -> bool {
        self.muted_group.is_some()
    }

    /// Whether `foreground_is` has anything to decide.
    #[must_use]
    pub fn watches_foreground(&self) -> bool {
        let held = matches!(self.holder, Holder::Program(_) | Holder::Shell(_));
        self.muted_group.is_some() || (held && !self.records.is_empty())
    }

    /// What the tab shows, or `None` to defer to the tracker.
    #[must_use]
    pub fn tab_state(&self) -> Option<TabState> {
        // Blocked anywhere, else the root record, else the most active one.
        let rank = |r: &&Record| match (r.state, &r.id) {
            (ProgramState::Blocked, _) => 5,
            (_, None) => 4,
            (ProgramState::Working, _) => 3,
            (ProgramState::Error, _) => 2,
            (ProgramState::Done, _) => 1,
            (ProgramState::Idle, _) => 0,
        };
        let shown = self.records.iter().max_by_key(rank)?;
        Some(match shown.state {
            ProgramState::Idle => TabState::Idle,
            ProgramState::Working => TabState::Working,
            ProgramState::Blocked => TabState::Waiting,
            ProgramState::Done => TabState::Done,
            ProgramState::Error => TabState::Error,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(params: &str) -> Report {
        match parse(params) {
            Some(Message::Report(report)) => report,
            other => panic!("{params:?} gave {other:?}"),
        }
    }

    fn no(params: &str) {
        assert_eq!(parse(params), None, "{params:?}");
    }

    fn set(state: ProgramState) -> Report {
        Report::Set { id: None, state }
    }

    fn set_id(id: &str) -> Report {
        Report::Set {
            id: Some(id.to_owned()),
            state: ProgramState::Working,
        }
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn parses_each_state() {
        assert_eq!(ok("state=idle"), set(ProgramState::Idle));
        assert_eq!(ok("state=working"), set(ProgramState::Working));
        assert_eq!(ok("state=blocked"), set(ProgramState::Blocked));
        assert_eq!(ok("state=done"), set(ProgramState::Done));
        assert_eq!(ok("state=error"), set(ProgramState::Error));
        assert_eq!(ok("state=clear"), Report::Clear { id: None });
        assert_eq!(
            ok("state=clear:id=a/b"),
            Report::Clear {
                id: Some("a/b".to_owned())
            }
        );
    }

    #[test]
    fn parses_the_protocols_own_example() {
        assert_eq!(
            ok("state=blocked:kind=permission:app=terraform:msg=QXBwbHkgMyB0byBhZGQsIDEgdG8gY2hhbmdlLCAwIHRvIGRlc3Ryb3k/"),
            set(ProgramState::Blocked)
        );
    }

    #[test]
    fn only_a_bare_question_mark_is_a_query() {
        assert_eq!(parse("?"), Some(Message::Query));
        no("?:states=idle");
        let reply = std::str::from_utf8(QUERY_REPLY).unwrap();
        let params = reply
            .strip_prefix("\x1b]7501;")
            .and_then(|r| r.strip_suffix("\x1b\\"))
            .unwrap();
        no(params);
    }

    #[test]
    fn skips_what_it_does_not_know() {
        for params in [
            " state = working ",
            "state=working:nonsense:=x:future=1",
            "state=working:kind=zzz:progress=abc",
            "state=working:app=a=b",
            "state=working:msg=SGk*",
        ] {
            assert_eq!(ok(params), set(ProgramState::Working), "{params:?}");
        }
    }

    #[test]
    fn the_last_value_of_a_repeated_key_wins() {
        assert_eq!(ok("state=idle:state=working"), set(ProgramState::Working));
        assert_eq!(ok("state=working:state=do!ne"), set(ProgramState::Working));
        no("state=working:state=paused");
        assert_eq!(ok("state=working:id=a//b:id=c"), set_id("c"));
        assert_eq!(ok("state=working:id=a*:id=c"), set_id("c"));
        no("state=working:id=c:id=a*");
    }

    #[test]
    fn a_report_needs_a_known_state() {
        no("");
        no("id=a");
        no("state=");
        no("state=paused");
    }

    #[test]
    fn ids_follow_the_grammar() {
        let segment = "s".repeat(32);
        let eight = "a/b/c/d/e/f/g/h";
        // Eight levels, 128 bytes: the longest id there is.
        let longest = [&segment, &segment, &segment, &segment[..21]].join("/") + "/a/b/c/d";
        assert_eq!(longest.len(), 128);
        for id in ["a", "A.b_c+d-1/x", &segment, eight, &longest] {
            assert_eq!(ok(&format!("state=working:id={id}")), set_id(id));
        }

        let long_segment = "s".repeat(33);
        let nine = "a/b/c/d/e/f/g/h/i";
        let too_long = format!("{longest}d");
        for id in [
            "",
            "/a",
            "a/",
            "a//b",
            "a=b",
            "a!b",
            "my worker",
            "a*",
            "é",
            "a;b",
            &long_segment,
            nine,
            &too_long,
        ] {
            no(&format!("state=working:id={id}"));
        }
        // Falling back to the root record here would clear everything.
        no("state=clear:id=my worker");
    }

    #[test]
    fn free_text_is_validated() {
        for msg in ["SGk=", "SGk", ""] {
            let params = format!("state=working:msg={msg}");
            assert_eq!(ok(&params), set(ProgramState::Working), "{params:?}");
        }
        // Not base64, the URL-safe alphabet, a newline, U+0085, not UTF-8.
        for msg in ["A", "SG_k", "YQpi", "woU=", "/w=="] {
            no(&format!("state=working:msg={msg}"));
        }
        no("state=working:title=YQpi");
    }

    #[test]
    fn a_discarded_report_yields_nothing() {
        let report = |part: String| format!("state=working:{part}");
        let key = |len: usize| report(format!("{}=1", "k".repeat(len)));
        let msg = |len: usize| report(format!("msg={}", b64(&vec![b'a'; len])));
        let title = |len: usize| report(format!("title={}", b64(&vec![b'a'; len])));
        let app = |len: usize| report(format!("app={}", "a".repeat(len)));
        // A sequence of exactly `len` bytes: 9 of them frame the parameters.
        let sequence = |len: usize| {
            let mut params = report("x=".to_owned());
            while params.len() + 9 + 103 < len {
                params += &format!(":x={}", "a".repeat(100));
            }
            params += ":x=";
            let rest = len - 9 - params.len();
            params + &"a".repeat(rest)
        };

        for params in [key(16), msg(2048), title(192), app(32), sequence(4096)] {
            assert_eq!(ok(&params), set(ProgramState::Working), "{params:?}");
        }
        for params in [key(17), msg(2049), title(193), app(33), sequence(4097)] {
            no(&params);
        }
        // A later value does not excuse an earlier one over its limit.
        no(&report(format!("app={}:app=a", "a".repeat(33))));
        no(&report(format!("id={}:id=a", "a".repeat(33))));
        no(&report("msg=YQpi:msg=SGk=".to_owned()));
    }

    const SHELL: i32 = 10;
    const PI: i32 = 20;
    const OTHER: i32 = 30;

    use ProgramState::{Blocked, Done, Error, Idle, Working};

    /// A `Set` for `id` (`None` is the root), read while `foreground` runs.
    fn send(store: &mut StatusStore, id: Option<&str>, state: ProgramState, foreground: i32) {
        let id = id.map(str::to_owned);
        store.apply(Report::Set { id, state }, Some(foreground), Some(SHELL));
    }

    fn send_clear(store: &mut StatusStore, id: Option<&str>, foreground: i32) {
        let id = id.map(str::to_owned);
        store.apply(Report::Clear { id }, Some(foreground), Some(SHELL));
    }

    /// A store holding one root record.
    fn with_root(state: ProgramState, foreground: i32) -> StatusStore {
        let mut store = StatusStore::default();
        send(&mut store, None, state, foreground);
        store
    }

    #[test]
    fn an_empty_store_defers() {
        let store = StatusStore::default();
        assert_eq!(store.tab_state(), None);
        assert!(!store.is_live());
        assert!(!store.heuristic_muted());
        assert!(!store.watches_foreground());
    }

    #[test]
    fn maps_states_to_tab_states() {
        for (state, shown) in [
            (Working, TabState::Working),
            (Blocked, TabState::Waiting),
            (Done, TabState::Done),
            (Error, TabState::Error),
            (Idle, TabState::Idle),
        ] {
            let store = with_root(state, PI);
            assert_eq!(store.tab_state(), Some(shown), "{state:?}");
            assert!(store.is_live(), "{state:?}");
        }
    }

    #[test]
    fn anything_blocked_wins() {
        let mut store = with_root(Working, PI);
        send(&mut store, Some("a"), Blocked, PI);
        assert_eq!(store.tab_state(), Some(TabState::Waiting));
        send_clear(&mut store, Some("a"), PI);
        assert_eq!(store.tab_state(), Some(TabState::Working));
    }

    #[test]
    fn the_root_record_decides_otherwise() {
        let mut store = with_root(Done, PI);
        send(&mut store, Some("bg/1"), Working, PI);
        assert_eq!(store.tab_state(), Some(TabState::Done));

        let mut store = with_root(Working, PI);
        send(&mut store, Some("a"), Done, PI);
        send(&mut store, Some("b"), Error, PI);
        assert_eq!(store.tab_state(), Some(TabState::Working));
    }

    #[test]
    fn without_a_root_the_most_active_record_shows() {
        let mut store = StatusStore::default();
        for (id, state) in [("w", Working), ("e", Error), ("d", Done), ("i", Idle)] {
            send(&mut store, Some(id), state, PI);
        }
        for (id, shown) in [
            ("w", TabState::Working),
            ("e", TabState::Error),
            ("d", TabState::Done),
            ("i", TabState::Idle),
        ] {
            assert_eq!(store.tab_state(), Some(shown));
            send_clear(&mut store, Some(id), PI);
        }
        assert_eq!(store.tab_state(), None);
    }

    #[test]
    fn a_report_replaces_only_its_own_record() {
        let mut store = StatusStore::default();
        send(&mut store, Some("a"), Working, PI);
        send(&mut store, Some("b"), Done, PI);
        send(&mut store, Some("a"), Idle, PI);
        // `a` is no longer working, and `b` is still there.
        assert_eq!(store.tab_state(), Some(TabState::Done));
    }

    #[test]
    fn clear_removes_a_record_and_everything_beneath_it() {
        let mut store = StatusStore::default();
        send(&mut store, Some("a"), Blocked, PI);
        send(&mut store, Some("a/b"), Blocked, PI);
        send(&mut store, Some("ab"), Done, PI);
        send_clear(&mut store, Some("a"), PI);
        assert_eq!(store.tab_state(), Some(TabState::Done));
        send_clear(&mut store, Some("ab"), PI);
        assert_eq!(store.tab_state(), None);

        send(&mut store, None, Working, PI);
        send(&mut store, Some("a"), Working, PI);
        send_clear(&mut store, None, PI);
        assert_eq!(store.tab_state(), None);
    }

    #[test]
    fn the_least_recently_updated_record_makes_room() {
        let mut store = StatusStore::default();
        for n in 0..MAX_RECORDS {
            let state = if n == 0 { Blocked } else { Idle };
            send(&mut store, Some(&format!("r{n}")), state, PI);
        }
        send(&mut store, Some("r0"), Blocked, PI);
        send(&mut store, Some("new"), Idle, PI);
        assert_eq!(store.records.len(), MAX_RECORDS);
        assert_eq!(store.tab_state(), Some(TabState::Waiting));
        // Updating a record that is already there evicts nothing.
        send(&mut store, Some("new"), Working, PI);
        assert!(store.records.iter().any(|r| r.id.as_deref() == Some("r2")));
    }

    #[test]
    fn acknowledging_a_result_is_not_an_update() {
        let mut store = StatusStore::default();
        for n in 0..MAX_RECORDS {
            let state = if n == 0 { Done } else { Idle };
            send(&mut store, Some(&format!("r{n}")), state, PI);
        }
        store.user_input();
        send(&mut store, Some("new"), Idle, PI);
        assert!(!store.records.iter().any(|r| r.id.as_deref() == Some("r0")));
    }

    #[test]
    fn a_program_that_leaves_drops_live_states_and_keeps_results() {
        let leave: [fn(&mut StatusStore); 2] = [
            |store| store.foreground_is(Some(SHELL)),
            StatusStore::program_ended,
        ];
        for leave in leave {
            for state in [Working, Blocked, Idle] {
                let mut store = with_root(state, PI);
                leave(&mut store);
                assert_eq!(store.tab_state(), None, "{state:?}");
                assert!(!store.is_live(), "{state:?}");
            }
            for (state, shown) in [(Done, TabState::Done), (Error, TabState::Error)] {
                let mut store = with_root(state, PI);
                leave(&mut store);
                assert_eq!(store.tab_state(), Some(shown));
                assert!(!store.is_live(), "{state:?}");
                assert!(!store.records.is_empty(), "{state:?}");
            }
        }
    }

    #[test]
    fn a_report_from_another_program_ends_the_previous_one() {
        let mut store = with_root(Working, PI);
        send(&mut store, Some("b"), Idle, OTHER);
        assert_eq!(store.tab_state(), Some(TabState::Idle));

        let mut store = with_root(Working, PI);
        send_clear(&mut store, Some("b"), OTHER);
        assert_eq!(store.tab_state(), None);
    }

    #[test]
    fn typing_acknowledges_a_result() {
        for state in [Done, Error] {
            let mut store = with_root(state, PI);
            store.user_input();
            assert_eq!(store.tab_state(), Some(TabState::Idle), "{state:?}");
            assert!(store.is_live(), "{state:?}");
        }

        for (state, shown) in [(Working, TabState::Working), (Blocked, TabState::Waiting)] {
            let mut store = with_root(state, PI);
            store.user_input();
            assert_eq!(store.tab_state(), Some(shown), "{state:?}");
        }

        let mut store = with_root(Done, PI);
        store.foreground_is(Some(SHELL));
        store.user_input();
        assert_eq!(store.tab_state(), None);
    }

    #[test]
    fn a_report_from_the_shell_follows_the_next_command() {
        let mut store = with_root(Working, SHELL);
        assert!(store.is_live());
        assert!(store.watches_foreground());
        store.foreground_is(Some(SHELL));
        store.foreground_is(Some(OTHER));
        assert_eq!(store.tab_state(), Some(TabState::Working));
        assert!(store.watches_foreground());
        store.foreground_is(Some(SHELL));
        assert_eq!(store.tab_state(), None);

        // With the records gone there is nothing left to decide.
        let mut store = with_root(Working, SHELL);
        send_clear(&mut store, None, SHELL);
        assert!(!store.watches_foreground());
    }

    #[test]
    fn typing_removes_a_report_nobody_owns() {
        let mut store = with_root(Working, SHELL);
        store.user_input();
        assert_eq!(store.tab_state(), None);
    }

    #[test]
    fn the_heuristic_stays_muted_after_clear_until_the_program_leaves() {
        let mut store = with_root(Working, PI);
        send_clear(&mut store, None, PI);
        assert!(!store.is_live());
        assert!(store.heuristic_muted());
        assert!(store.watches_foreground());
        store.foreground_is(Some(PI));
        store.program_ended();
        assert!(store.heuristic_muted());
        assert!(store.watches_foreground());
        store.foreground_is(Some(SHELL));
        assert!(!store.heuristic_muted());
        assert!(!store.watches_foreground());
    }

    #[test]
    fn a_report_from_the_shell_does_not_mute_the_heuristic() {
        let mut store = StatusStore::default();
        send_clear(&mut store, None, SHELL);
        assert!(!store.heuristic_muted());
        store.foreground_is(Some(OTHER));
        assert!(!store.heuristic_muted());

        let mut store = with_root(Working, SHELL);
        assert!(!store.heuristic_muted());
        store.foreground_is(Some(OTHER));
        assert!(!store.heuristic_muted());
    }

    #[test]
    fn clearing_a_leftover_does_not_revive_it() {
        let mut store = StatusStore::default();
        send(&mut store, Some("a"), Done, PI);
        send(&mut store, Some("b"), Done, PI);
        store.foreground_is(Some(SHELL));
        assert!(!store.watches_foreground());
        send_clear(&mut store, Some("a"), OTHER);
        assert_eq!(store.tab_state(), Some(TabState::Done));
        assert!(!store.is_live());
    }

    #[test]
    fn a_new_program_replaces_leftovers() {
        let mut store = StatusStore::default();
        send(&mut store, Some("a"), Error, PI);
        store.foreground_is(Some(SHELL));
        send(&mut store, Some("b"), Idle, OTHER);
        assert_eq!(store.tab_state(), Some(TabState::Idle));
        assert!(store.is_live());
        send_clear(&mut store, Some("b"), OTHER);
        assert_eq!(store.tab_state(), None);
    }

    #[test]
    fn yielding_touches_only_leftovers() {
        let mut store = with_root(Done, PI);
        store.yield_leftovers();
        assert_eq!(store.tab_state(), Some(TabState::Done));
        store.program_ended();
        store.yield_leftovers();
        assert_eq!(store.tab_state(), None);
    }

    #[test]
    fn reset_removes_everything() {
        let mut store = with_root(Working, PI);
        send(&mut store, Some("a"), Done, PI);
        store.reset();
        assert_eq!(store.tab_state(), None);
        assert!(!store.is_live());
        // The program is still running, and it reports for itself.
        assert!(store.heuristic_muted());
    }

    #[test]
    fn an_unreadable_foreground_does_not_forget_the_program() {
        let working = Report::Set {
            id: None,
            state: Working,
        };
        for unreadable in [None, Some(0)] {
            let mut store = with_root(Working, PI);
            store.apply(working.clone(), unreadable, Some(SHELL));
            store.foreground_is(Some(SHELL));
            assert_eq!(store.tab_state(), None, "{unreadable:?}");
        }

        // A program that has left is not remembered.
        let mut store = with_root(Done, PI);
        store.foreground_is(Some(SHELL));
        store.apply(working, None, Some(SHELL));
        assert_eq!(store.tab_state(), Some(TabState::Working));
        assert!(store.is_live());
    }

    #[test]
    fn an_unreadable_foreground_changes_nothing() {
        for unreadable in [None, Some(0), Some(-1)] {
            let mut store = with_root(Working, PI);
            store.foreground_is(unreadable);
            assert_eq!(store.tab_state(), Some(TabState::Working));
            assert!(store.is_live(), "{unreadable:?}");
            assert!(store.heuristic_muted(), "{unreadable:?}");

            // A report read then belongs to nobody who could be seen to leave.
            let mut store = StatusStore::default();
            let report = Report::Set {
                id: None,
                state: Done,
            };
            store.apply(report, unreadable, Some(SHELL));
            assert!(!store.heuristic_muted(), "{unreadable:?}");
            assert!(!store.watches_foreground(), "{unreadable:?}");
            store.foreground_is(Some(OTHER));
            assert!(store.is_live(), "{unreadable:?}");
            store.user_input();
            assert_eq!(store.tab_state(), Some(TabState::Idle), "{unreadable:?}");
        }
    }
}
