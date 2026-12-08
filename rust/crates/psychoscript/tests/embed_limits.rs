//! Embedder safety and per-call limits: a deterministic step budget, limits set for one live-session entry, a runtime's
//! compile stack budget, and panics turned into diagnostics at the public entry points.

use psychoscript::{
    Data, Diagnostic, DiagnosticKind, HostFunction, Limits, Outcome, ProgramOptions, Runtime,
};
use serde_json::json;

fn failed(o: &Outcome) -> &Diagnostic {
    match &o.result {
        Ok(v) => panic!("expected a failure, got {v:?}"),
        Err(e) => e,
    }
}

fn steps(n: u64) -> Limits {
    Limits {
        max_steps: Some(n),
        ..Limits::default()
    }
}

#[test]
fn a_step_budget_stops_an_infinite_loop() {
    let rt = Runtime::make().limits(steps(20_000));
    let out = rt.execute("while (true) {}");
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::StepExceeded);
    assert!(
        e.message_lossy().contains("20000"),
        "expected the cap in the message: {}",
        e.message_lossy()
    );
}

#[test]
fn a_step_budget_leaves_a_normal_program_alone() {
    let rt = Runtime::make().limits(steps(1_000_000));
    let out = rt.execute("let n = 0; for (let i = 0; i < 1000; i++) n += i; return n;");
    assert_eq!(out.json().unwrap(), json!(499_500));
}

#[test]
fn a_step_budget_is_per_session_call() {
    let rt = Runtime::make().limits(steps(30_000));
    let (mut s, started) = rt.session(
        "return { spin() { let x = 0; for (let i = 0; i < 20000; i++) x += i; return x; } };",
        &ProgramOptions::new(),
    );
    started.json().unwrap();
    // Each call spends about 20,000 steps: together they are over the cap, so a budget that weren't reset for each
    // call would stop the second.
    for _ in 0..2 {
        assert_eq!(s.call("spin", &[]).json().unwrap(), json!(199_990_000));
    }
}

#[test]
fn a_tight_session_step_budget_is_checked_from_the_start_of_each_call() {
    // The previous call's leftover step budget must not let the next call run past a smaller cap before its first
    // check: the check lands on the cap itself.
    let rt = Runtime::make().limits(steps(300));
    let (mut s, started) = rt.session(
        "return { spin(n) { let x = 0; for (let i = 0; i < n; i++) x += i; return x; } };",
        &ProgramOptions::new(),
    );
    started.json().unwrap();
    let e = failed(&s.call("spin", &[Data::from(json!(500))])).clone();
    assert_eq!(e.kind, DiagnosticKind::StepExceeded);
}

#[test]
fn enter_with_applies_a_step_budget_to_one_entry_only() {
    let rt = Runtime::make();
    let mut s = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let spin = |n: usize| format!("let x = 0; for (let i = 0; i < {n}; i++) x += i; return x;");
    let tight = steps(30_000);
    // The budget resets for each entry: two entries of about 20,000 steps each both fit in a 30,000-step cap.
    for _ in 0..2 {
        let out = s
            .enter_with(&tight, |ctx| {
                ctx.eval_module(&spin(20_000), "spin.js")
                    .unwrap()
                    .as_f64()
                    .unwrap()
            })
            .expect("entry should fit its own budget");
        assert_eq!(out, 199_990_000.0);
    }
    // The session's own limits are back: without one, a longer entry than the per-entry cap runs fine.
    let long = s
        .enter(|ctx| {
            ctx.eval_module(&spin(100_000), "long.js")
                .unwrap()
                .as_f64()
                .unwrap()
        })
        .expect("the session has no step budget of its own");
    assert_eq!(long, 4_999_950_000.0);
}

#[test]
fn enter_with_stops_an_infinite_loop_and_fails_the_session() {
    let rt = Runtime::make();
    let mut s = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let e = s
        .enter_with(&steps(5_000), |ctx| {
            let _ = ctx.eval_module("while (true) {}", "loop.js");
        })
        .expect_err("the loop must exceed the entry's step budget");
    assert_eq!(e.kind, DiagnosticKind::StepExceeded);
    assert!(s.is_fatal());
    assert!(s.enter(|_| ()).is_err());
}

#[test]
fn enter_with_refuses_invalid_limits_without_panicking() {
    let rt = Runtime::make();
    let mut s = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let bad = Limits {
        timeout_ms: Some(0),
        ..Limits::default()
    };
    let e = s
        .enter_with(&bad, |ctx| {
            let _ = ctx.object();
        })
        .expect_err("a zero timeout is refused");
    assert_eq!(e.kind, DiagnosticKind::ExecutionFailure);
    // The refusal changed nothing: the session still runs.
    assert_eq!(s.enter(|_| 7).unwrap(), 7);
}

#[test]
fn compile_stack_bytes_bounds_the_stack_compiling_in_place() {
    // A budget below the shared one moves a deeply nested program's compile to a helper thread rather than using the
    // caller's stack, and one above it lets a nested program compile in place.
    let nested = format!("return {}1{};", "(".repeat(200), ")".repeat(200));
    for budget in [128 << 10, 8 << 20] {
        let rt = Runtime::make().compile_stack_bytes(budget);
        assert_eq!(rt.execute(&nested).json().unwrap(), json!(1));
        let compiled = rt.compile(&nested).unwrap();
        assert_eq!(rt.execute(&compiled).json().unwrap(), json!(1));
        assert_eq!(
            rt.compile_module("return 2 + 2;", "small.js")
                .unwrap()
                .name(),
            "small.js"
        );
    }
}

#[test]
fn a_panicking_host_call_fails_a_session_instead_of_unwinding() {
    let rt = Runtime::make().globals(|_| {
        [(
            "boom",
            HostFunction::direct(|_ctx, _args| panic!("host failed")),
        )]
    });
    let (mut s, started) = rt.session(
        "return { go() { return boom(); } };",
        &ProgramOptions::new(),
    );
    started.json().unwrap();
    assert_eq!(
        failed(&s.call("go", &[])).kind,
        DiagnosticKind::ExecutionFailure
    );
    // The session is poisoned: it can't be called or saved as if nothing happened.
    assert_eq!(
        failed(&s.call("go", &[])).kind,
        DiagnosticKind::ExecutionFailure
    );
    assert!(s.save().is_err());
}

#[test]
fn a_panicking_live_entry_fails_the_session_instead_of_unwinding() {
    let rt = Runtime::make();
    let mut s = rt
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let e = s
        .enter(|_ctx| -> i32 { panic!("host failed") })
        .expect_err("the panic must come back as a diagnostic");
    assert_eq!(e.kind, DiagnosticKind::ExecutionFailure);
    assert!(s.is_fatal());
    assert!(s.enter(|_| ()).is_err());
}

#[test]
fn a_panicking_host_call_in_a_module_stops_its_session() {
    // The same panic through `Session::eval_compiled`, which drives a module's entry closure.
    let rt = Runtime::make().globals(|_| {
        [(
            "boom",
            HostFunction::direct(|_ctx, _args| panic!("host failed")),
        )]
    });
    let module = Runtime::make()
        .compile_module("boom();", "boom.js")
        .expect("compile boom.js");
    let (mut s, started) = rt.session("return {};", &ProgramOptions::new());
    started.json().unwrap();
    let e = failed(&s.eval_compiled(&module)).clone();
    assert_eq!(e.kind, DiagnosticKind::ExecutionFailure);
    assert!(s.save().is_err());
    // A run with the panic is also `ExecutionFailure` from `execute`, which already isolated it.
    let out = Runtime::make()
        .globals(|_| {
            [(
                "boom",
                HostFunction::direct(|_ctx, _args| panic!("host failed")),
            )]
        })
        .execute("boom();");
    assert_eq!(failed(&out).kind, DiagnosticKind::ExecutionFailure);
}

#[test]
fn a_step_budget_stops_a_module_evaluated_in_a_session() {
    let rt = Runtime::make().limits(steps(20_000));
    let module = Runtime::make()
        .compile_module("while (true) {}", "inf.js")
        .expect("compile inf.js");
    let (mut s, started) = rt.session("return {};", &ProgramOptions::new());
    started.json().unwrap();
    let e = failed(&s.eval_compiled(&module)).clone();
    assert_eq!(e.kind, DiagnosticKind::StepExceeded);
    assert_eq!(
        failed(&s.call("go", &[])).kind,
        DiagnosticKind::StepExceeded
    );
}

#[test]
fn a_step_budget_and_its_steps_are_saved_with_a_run() {
    // A saved state keeps both the cap and the steps the run had taken, so a resume goes on from them instead of
    // starting the budget over.
    let rt = Runtime::make().limits(steps(500_000));
    let program = rt.program(
        "let x = 0; while (true) { x += 1; }",
        &ProgramOptions::new(),
    );
    let suspender = program.suspender();
    let handle = std::thread::spawn(move || suspender.suspend(None));
    let saved = match program.run_resumable().unwrap() {
        psychoscript::RunOutcome::Suspended(s) => s.state,
        psychoscript::RunOutcome::Done(outcome) => {
            panic!("expected a suspend, got {outcome:?}");
        }
    };
    let _ = handle.join().unwrap();
    let header: serde_json::Value =
        serde_json::from_slice(&psychoscript::to_bytes(&saved)).unwrap();
    assert_eq!(header["header"]["limits"]["maxSteps"], json!(500_000));
    assert!(header["header"]["budget"]["stepsUsed"].as_u64().unwrap() > 0);
    // The resumed run still ends at the same cap.
    let out = rt.resume(&saved).unwrap().run().unwrap();
    assert_eq!(failed(&out).kind, DiagnosticKind::StepExceeded);
}
