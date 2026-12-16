//! Integration test: a live tab moved between two `App`s keeps its id and its
//! PTY keeps feeding it, through the real reader thread.

use std::time::{Duration, Instant};

use vibeflow::app::{App, PasteOutcome};
use vibeflow::session::tracker::TabState;
use vibeflow::session::SessionEvent;
use vibeflow_protocol::{Frame, State};

/// Spawn a python3 child that sleeps `delay`, then writes an OSC 1338
/// `Working` frame, then stays alive. Bytes are passed as a decimal list
/// because `/bin/sh` on Ubuntu is `dash`, whose `printf` has no `\xNN`.
fn app_with_delayed_working_frame(delay: Duration) -> App {
    let bytes = Frame::new(State::Working).with_tool("claude").to_bytes();
    let bytes_repr = bytes
        .iter()
        .map(|b| b.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let secs = delay.as_secs_f64();
    let mut app = App::new();
    app.new_tab(&[
        "python3",
        "-c",
        &format!(
            "import sys, time; time.sleep({secs}); sys.stdout.buffer.write(bytes([{bytes_repr}])); sys.stdout.flush(); time.sleep(5)"
        ),
    ])
    .unwrap();
    app
}

/// Poll the app for up to `max` looking for a state change on tab 0 to
/// `target`. Returns `true` if observed, `false` on timeout.
fn wait_for_state(app: &mut App, target: TabState, max: Duration) -> bool {
    let deadline = Instant::now() + max;
    while Instant::now() < deadline {
        for (idx, ev) in app.poll_all(Instant::now()) {
            if idx == 0 {
                if let SessionEvent::StateChanged(state) = ev {
                    if state == target {
                        return true;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn a_moved_session_keeps_its_id_and_keeps_producing_output() {
    let mut source = app_with_delayed_working_frame(Duration::from_secs(1));
    let id = source.tabs()[0].id();
    let mut target = App::new();
    let session = source.take_tab(0).expect("tab 0");
    let idx = target.insert_tab(0, session);
    assert_eq!(target.tabs()[idx].id(), id);
    assert!(source.tabs().is_empty());
    assert!(
        wait_for_state(&mut target, TabState::Working, Duration::from_secs(5)),
        "output produced after the move must arrive in the new App"
    );
}

#[test]
fn a_paste_addressed_to_a_moved_tab_lands_in_its_new_app() {
    let mut source = app_with_delayed_working_frame(Duration::from_secs(1));
    let id = source.tabs()[0].id();
    let mut target = App::new();
    let session = source.take_tab(0).expect("tab 0");
    target.insert_tab(0, session);
    assert_eq!(source.paste_into(id, "x"), PasteOutcome::TabGone);
    assert_eq!(target.paste_into(id, "x"), PasteOutcome::Delivered);
}
