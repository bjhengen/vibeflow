//! OSC 7501 program status reports: a program in a tab says what it is doing.
//!
//! The parameters are whatever a program printed, so they are hostile input.
//! A malformed pair is skipped, except that a malformed `id` voids the report;
//! a report over any limit is discarded whole.

use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;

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
}
