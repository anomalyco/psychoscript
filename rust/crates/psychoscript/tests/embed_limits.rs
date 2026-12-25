//! Embedder safety and per-call limits: a deterministic step budget, limits set for one live-session entry, a runtime's
//! compile stack budget, and panics turned into diagnostics at the public entry points.

#![cfg(feature = "compiler")]

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use psychoscript::{
    CompiledModule, Data, Diagnostic, DiagnosticKind, Extension, HostFunction, HostValue, Limits,
    Outcome, ProgramOptions, RunOutcome, Runtime,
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

#[test]
fn enter_with_enforces_max_heap_bytes_on_unmetered_and_metered_sessions() {
    // 1. Session without a heap limit: `enter_with` enforces a temporary cap and restores unlimited afterwards.
    let mut unmetered = Runtime::make()
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let cap_64k = Limits {
        max_heap_bytes: Some(64 * 1024),
        ..Limits::default()
    };
    // Small allocation stays within the temporary cap.
    let small = unmetered
        .enter_with(&cap_64k, |ctx| {
            ctx.eval_module("return new Uint8Array(1024).length;", "small.js")
                .unwrap()
                .as_f64()
                .unwrap()
        })
        .expect("1 KiB fits in 64 KiB cap");
    assert_eq!(small, 1024.0);
    // After `enter_with`, the session is unlimited again: > 64 KiB succeeds.
    let big = unmetered
        .enter(|ctx| {
            let buf = ctx
                .eval_module("return new Uint8Array(128 * 1024);", "big.js")
                .unwrap();
            ctx.set_global("__buf", buf).unwrap();
            ctx.get(buf, "length").unwrap().as_f64().unwrap()
        })
        .expect("session restored to unlimited");
    assert_eq!(big, (128 * 1024) as f64);
    // Tightening onto an already-over-limit heap trips `MemoryLimitExceeded` immediately on the entry.
    let err = unmetered
        .enter_with(&cap_64k, |_ctx| 1)
        .expect_err("already-over-limit heap must fail tightened enter_with");
    assert_eq!(err.kind, DiagnosticKind::MemoryLimitExceeded);
    assert!(unmetered.is_fatal());

    // 1b. Fresh unmetered session: allocating past `enter_with` cap trips `MemoryLimitExceeded`.
    let mut unmetered2 = Runtime::make()
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let err = unmetered2
        .enter_with(&cap_64k, |ctx| {
            let _ = ctx.eval_module("return new Uint8Array(256 * 1024).length;", "over.js");
        })
        .expect_err("allocation past temporary cap must fail");
    assert_eq!(err.kind, DiagnosticKind::MemoryLimitExceeded);
    assert!(unmetered2.is_fatal());

    // 2. Metered session (256 KiB): tighten to 32 KiB for one entry, stay within it, then verify 256 KiB is back;
    // also verify temporarily lifting to `None` allows > 256 KiB and restores the 256 KiB cap afterwards.
    let base_limits = Limits {
        max_heap_bytes: Some(256 * 1024),
        ..Limits::default()
    };
    let mut metered = Runtime::make()
        .limits(base_limits)
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let tight_32k = Limits {
        max_heap_bytes: Some(32 * 1024),
        ..Limits::default()
    };
    // Fits within 32 KiB.
    metered
        .enter_with(&tight_32k, |ctx| {
            ctx.eval_module("return new Uint8Array(1024).length;", "fit.js")
                .unwrap();
        })
        .expect("1 KiB fits in tightened 32 KiB cap");
    // Original 256 KiB cap is restored: 100 KiB fits.
    metered
        .enter(|ctx| {
            let kept = ctx
                .eval_module("return new Uint8Array(100 * 1024);", "kept.js")
                .unwrap();
            ctx.set_global("__kept", kept).unwrap();
        })
        .expect("original 256 KiB cap restored");
    // Temporarily lifting cap to `None` allows a transient 300 KiB buffer that is dropped before exit.
    metered
        .enter_with(&Limits::default(), |ctx| {
            let n = ctx
                .eval_module("return new Uint8Array(300 * 1024).length;", "lift.js")
                .unwrap()
                .as_f64()
                .unwrap();
            assert_eq!(n, (300 * 1024) as f64);
        })
        .expect("temporarily lifted cap allows transient 300 KiB allocation");
    // Tightening onto the metered session (already holding 100 KiB live) with a 32 KiB cap fails.
    let err = metered
        .enter_with(&tight_32k, |ctx| {
            let _ = ctx.eval_module("return new Uint8Array(1024).length;", "over_tight.js");
        })
        .expect_err("100 KiB live heap must fail tightened 32 KiB cap");
    assert_eq!(err.kind, DiagnosticKind::MemoryLimitExceeded);
    assert!(metered.is_fatal());
}

#[test]
fn a_panicking_microtask_in_live_session_enter_is_caught_and_poisons_session() {
    let rt = Runtime::make().globals(|_| {
        [(
            "boom",
            HostFunction::direct(|_ctx, _args| panic!("microtask host panic")),
        )]
    });
    for use_enter_with in [false, true] {
        let mut s = rt
            .live_session("undefined;", &ProgramOptions::new())
            .unwrap();
        let res = if use_enter_with {
            s.enter_with(&steps(10_000), |ctx| {
                ctx.eval_module("Promise.resolve().then(() => boom());", "micro.js")
                    .unwrap();
            })
        } else {
            s.enter(|ctx| {
                ctx.eval_module("Promise.resolve().then(() => boom());", "micro.js")
                    .unwrap();
            })
        };
        let e = res.expect_err("panicking microtask must return ExecutionFailure, not unwind");
        assert_eq!(e.kind, DiagnosticKind::ExecutionFailure);
        assert!(s.is_fatal());
        assert!(s.enter(|_| ()).is_err());
    }
}

struct BootExt(CompiledModule);

impl Extension for BootExt {
    fn boot_modules(&self) -> Vec<CompiledModule> {
        vec![self.0.clone()]
    }
}

#[test]
fn a_small_step_budget_below_handover_fuel_is_enforced_across_resume() {
    // Cap = 500 is well below HANDOVER_FUEL (10_000): after suspending at ~150 steps, resuming
    // into a 600-iteration loop must stop with StepExceeded rather than running 10,000 steps.
    let boot_mod = Runtime::make()
        .compile_module("return { bootVal: 1 };", "boot.js")
        .unwrap();

    for with_boot in [false, true] {
        let entered = Arc::new(AtomicBool::new(false));
        let entered_c = entered.clone();

        let make_rt = |immediate: bool| {
            let entered_g = entered_c.clone();
            let rt = Runtime::make().limits(steps(500)).globals(move |_| {
                let entered_f = entered_g.clone();
                [(
                    "pause",
                    HostFunction::new_async(move |_, _| {
                        let entered_a = entered_f.clone();
                        async move {
                            if immediate {
                                return Ok(HostValue::Undefined);
                            }
                            entered_a.store(true, Ordering::Release);
                            std::future::pending::<()>().await;
                            Ok(HostValue::Undefined)
                        }
                    })
                    .idempotent(),
                )]
            });
            if with_boot {
                rt.extension(BootExt(boot_mod.clone()))
            } else {
                rt
            }
        };

        let code = "let sum = 0; for (let i = 0; i < 150; i++) sum += i; await pause(); for (let i = 0; i < 600; i++) sum += i; return sum;";
        let rt = make_rt(false);
        let program = rt.program(code, &ProgramOptions::new());
        let suspender = program.suspender();
        let entered_w = entered.clone();
        let handle = std::thread::spawn(move || {
            while !entered_w.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            suspender.suspend(None)
        });
        let saved = match program.run_resumable().unwrap() {
            RunOutcome::Suspended(s) => s.state,
            RunOutcome::Done(outcome) => {
                panic!("with_boot={with_boot}: expected suspend, got {outcome:?}");
            }
        };
        let _ = handle.join().unwrap();

        let header: serde_json::Value =
            serde_json::from_slice(&psychoscript::to_bytes(&saved)).unwrap();
        assert_eq!(header["header"]["limits"]["maxSteps"], json!(500));
        let steps_used = header["header"]["budget"]["stepsUsed"].as_u64().unwrap();
        assert!(
            (150..=500).contains(&steps_used),
            "with_boot={with_boot}: unexpected stepsUsed={steps_used}"
        );

        let rt_resume = make_rt(true);
        let out = rt_resume.resume(&saved).unwrap().run().unwrap();
        assert_eq!(
            failed(&out).kind,
            DiagnosticKind::StepExceeded,
            "with_boot={with_boot}: resumed run must stop at 500 steps, not run past HANDOVER_FUEL"
        );
    }
}

#[test]
fn sparse_array_fuel_steps_count_against_max_steps() {
    let rt = Runtime::make().limits(steps(500));
    let out = rt.execute("const a = []; a[100000] = 1; a.forEach(() => {}); return 1;");
    assert_eq!(failed(&out).kind, DiagnosticKind::StepExceeded);
}

#[test]
#[should_panic(expected = "max_steps must be at least 1.")]
fn runtime_limits_rejects_zero_max_steps() {
    let _ = Runtime::make().limits(steps(0));
}

#[test]
fn enter_with_rejects_zero_max_steps_without_panicking() {
    let mut s = Runtime::make()
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let e = s
        .enter_with(&steps(0), |_| 1)
        .expect_err("max_steps: Some(0) must be refused");
    assert_eq!(e.kind, DiagnosticKind::ExecutionFailure);
    assert!(e.message_lossy().contains("max_steps"));
    assert_eq!(s.enter(|_| 42).unwrap(), 42);
}

#[test]
fn enter_with_restores_slice_ms_cleanly_on_drop() {
    // Session created with no slice_ms: running one entry with a tight slice_ms must not leave
    // slice state active on subsequent unrestricted entries (nor when a tight slice_ms entry
    // finishes normally).
    let mut s = Runtime::make()
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let with_slice = Limits {
        slice_ms: Some(50),
        ..Limits::default()
    };
    let v = s
        .enter_with(&with_slice, |ctx| {
            ctx.eval_module("return 1 + 2;", "quick.js")
                .unwrap()
                .as_f64()
                .unwrap()
        })
        .unwrap();
    assert_eq!(v, 3.0);
    // Subsequent unrestricted entry sleeping > 50ms (well past the previous entry's slice_ms)
    // and then executing JS must succeed with no leftover slice timer.
    let v2 = s
        .enter(|ctx| {
            std::thread::sleep(std::time::Duration::from_millis(80));
            ctx.eval_module(
                "let n = 0; for (let i = 0; i < 5000; i++) n += i; return n;",
                "after.js",
            )
            .unwrap()
            .as_f64()
            .unwrap()
        })
        .expect("session must not retain previous enter_with slice_ms");
    assert_eq!(v2, 12_497_500.0);
}

#[test]
fn live_session_last_entry_steps_tracks_enter_and_enter_with() {
    let spin = |n: usize| format!("let x = 0; for (let i = 0; i < {n}; i++) x += i; return x;");

    // 1. Unmetered session: starts as None, stays None on unmetered enter, reports on metered enter_with.
    let mut unmetered = Runtime::make()
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    assert_eq!(unmetered.last_entry_steps(), None);

    unmetered
        .enter(|ctx| {
            assert_eq!(ctx.steps_used(), None);
            ctx.eval_module(&spin(500), "unmetered.js").unwrap();
            assert_eq!(ctx.steps_used(), None);
        })
        .unwrap();
    assert_eq!(unmetered.last_entry_steps(), None);

    let (before_js, after_js) = unmetered
        .enter_with(&steps(50_000), |ctx| {
            let before = ctx.steps_used();
            ctx.eval_module(&spin(1_000), "metered1.js").unwrap();
            let after = ctx.steps_used();
            (before, after)
        })
        .unwrap();
    assert_eq!(before_js, Some(0));
    let first = after_js.expect("steps_used should be Some under max_steps");
    assert!(first >= 1_000, "expected at least 1000 steps, got {first}");
    assert_eq!(unmetered.last_entry_steps(), Some(first));

    // A second identical entry resets the counter and produces the exact same deterministic count.
    let second = unmetered
        .enter_with(&steps(50_000), |ctx| {
            ctx.eval_module(&spin(1_000), "metered2.js").unwrap();
            ctx.steps_used().unwrap()
        })
        .unwrap();
    assert_eq!(second, first);
    assert_eq!(unmetered.last_entry_steps(), Some(first));

    // Returning to an unmetered enter resets last_entry_steps to None (no stale reading).
    unmetered
        .enter(|ctx| {
            assert_eq!(ctx.steps_used(), None);
        })
        .unwrap();
    assert_eq!(unmetered.last_entry_steps(), None);

    // 2. Metered session: tracks enter, preserves previous reading on rejected enter_with, clears when lifted.
    let mut metered = Runtime::make()
        .limits(steps(50_000))
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    assert_eq!(metered.last_entry_steps(), None);

    metered.enter(|_| ()).unwrap();
    assert_eq!(metered.last_entry_steps(), Some(0));

    metered
        .enter(|ctx| {
            ctx.eval_module(&spin(1_500), "session_metered.js").unwrap();
        })
        .unwrap();
    let metered_steps = metered.last_entry_steps().unwrap();
    assert!(metered_steps >= 1_500);

    // Invalid enter_with leaves the session and its previous last_entry_steps untouched.
    let err = metered.enter_with(&steps(0), |_| ()).unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::ExecutionFailure);
    assert_eq!(metered.last_entry_steps(), Some(metered_steps));

    // Temporarily lifting max_steps to None reports None for that entry, then resumes reporting on enter.
    metered
        .enter_with(&Limits::default(), |ctx| {
            assert_eq!(ctx.steps_used(), None);
        })
        .unwrap();
    assert_eq!(metered.last_entry_steps(), None);

    metered
        .enter(|ctx| {
            ctx.eval_module(&spin(200), "resumed.js").unwrap();
        })
        .unwrap();
    assert!(metered.last_entry_steps().unwrap() >= 200);
}

#[test]
fn live_session_last_entry_steps_includes_drained_microtasks() {
    let mut s = Runtime::make()
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let in_closure = s
        .enter_with(&steps(50_000), |ctx| {
            ctx.eval_module(
                "Promise.resolve().then(() => { let n = 0; for (let i = 0; i < 1000; i++) n += i; });",
                "micro_steps.js",
            )
            .unwrap();
            ctx.steps_used().unwrap()
        })
        .unwrap();
    let total = s.last_entry_steps().unwrap();
    assert!(
        total >= in_closure + 1_000,
        "expected drained microtask steps to be included: in_closure={in_closure}, total={total}"
    );
}

#[test]
fn live_session_last_entry_steps_preserved_on_step_exceeded_and_panic() {
    // StepExceeded preserves the count that tripped the cap, even across later calls on the fatal session.
    let mut s = Runtime::make()
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let err = s
        .enter_with(&steps(5_000), |ctx| {
            let _ = ctx.eval_module("while (true) {}", "inf.js");
        })
        .unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::StepExceeded);
    let exceeded = s
        .last_entry_steps()
        .expect("steps recorded on StepExceeded");
    assert!(exceeded > 5_000, "expected > 5000 steps, got {exceeded}");
    assert!(s.enter(|_| ()).is_err());
    assert_eq!(s.last_entry_steps(), Some(exceeded));

    // A host panic after JS execution records the steps spent before the panic.
    let mut p = Runtime::make()
        .live_session("undefined;", &ProgramOptions::new())
        .unwrap();
    let err = p
        .enter_with(&steps(50_000), |ctx| {
            ctx.eval_module(
                "let x = 0; for (let i = 0; i < 600; i++) x += i;",
                "before_panic.js",
            )
            .unwrap();
            panic!("host failure");
        })
        .unwrap_err();
    assert_eq!(err.kind, DiagnosticKind::ExecutionFailure);
    let panicked_steps = p.last_entry_steps().expect("steps recorded on host panic");
    assert!(
        panicked_steps >= 600,
        "expected >= 600 steps, got {panicked_steps}"
    );
    assert!(p.enter(|_| ()).is_err());
    assert_eq!(p.last_entry_steps(), Some(panicked_steps));
}

#[test]
fn host_ctx_steps_used_works_in_direct_host_functions() {
    let read_steps = || {
        HostFunction::direct(|ctx, _| match ctx.steps_used() {
            Some(n) => Ok(psychoscript::Val::num(n as f64)),
            None => Ok(psychoscript::Val::null()),
        })
    };

    // Unmetered execute returns null (None).
    let unmetered = Runtime::make()
        .globals(move |_| [("stepsUsed", read_steps())])
        .execute("return stepsUsed();");
    assert_eq!(unmetered.json().unwrap(), json!(null));

    // Metered execute reports monotonically increasing steps.
    let metered = Runtime::make()
        .limits(steps(50_000))
        .globals(move |_| [("stepsUsed", read_steps())])
        .execute(
            "const a = stepsUsed();
             let x = 0;
             for (let i = 0; i < 400; i++) x += i;
             const b = stepsUsed();
             for (let i = 0; i < 800; i++) x += i;
             const c = stepsUsed();
             return [a, b, c];",
        );
    let vals = metered.json().unwrap();
    let a = vals[0].as_f64().unwrap() as u64;
    let b = vals[1].as_f64().unwrap() as u64;
    let c = vals[2].as_f64().unwrap() as u64;
    assert!(b >= a + 400, "a={a}, b={b}");
    assert!(c >= b + 800, "b={b}, c={c}");

    // Metered Session resets per call.
    let rt = Runtime::make()
        .limits(steps(50_000))
        .globals(move |_| [("stepsUsed", read_steps())]);
    let (mut s, started) = rt.session(
        "return { work() { let x = 0; for (let i = 0; i < 500; i++) x += i; return stepsUsed(); } };",
        &ProgramOptions::new(),
    );
    started.json().unwrap();
    let call1 = s.call("work", &[]).json().unwrap().as_f64().unwrap() as u64;
    let call2 = s.call("work", &[]).json().unwrap().as_f64().unwrap() as u64;
    assert!(call1 >= 500, "call1={call1}");
    assert_eq!(call1, call2);
}
