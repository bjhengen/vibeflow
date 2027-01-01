#![no_main]

use libfuzzer_sys::fuzz_target;
use vibeflow::session::program_status::{parse, Message, Report};

fuzz_target!(|params: &str| {
    let Some(Message::Report(report)) = parse(params) else {
        return;
    };
    let (Report::Set { id, .. } | Report::Clear { id }) = report;
    if let Some(id) = id {
        assert!(!id.is_empty());
        assert!(id.len() <= 128);
        assert!(id.split('/').count() <= 8);
    }
});
