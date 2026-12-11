//! A run can overrun its timeout inside one native step (a built-in or a synchronous host call) that the VM can't cut
//! short: it checks the time once more as the program ends.

#![cfg(feature = "compiler")]

use std::time::{Duration, Instant};

use psychoscript::{
    Clock, DiagnosticKind, HostFunction, HostValue, Limits, Outcome, ProgramOptions, Runtime,
};
use serde_json::json;

const JSON_OF_BYTES: &str = "return JSON.stringify(new Uint8Array(300000)).length";

fn runtime(timeout_ms: u64, clock: Clock) -> Runtime {
    Runtime::make()
        .limits(Limits {
            timeout_ms: Some(timeout_ms),
            clock,
            ..Limits::default()
        })
        .globals(|_| {
            [(
                "block",
                HostValue::from(HostFunction::new(|args, _| {
                    let ms = args.first().and_then(HostValue::as_f64).unwrap_or(0.0);
                    let until = Instant::now() + Duration::from_secs_f64(ms / 1000.0);
                    while Instant::now() < until {}
                    HostValue::from(ms)
                })),
            )]
        })
}

fn timed_out(o: &Outcome) {
    match &o.result {
        Err(d) => {
            assert_eq!(d.kind, DiagnosticKind::TimeoutExceeded, "{}", d.message);
            assert_eq!(d.message.to_string(), "Execution timed out after 10ms.");
        }
        Ok(v) => panic!("expected a timeout, got {v}"),
    }
}

#[test]
fn a_run_that_ends_past_its_timeout_times_out() {
    let rt = runtime(10, Clock::Wall);
    timed_out(&rt.execute("return block(40)"));
    timed_out(&rt.execute("block(40); throw new Error('late')"));
    timed_out(&rt.execute(JSON_OF_BYTES));
    timed_out(&runtime(10, Clock::ThreadCpu).execute(JSON_OF_BYTES));
}

#[test]
fn a_run_that_ends_within_its_timeout_succeeds() {
    let o = runtime(5_000, Clock::Wall).execute("return block(40)");
    assert_eq!(o.result.unwrap().to_json(), json!(40));
    let o = Runtime::make().execute(JSON_OF_BYTES);
    assert_eq!(o.result.unwrap().to_json(), json!(3188891));
}

// As for a timeout found mid-call, the session stays failed (see `Session`).
#[test]
fn a_session_call_that_ends_past_its_timeout_times_out_and_leaves_the_session_failed() {
    let rt = runtime(10, Clock::Wall);
    let code =
        "return { bytes() { return JSON.stringify(new Uint8Array(300000)).length }, one: () => 1 }";
    let (mut s, started) = rt.session(code, &ProgramOptions::new());
    started.result.unwrap();
    timed_out(&s.call("bytes", &[]));
    timed_out(&s.call("one", &[]));
    let (mut s, started) = rt.session(code, &ProgramOptions::new());
    started.result.unwrap();
    timed_out(&s.eval_module("return block(40)", "cell"));
    timed_out(&s.eval_module("return 2", "next"));
    let (mut s, started) = runtime(5_000, Clock::Wall).session(code, &ProgramOptions::new());
    started.result.unwrap();
    assert_eq!(s.call("one", &[]).result.unwrap().to_json(), json!(1));
}
