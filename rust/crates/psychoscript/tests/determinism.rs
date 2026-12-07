//! The clock and random number services a host gives a run (`ProgramOptions::clock`, `ProgramOptions::random_seed`,
//! `Runtime::clock`, `Runtime::random`): what `Date` and `Math.random()` read.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use psychoscript::{
    ClockService, FixedClock, HostFunction, HostValue, Json, LiveClock, Outcome, ProgramOptions,
    RandomService, Runtime, TestClock, from_bytes, to_bytes,
};
use serde_json::json;

fn ok(o: &Outcome) -> Json {
    match &o.result {
        Ok(v) => v.to_json(),
        Err(e) => panic!("expected success, got {}: {}", e.kind, e.message),
    }
}

/// 2024-03-01T12:34:56.789Z.
const T: i64 = 1_709_296_496_789;

const SAMPLES: &str =
    "const xs = []; for (let i = 0; i < 64; i++) xs.push(Math.random()); return xs;";

fn samples(o: &Outcome) -> Vec<f64> {
    ok(o)
        .as_array()
        .expect("an array")
        .iter()
        .map(|v| v.as_f64().expect("a number"))
        .collect()
}

#[test]
fn a_fixed_clock_is_what_every_date_reads() {
    let o = Runtime::make().execute_with(
        r#"
        const d = new Date();
        return [Date.now(), d.getTime(), d.toISOString(), Date(), new Date(Date.now()).getUTCFullYear()];
        "#,
        &ProgramOptions::new().clock(FixedClock(T)),
    );
    let fixed = Runtime::make().execute(&format!("return new Date({T}).toString()"));
    assert_eq!(
        ok(&o),
        json!([T, T, "2024-03-01T12:34:56.789Z", ok(&fixed), 2024])
    );
}

#[test]
fn a_clock_past_the_range_of_dates_reads_as_an_invalid_date() {
    let o = Runtime::make().execute_with(
        "return [String(Date.now()), String(new Date().getTime()), Date(), String(new Date())]",
        &ProgramOptions::new().clock(FixedClock(i64::MAX)),
    );
    assert_eq!(
        ok(&o),
        json!(["NaN", "NaN", "Invalid Date", "Invalid Date"])
    );
}

#[test]
fn a_fixed_clock_on_the_runtime_applies_to_every_run() {
    let rt = Runtime::make().clock(FixedClock(T));
    assert_eq!(ok(&rt.execute("return Date.now()")), json!(T));
    // Options win over the runtime's.
    let o = rt.execute_with(
        "return Date.now()",
        &ProgramOptions::new().clock(FixedClock(0)),
    );
    assert_eq!(ok(&o), json!(0));
}

#[test]
fn console_time_reads_the_clock() {
    let clock = TestClock::new(T);
    let tick = clock.clone();
    let rt = Runtime::make().globals(move |_| {
        let tick = tick.clone();
        [(
            "tick",
            HostFunction::new(move |args, _| {
                tick.adjust(args[0].as_f64().unwrap_or(0.0) as i64);
                HostValue::Null
            }),
        )]
    });
    let o = rt.execute_with(
        r#"console.time("t"); tick(1500); console.timeEnd("t"); return null"#,
        &ProgramOptions::new().clock(clock),
    );
    assert_eq!(ok(&o), Json::Null);
    assert_eq!(o.log_lines(), vec!["t: 1.500s"]);
}

#[test]
fn a_test_clock_moves_only_when_the_host_moves_it() {
    let clock = TestClock::new(T);
    assert_eq!(clock.now_ms(), T);
    let host = clock.clone();
    let rt = Runtime::make().globals(move |_| {
        let (set, adjust) = (host.clone(), host.clone());
        [
            (
                "set",
                HostFunction::new(move |args, _| {
                    set.set(args[0].as_f64().unwrap_or(0.0) as i64);
                    HostValue::Null
                }),
            ),
            (
                "sleep",
                HostFunction::new_async(move |args, _| {
                    let adjust = adjust.clone();
                    let ms = args[0].as_f64().unwrap_or(0.0) as i64;
                    async move {
                        adjust.adjust(ms);
                        Ok(HostValue::Null)
                    }
                }),
            ),
        ]
    });
    let o = rt.execute_with(
        r#"
        const seen = [Date.now(), Date.now()];
        await sleep(250);
        seen.push(Date.now(), new Date().getTime());
        await sleep(1000);
        seen.push(Date.now());
        set(0);
        seen.push(new Date().toISOString());
        return seen;
        "#,
        &ProgramOptions::new().clock(clock.clone()),
    );
    assert_eq!(
        ok(&o),
        json!([T, T, T + 250, T + 250, T + 1250, "1970-01-01T00:00:00.000Z"])
    );
    assert_eq!(clock.now_ms(), 0);
}

#[test]
fn a_custom_clock_is_read_on_every_call() {
    #[derive(Default)]
    struct Ticking(AtomicU64);
    impl ClockService for Ticking {
        fn now_ms(&self) -> i64 {
            self.0.fetch_add(10, Ordering::Relaxed) as i64
        }
    }
    let o = Runtime::make().execute_with(
        "return [Date.now(), Date.now(), new Date().getTime()]",
        &ProgramOptions::new().clock(Ticking::default()),
    );
    assert_eq!(ok(&o), json!([0, 10, 20]));
}

#[test]
fn the_live_clock_is_the_default() {
    let before = LiveClock.now_ms();
    let o = Runtime::make().execute("return Date.now()");
    let after = LiveClock.now_ms();
    let now = ok(&o).as_i64().unwrap();
    assert!(
        before <= now && now <= after,
        "{before} <= {now} <= {after}"
    );
    let o =
        Runtime::make().execute_with("return Date.now()", &ProgramOptions::new().clock(LiveClock));
    assert!(ok(&o).as_i64().unwrap() >= after);
}

#[test]
fn the_same_seed_gives_the_same_numbers() {
    let rt = Runtime::make();
    let a = samples(&rt.execute_with(SAMPLES, &ProgramOptions::new().random_seed(42)));
    let b = samples(&rt.execute_with(SAMPLES, &ProgramOptions::new().random_seed(42)));
    let c = samples(&rt.execute_with(SAMPLES, &ProgramOptions::new().random_seed(43)));
    let zero = samples(&rt.execute_with(SAMPLES, &ProgramOptions::new().random_seed(0)));
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_ne!(a, zero);
    for x in a.iter().chain(&c).chain(&zero) {
        assert!((0.0..1.0).contains(x), "{x}");
    }
    // Not a constant, nor a short cycle.
    let mut distinct = a.clone();
    distinct.sort_by(f64::total_cmp);
    distinct.dedup();
    assert_eq!(distinct.len(), a.len());
}

#[test]
fn without_a_seed_runs_differ() {
    let rt = Runtime::make();
    let a = samples(&rt.execute(SAMPLES));
    let b = samples(&rt.execute(SAMPLES));
    assert_ne!(a, b);
}

#[test]
fn a_custom_random_service_is_what_math_random_reads() {
    struct Steps(AtomicU64);
    impl RandomService for Steps {
        fn next_f64(&self) -> f64 {
            self.0.fetch_add(1, Ordering::Relaxed) as f64 / 8.0
        }
    }
    let o = Runtime::make().execute_with(
        "return [Math.random(), Math.random(), Math.random()]",
        &ProgramOptions::new().random(Steps(AtomicU64::new(1))),
    );
    assert_eq!(ok(&o), json!([0.125, 0.25, 0.375]));
    // On the runtime, for every run; options win over it.
    let rt = Runtime::make().random(Steps(AtomicU64::new(4)));
    assert_eq!(ok(&rt.execute("return Math.random()")), json!(0.5));
    let o = rt.execute_with(SAMPLES, &ProgramOptions::new().random_seed(42));
    let seeded = Runtime::make().execute_with(SAMPLES, &ProgramOptions::new().random_seed(42));
    assert_eq!(samples(&o), samples(&seeded));
}

#[test]
fn a_seeded_session_goes_on_with_its_numbers_after_a_restore() {
    const NEXT: &str = "return { next() { return [Math.random(), Date.now()] } }";
    let rt = Runtime::make().clock(FixedClock(T));
    let options = ProgramOptions::new().random_seed(7);
    let (mut whole, _) = rt.session(NEXT, &options);
    let expected: Vec<Json> = (0..6).map(|_| ok(&whole.call("next", &[]))).collect();

    let (mut first, _) = rt.session(NEXT, &options);
    let mut seen: Vec<Json> = (0..3).map(|_| ok(&first.call("next", &[]))).collect();
    let state = from_bytes(&to_bytes(&first.save().unwrap())).unwrap();
    let mut restored = rt.restore_session(&state).unwrap();
    seen.extend((0..3).map(|_| ok(&restored.call("next", &[]))));
    assert_eq!(seen, expected);
    assert!(seen.iter().all(|s| s[1] == json!(T)));
}

#[test]
fn services_are_shared_across_threads() {
    fn shared<T: Send + Sync + Clone + 'static>() {}
    shared::<TestClock>();
    shared::<FixedClock>();
    shared::<LiveClock>();
    shared::<ProgramOptions>();
    let _: Arc<dyn ClockService> = Arc::new(TestClock::new(0));
}
