//! Budget stops (`SliceExceeded`, `TimeoutExceeded`, `MemoryLimitExceeded`) carry the stop line in
//! `Diagnostic::location` and the active call stack (including `at async` frames) in `Diagnostic::message`.

use psychoscript::{Clock, DiagnosticKind, Limits, ProgramOptions, Runtime};

#[test]
fn budget_stops_carry_the_stop_line_and_callers() {
    let cases = [
        (
            Limits {
                slice_ms: Some(30),
                clock: Clock::ThreadCpu,
                ..Limits::default()
            },
            DiagnosticKind::SliceExceeded,
            "let n = 0\n  while (true) {\n    n++\n  }",
        ),
        (
            Limits {
                max_heap_bytes: Some(256_000),
                ..Limits::default()
            },
            DiagnosticKind::MemoryLimitExceeded,
            "const a = []\n  while (true) {\n    a.push({ n: a.length })\n  }",
        ),
    ];
    for (limits, kind, body) in cases {
        let code = format!(
            "function spin() {{\n  {body}\n}}\nasync function work() {{\n  await null\n  spin()\n}}\nawait work()"
        );
        let err = Runtime::make()
            .limits(limits)
            .execute(code.as_str())
            .result
            .unwrap_err();
        assert_eq!(err.kind, kind);
        let (line, _) = err.location.expect("budget stop carries a location");
        assert!((3..=5).contains(&line), "{kind:?}: got line {line}");
        let msg = err.message_lossy();
        assert!(msg.contains("\n    at spin (<program>:"), "{kind:?}: {msg}");
        assert!(
            msg.contains("\n    at work (<program>:9:3)"),
            "{kind:?}: {msg}"
        );
        assert!(
            msg.contains("\n    at async <program>:11:1"),
            "{kind:?}: {msg}"
        );
    }
}

#[test]
fn budget_stop_in_prelude_points_to_program_lines() {
    let code = r#"const preSpin = () => { while (true) {} }
function runSpin() {
  preSpin()
}
return runSpin()"#;
    let rt = Runtime::make()
        .limits(Limits {
            slice_ms: Some(30),
            clock: Clock::ThreadCpu,
            ..Limits::default()
        })
        .program_lines(2, 4);
    let err = rt.execute(code).result.unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::SliceExceeded);
    assert_eq!(err.location, Some((3, 3)));
    let msg = err.message_lossy();
    assert!(msg.contains("\n    at runSpin (<program>:3:3)"), "{msg}");
    assert!(!msg.contains("preSpin"), "{msg}");
    assert!(!msg.contains("<program>:5:"), "{msg}");
}

#[test]
fn budget_stop_in_a_named_module_is_located_in_the_module() {
    let rt = Runtime::make().limits(Limits {
        max_heap_bytes: Some(256_000),
        ..Limits::default()
    });
    let (mut sess, init) = rt.session("\n\n\nreturn {};", &ProgramOptions::new());
    init.json().expect("session init");
    let err = sess
        .eval_module(
            "const a = [];\nwhile (true) a.push({ n: a.length });",
            "grow.js",
        )
        .result
        .unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::MemoryLimitExceeded);
    assert_eq!(err.location.map(|(line, _)| line), Some(2));
    let msg = err.message_lossy();
    assert!(msg.contains("\n    at grow.js:2:"), "{msg}");
}
