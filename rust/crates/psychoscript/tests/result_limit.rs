//! `Limits::max_result_bytes`: the run's result held to a limit of its own, whole or not at all, apart from the logs'
//! `max_output_bytes`. Unset, the result shares `max_output_bytes` with the logs and is cut into a string, as the
//! reference does.

#![cfg(feature = "compiler")]

use psychoscript::{
    Diagnostic, DiagnosticKind, Limits, Outcome, ProgramOptions, Runtime, from_bytes, to_bytes,
};
use serde_json::json;

fn failed(o: &Outcome) -> &Diagnostic {
    match &o.result {
        Ok(v) => panic!("expected a failure, got {v:?}"),
        Err(e) => e,
    }
}

/// A result of 2000 numbers (well over 100 bytes of JSON) after two log lines.
const BIG: &str = "console.log('one'); console.log('two'); return { values: Array.from({ length: 2000 }, (_, i) => i) };";

#[test]
fn unset_the_result_shares_the_output_limit_and_is_cut_as_before() {
    let out = Runtime::make()
        .limits(Limits {
            max_output_bytes: Some(100),
            ..Limits::default()
        })
        .execute(BIG);
    assert!(out.truncated);
    let text = out.json().unwrap();
    assert!(
        text.as_str()
            .is_some_and(|s| s.contains("[result truncated:")),
        "{text}"
    );
}

#[test]
fn a_result_within_its_own_limit_comes_back_whole() {
    let out = Runtime::make()
        .limits(Limits {
            max_output_bytes: Some(100),
            max_result_bytes: Some(1 << 20),
            ..Limits::default()
        })
        .execute(BIG);
    let value = out.json().unwrap();
    assert_eq!(
        value["values"].as_array().map(Vec::len),
        Some(2000),
        "{value}"
    );
    assert_eq!(value["values"][1999], json!(1999));
    // The logs have all of max_output_bytes to themselves: the result no longer takes its share.
    assert_eq!(
        out.logs
            .iter()
            .map(|l| l.to_string_lossy())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
    assert!(!out.truncated);
}

#[test]
fn a_result_over_its_own_limit_fails_the_run_and_is_never_a_string() {
    let out = Runtime::make()
        .limits(Limits {
            max_result_bytes: Some(1000),
            ..Limits::default()
        })
        .execute(BIG);
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::ResultLimitExceeded);
    let message = e.message_lossy();
    assert!(
        message.starts_with("The result is ")
            && message.ends_with(
                " bytes of JSON, over its limit of 1000 bytes; raise Limits::max_result_bytes."
            ),
        "{message}"
    );
    // At the limit exactly, it passes.
    let exact = Runtime::make()
        .limits(Limits {
            max_result_bytes: Some(7),
            ..Limits::default()
        })
        .execute("return 'abcde'");
    assert_eq!(exact.json().unwrap(), json!("abcde"));
}

#[test]
fn a_zero_result_limit_is_refused() {
    let refused = std::panic::catch_unwind(|| {
        drop(Runtime::make().limits(Limits {
            max_result_bytes: Some(0),
            ..Limits::default()
        }))
    });
    let message = refused.expect_err("max_result_bytes 0 is refused");
    let text = message
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| message.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default();
    assert!(
        text.contains("max_result_bytes must be at least 1"),
        "{text}"
    );
}

#[test]
fn the_result_limit_is_saved_with_a_session_and_only_when_set() {
    let rt = Runtime::make().limits(Limits {
        max_result_bytes: Some(1000),
        ..Limits::default()
    });
    let (session, start) = rt.session(
        "return { big() { return Array.from({ length: 2000 }, (_, i) => i); } };",
        &ProgramOptions::default(),
    );
    start.result.expect("session start");
    let bytes = to_bytes(&session.save().expect("save"));
    let mut restored = Runtime::make()
        .restore_session(&from_bytes(&bytes).expect("decodes"))
        .expect("restores");
    assert_eq!(
        failed(&restored.call("big", &[])).kind,
        DiagnosticKind::ResultLimitExceeded
    );

    let (plain, start) = Runtime::make().session("return {};", &ProgramOptions::default());
    start.result.expect("session start");
    let plain = to_bytes(&plain.save().expect("save"));
    assert!(!String::from_utf8_lossy(&plain).contains("maxResultBytes"));

    let mut forged: serde_json::Value = serde_json::from_slice(&bytes).expect("snapshot json");
    forged["header"]["limits"]["maxResultBytes"] = json!(0);
    let snap = from_bytes(&serde_json::to_vec(&forged).unwrap()).expect("decodes");
    let err = Runtime::make()
        .restore_session(&snap)
        .err()
        .expect("refused");
    assert!(err.message.contains("Invalid snapshot:"), "{}", err.message);
}
