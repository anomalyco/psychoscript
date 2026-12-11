//! The engine's caps on live objects, live strings and array length: today's values by default, each set by the
//! embedder through `Limits`, and each one's error naming the limit, its value and what the run held. The byte limit
//! (`max_heap_bytes`) bounds what they hold, independently.

use psychoscript::{
    DEFAULT_MAX_ARRAY_LENGTH, DEFAULT_MAX_OBJECTS, DEFAULT_MAX_STRINGS, Diagnostic, DiagnosticKind,
    LIMIT_CEILING, Limits, Outcome, Runtime,
};
use serde_json::json;

fn failed(o: &Outcome) -> &Diagnostic {
    match &o.result {
        Ok(v) => panic!("expected a failure, got {v:?}"),
        Err(e) => e,
    }
}

/// Keeps `n` three-element arrays live: `n` objects besides the one holding them.
fn keep_arrays(n: usize) -> String {
    format!(
        "const keep = []; for (let i = 0; i < {n}; i++) keep.push([i, i + 1, i + 2]); return keep.length;"
    )
}

/// Keeps `n` distinct strings live.
fn keep_strings(n: usize) -> String {
    format!(
        "const keep = []; for (let i = 0; i < {n}; i++) keep.push('s' + i); return keep.length;"
    )
}

#[test]
fn the_defaults_are_todays_values() {
    assert_eq!(DEFAULT_MAX_OBJECTS, 2_000_000);
    assert_eq!(DEFAULT_MAX_STRINGS, 4_000_000);
    assert_eq!(DEFAULT_MAX_ARRAY_LENGTH, 10_000_000);
    assert_eq!(LIMIT_CEILING, u32::MAX as usize);
}

#[test]
fn by_default_a_run_holds_up_to_two_million_objects() {
    let rt = Runtime::make();
    assert_eq!(
        rt.execute(&keep_arrays(1_990_000)).json().unwrap(),
        json!(1_990_000)
    );
    let out = rt.execute(&keep_arrays(2_100_000));
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::ObjectLimitExceeded);
    let message = e.message_lossy();
    assert!(
        message.starts_with(
            "Execution reached its live object limit of 2000000 (2000000 live objects)"
        ) && message.ends_with("raise Limits::max_objects."),
        "{message}"
    );
}

#[test]
fn a_raised_object_limit_admits_more() {
    let rt = Runtime::make().limits(Limits {
        max_objects: Some(3_500_000),
        ..Limits::default()
    });
    assert_eq!(
        rt.execute(&keep_arrays(3_000_000)).json().unwrap(),
        json!(3_000_000)
    );
}

#[test]
fn a_lowered_object_limit_names_its_value() {
    let rt = Runtime::make().limits(Limits {
        max_objects: Some(60_000),
        ..Limits::default()
    });
    let out = rt.execute(&keep_arrays(100_000));
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::ObjectLimitExceeded);
    assert!(
        e.message_lossy()
            .starts_with("Execution reached its live object limit of 60000 (60000 live objects)"),
        "{}",
        e.message_lossy()
    );
}

#[test]
fn by_default_a_run_holds_up_to_four_million_strings() {
    let rt = Runtime::make();
    let out = rt.execute(&keep_strings(4_100_000));
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::StringLimitExceeded);
    let message = e.message_lossy();
    assert!(
        message.starts_with("Execution reached its live string limit of 4000000 (")
            && message.ends_with(" live strings); raise Limits::max_strings."),
        "{message}"
    );
}

#[test]
fn a_raised_string_limit_admits_more() {
    let rt = Runtime::make().limits(Limits {
        max_strings: Some(6_000_000),
        ..Limits::default()
    });
    assert_eq!(
        rt.execute(&keep_strings(4_500_000)).json().unwrap(),
        json!(4_500_000)
    );
}

#[test]
fn by_default_arrays_and_buffers_stop_at_ten_million_elements() {
    let rt = Runtime::make();
    let out = rt.execute(
        "const tries = [() => new Float64Array(16_000_000), () => new ArrayBuffer(80_000_001), () => { const a = []; for (let i = 0; i < 10_000_001; i++) a.push(0); }];\n\
         return [new Float64Array(10_000_000).length, ...tries.map(f => { try { f(); return null; } catch (e) { return [e.name, e.message]; } })];",
    );
    assert_eq!(
        out.json().unwrap(),
        json!([
            10_000_000,
            ["RangeError", "Invalid array length"],
            ["RangeError", "Invalid array buffer length"],
            ["RangeError", "Invalid array length."]
        ])
    );
}

#[test]
fn a_raised_array_length_admits_longer_arrays_and_buffers() {
    let rt = Runtime::make().limits(Limits {
        max_array_length: Some(20_000_000),
        ..Limits::default()
    });
    let out = rt.execute(
        "const f = new Float64Array(16_000_000); f[15_999_999] = 2;\n\
         const a = []; for (let i = 0; i < 12_000_000; i++) a.push(i);\n\
         return [f.length, f[15_999_999], a.length, new ArrayBuffer(160_000_000).byteLength];",
    );
    assert_eq!(
        out.json().unwrap(),
        json!([16_000_000, 2, 12_000_000, 160_000_000])
    );
}

#[test]
fn the_byte_limit_still_bounds_what_raised_caps_admit() {
    let rt = Runtime::make().limits(Limits {
        max_objects: Some(10_000_000),
        max_heap_bytes: Some(64 << 20),
        ..Limits::default()
    });
    let out = rt.execute(&keep_arrays(3_000_000));
    let e = failed(&out);
    assert_eq!(e.kind, DiagnosticKind::MemoryLimitExceeded);
    assert!(
        e.message_lossy().contains("of 67108864 bytes"),
        "{}",
        e.message_lossy()
    );
}

#[test]
fn caps_out_of_range_are_refused() {
    for limits in [
        Limits {
            max_objects: Some(0),
            ..Limits::default()
        },
        Limits {
            max_strings: Some(LIMIT_CEILING + 1),
            ..Limits::default()
        },
        Limits {
            max_array_length: Some(0),
            ..Limits::default()
        },
    ] {
        let refused = std::panic::catch_unwind(|| drop(Runtime::make().limits(limits)));
        let message = refused.expect_err("an out-of-range cap is refused");
        let text = message
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| message.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default();
        assert!(text.contains("must be from 1 to 4294967295"), "{text}");
    }
}
