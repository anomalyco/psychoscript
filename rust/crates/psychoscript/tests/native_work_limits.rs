//! Regression tests for #462: loops over O(n) native built-ins and large BigInt ops
//! must pace `slice_ms` and `timeout_ms` clock checks proportionally to work done.

#![cfg(feature = "compiler")]

use std::time::Instant;

use psychoscript::{Clock, DiagnosticKind, Limits, Runtime};

fn run_loop(code: &str, limits: Limits) -> (DiagnosticKind, u128) {
    let start = Instant::now();
    let outcome = Runtime::make().limits(limits).execute(code);
    let elapsed_ms = start.elapsed().as_millis();
    let kind = match outcome.result {
        Err(diag) => diag.kind,
        Ok(v) => panic!("expected limit error, program returned {v:?} in {elapsed_ms}ms"),
    };
    (kind, elapsed_ms)
}

#[test]
fn slice_ms_stops_loops_over_long_native_calls() {
    let cases: &[(&str, &str)] = &[
        (
            "array_fill",
            "const a = new Array(1e6).fill(1); for (;;) a.fill(2);",
        ),
        (
            "array_index_of",
            "const a = new Array(1e6).fill(1); for (;;) a.indexOf(2);",
        ),
        (
            "array_includes",
            "const a = new Array(1e6).fill(1); for (;;) a.includes(2);",
        ),
        (
            "string_includes",
            r#"const s = "a".repeat(1 << 22); for (;;) s.includes("ab");"#,
        ),
        ("bigint_pow", "for (;;) 7n ** 370000n;"),
        ("bigint_mul", "const b = 3n ** 60000n; for (;;) b * b;"),
        (
            "string_normalize",
            r#"const s = "\u00e9".repeat(2e5); for (;;) s.normalize("NFD");"#,
        ),
        (
            "json_stringify",
            "const a = Array.from({ length: 5e4 }, (_, i) => i); for (;;) JSON.stringify(a);",
        ),
        (
            "console_table",
            "const a = Array.from({ length: 1e4 }, (_, i) => [i]); for (;;) console.table(a);",
        ),
        (
            "array_to_sorted",
            "const a = Array.from({ length: 2e5 }, (_, i) => (i * 7919) % 1000003); for (;;) a.toSorted();",
        ),
    ];

    for &(name, code) in cases {
        let limits = Limits {
            slice_ms: Some(150),
            clock: Clock::ThreadCpu,
            ..Limits::default()
        };
        let (kind, elapsed_ms) = run_loop(code, limits);
        assert_eq!(
            kind,
            DiagnosticKind::SliceExceeded,
            "{name}: expected SliceExceeded, got {kind:?} after {elapsed_ms}ms"
        );
        assert!(
            elapsed_ms < 2_000,
            "{name}: ran far past slice_ms=150 ({elapsed_ms}ms)"
        );
    }
}

#[test]
fn timeout_ms_stops_loops_over_long_native_calls() {
    let cases: &[(&str, &str)] = &[
        (
            "array_fill",
            "const a = new Array(1e6).fill(1); for (;;) a.fill(2);",
        ),
        (
            "string_normalize",
            r#"const s = "\u00e9".repeat(2e5); for (;;) s.normalize("NFD");"#,
        ),
        (
            "json_stringify",
            "const a = Array.from({ length: 5e4 }, (_, i) => i); for (;;) JSON.stringify(a);",
        ),
        (
            "console_table",
            "const a = Array.from({ length: 1e4 }, (_, i) => [i]); for (;;) console.table(a);",
        ),
        ("bigint_mul", "const b = 3n ** 60000n; for (;;) b * b;"),
        (
            "array_to_sorted",
            "const a = Array.from({ length: 2e5 }, (_, i) => (i * 7919) % 1000003); for (;;) a.toSorted();",
        ),
    ];

    for &(name, code) in cases {
        let limits = Limits {
            timeout_ms: Some(150),
            clock: Clock::Wall,
            ..Limits::default()
        };
        let (kind, elapsed_ms) = run_loop(code, limits);
        assert_eq!(
            kind,
            DiagnosticKind::TimeoutExceeded,
            "{name}: expected TimeoutExceeded, got {kind:?} after {elapsed_ms}ms"
        );
        assert!(
            elapsed_ms < 2_000,
            "{name}: ran far past timeout_ms=150 ({elapsed_ms}ms)"
        );
    }
}

#[test]
fn native_work_pacing_does_not_change_max_steps_accounting() {
    let code = r#"const a = new Array(1000).fill(1); a.fill(2); a.indexOf(3); a.includes(3); "abc".repeat(200).includes("z"); JSON.stringify(a); a.length"#;
    // Exact step budget invariance: tight step cap must behave identically whether
    // time limits are active or not.
    let base_ok = Runtime::make()
        .limits(Limits {
            max_steps: Some(500),
            ..Limits::default()
        })
        .execute(code);
    let timed_ok = Runtime::make()
        .limits(Limits {
            max_steps: Some(500),
            timeout_ms: Some(5_000),
            slice_ms: Some(5_000),
            ..Limits::default()
        })
        .execute(code);
    assert!(
        base_ok.result.is_ok(),
        "base_ok failed: {:?}",
        base_ok.result
    );
    assert!(
        timed_ok.result.is_ok(),
        "timed_ok failed: {:?}",
        timed_ok.result
    );

    let loop_code =
        "const a = new Array(2000).fill(1); let n = 0; while (n < 50) { a.fill(n); n++; } n";
    let base_cap = Runtime::make()
        .limits(Limits {
            max_steps: Some(40),
            ..Limits::default()
        })
        .execute(loop_code);
    let timed_cap = Runtime::make()
        .limits(Limits {
            max_steps: Some(40),
            timeout_ms: Some(5_000),
            slice_ms: Some(5_000),
            ..Limits::default()
        })
        .execute(loop_code);
    assert_eq!(
        base_cap.result.as_ref().err().map(|d| d.kind.clone()),
        Some(DiagnosticKind::StepExceeded)
    );
    assert_eq!(
        timed_cap.result.as_ref().err().map(|d| d.kind.clone()),
        Some(DiagnosticKind::StepExceeded)
    );
}
