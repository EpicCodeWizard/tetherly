//! Profile scenarios replayed from the recorded iOS AT transcripts in `data/phone/at_vectors/`.

use phone_windows::profile::at::{AtLine, AtParser};
use phone_windows::profile::call::{Call, CallList};
use phone_windows::profile::chld::{self, Action, ChldSupport};
use phone_windows::profile::cind::{self, Indicators};
use phone_windows::profile::CallerId;

/// AG to HF (`<<`) lines only.
fn ag_lines(transcript: &str) -> Vec<String> {
    transcript
        .lines()
        .filter_map(|l| l.trim().strip_prefix("<<"))
        .map(|l| l.trim().to_string())
        .collect()
}

#[test]
fn incoming_call_answer_end() {
    let vector = include_str!("../data/phone/at_vectors/incoming_answer_end.txt");
    let mut parser = AtParser::new();
    let mut ind = Indicators::default();
    let mut incoming_from: Option<CallerId> = None;
    let mut ring_count = 0;
    let mut cind_test_seen = false;

    let call_val = |ind: &Indicators| ind.value(cind::IND_CALL).unwrap_or(0);
    let mut history = Vec::new();

    for raw in ag_lines(vector) {
        // CRLF as on the wire
        let bytes = format!("{raw}\r\n");
        for line in parser.push(bytes.as_bytes()) {
            match line {
                AtLine::Response { name, args } if name == "CIND" && !cind_test_seen => {
                    // the first +CIND is the =? test response
                    ind = Indicators::parse_test(&args);
                    cind_test_seen = true;
                }
                AtLine::Response { name, args } if name == "CIND" => {
                    ind.set_values(&args);
                }
                AtLine::Response { name, args } if name == "CIEV" => {
                    let (idx, val) = cind::parse_ciev(&args).expect("ciev");
                    ind.apply_ciev(idx, val);
                    history.push(("call", call_val(&ind)));
                }
                AtLine::Response { name, args } if name == "CLIP" => {
                    incoming_from = CallerId::parse(&args);
                }
                AtLine::Ring => ring_count += 1,
                _ => {}
            }
        }
    }

    // The indicator map was learned, not hardcoded.
    assert_eq!(ind.index_of(cind::IND_CALL), Some(1));
    assert_eq!(ind.index_of(cind::IND_CALLSETUP), Some(2));
    assert_eq!(incoming_from.unwrap().number, "+15551234567");
    assert_eq!(ring_count, 2);
    assert!(history.contains(&("call", 1)));
    assert_eq!(history.last(), Some(&("call", 0)));
}

#[test]
fn call_waiting_then_merge() {
    let vector = include_str!("../data/phone/at_vectors/waiting_swap_merge.txt");
    let mut parser = AtParser::new();
    let mut support = ChldSupport::default();
    let mut waiting: Option<CallerId> = None;
    let mut calls = CallList::default();
    let mut clcc: Vec<Call> = Vec::new();

    for raw in ag_lines(vector) {
        let bytes = format!("{raw}\r\n");
        for line in parser.push(bytes.as_bytes()) {
            match line {
                AtLine::Response { name, args } if name == "CHLD" => {
                    support = ChldSupport::parse(&args);
                }
                AtLine::Response { name, args } if name == "CCWA" => {
                    waiting = CallerId::parse(&args);
                }
                AtLine::Response { name, args } if name == "CLCC" => {
                    if let Some(c) = Call::parse_clcc(&args) {
                        clcc.push(c);
                    }
                }
                _ => {}
            }
        }
    }
    calls.replace_from_clcc(&clcc);

    assert!(support.release_specific);
    assert_eq!(waiting.unwrap().number, "+15559876543");

    let summary = calls.summary();
    assert_eq!(summary.active, 1);
    assert_eq!(summary.held, 1);
    assert_eq!(chld::resolve(Action::Swap, summary, &support).unwrap(), "2");
    assert_eq!(
        chld::resolve(Action::Merge, summary, &support).unwrap(),
        "3"
    );
    let waiting_summary = phone_windows::profile::Summary {
        active: 1,
        waiting: 1,
        ..Default::default()
    };
    assert_eq!(
        chld::resolve(Action::AcceptWaiting, waiting_summary, &support).unwrap(),
        "2"
    );
}
