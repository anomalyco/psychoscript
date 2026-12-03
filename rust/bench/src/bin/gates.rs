//! The gates `perf/rust.bench.ts` holds every change to with strobe: one gate per invocation, so strobe measures each
//! one's CPU on its own. Each prints `gate <name>=<count>` lines, which the bench reports as exact counters, and exits 1
//! when an absolute gate fails, so `strobe bench --check` fails with it.
//! Usage: gates <zero-alloc|no-leak|durable|interp>
//!
//! - zero-alloc: hot paths allocate nothing per iteration. Each runs at two iteration counts in a session, and the
//!   allocations of the larger call must equal the smaller's: any difference is per-iteration allocation.
//! - no-leak: whole lifetimes (a run, a session with calls, a save and a restore) give back every byte. Live bytes
//!   after a warm-up and after many more lifetimes must be equal.
//! - durable: a session saved to bytes and restored after each call answers as one that never stopped; reports the
//!   snapshot bytes, held to base's exactly.
//! - interp: plain interpreter work for the CPU comparison; checks each answer.

use std::alloc::{GlobalAlloc, Layout, System};
use std::process::ExitCode;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};

use psychoscript::{
    Data, Diagnostic, Json, ProgramOptions, Runtime, Session, from_bytes, to_bytes,
};
use serde_json::json;

/// Counts every allocation and reallocation and the bytes live, for the whole process.
struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicIsize = AtomicIsize::new(0);

// SAFETY: forwards every call to `System` unchanged; the counters are atomics and allocate nothing.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        LIVE.fetch_add(
            new_size as isize - layout.size() as isize,
            Ordering::Relaxed,
        );
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocs() -> u64 {
    ALLOCS.load(Ordering::Relaxed)
}

fn live() -> isize {
    LIVE.load(Ordering::Relaxed)
}

/// Hot paths that must not allocate per iteration: `name(n)` runs its body `n` times and returns a number.
const HOT: &str = r#"
const point = { x: 1, y: 2 };
const add = (a, b) => a + b;
const slots = [0, 0, 0, 0];
const floats = new Float32Array(16);
class Counter { constructor() { this.n = 0 } inc() { this.n++ } }
const counter = new Counter();
return {
  numeric(n) { let s = 0; for (let i = 0; i < n; i++) s = (s + i * 3) % 1000003; return s },
  property(n) { for (let i = 0; i < n; i++) point.x = point.x + point.y; return point.x },
  closure(n) { let s = 0; for (let i = 0; i < n; i++) s = add(s, i); return s },
  array(n) { for (let i = 0; i < n; i++) slots[i & 3] += i; return slots[0] },
  typed(n) { for (let i = 0; i < n; i++) floats[i & 15] = i; return floats[15] },
  method(n) { for (let i = 0; i < n; i++) counter.inc(); return counter.n },
};
"#;

const HOT_PATHS: [&str; 6] = ["numeric", "property", "closure", "array", "typed", "method"];

fn message(d: Diagnostic) -> String {
    d.message.to_string_lossy().into_owned()
}

fn call(session: &mut Session, name: &str, args: &[Json]) -> Result<Json, String> {
    let args: Vec<Data> = args.iter().cloned().map(Data::from).collect();
    match session.call(name, &args).result {
        Ok(v) => Ok(v.to_json()),
        Err(e) => Err(format!(
            "{name}: {}: {}",
            e.kind,
            e.message.to_string_lossy()
        )),
    }
}

/// Allocations of one session call.
fn counted(session: &mut Session, name: &str, n: u64) -> Result<u64, String> {
    let before = allocs();
    call(session, name, &[json!(n)])?;
    Ok(allocs() - before)
}

fn zero_alloc() -> Result<bool, String> {
    let rt = Runtime::make();
    let (mut session, started) = rt.session(HOT, &ProgramOptions::new());
    started.result.map_err(message)?;
    let mut ok = true;
    for name in HOT_PATHS {
        // Warm-up: lazy built-ins, inline caches and the call's own buffers settle first.
        for _ in 0..3 {
            counted(&mut session, name, 1_000)?;
        }
        let small = counted(&mut session, name, 1_000)?;
        let large = counted(&mut session, name, 1_000_000)?;
        let extra = large.saturating_sub(small);
        println!("gate allocs.{name}={extra}");
        if extra != 0 {
            eprintln!(
                "zero-alloc: {name} allocated {extra} more times over 999,000 extra iterations"
            );
            ok = false;
        }
    }
    Ok(ok)
}

/// Strings, objects, closures, a Map, JSON and an error: garbage of every kind, all of it dropped with the run.
const CHURN: &str = r#"
const m = new Map();
for (let i = 0; i < 200; i++) m.set("k" + i, { i, s: String(i).repeat(3), f: () => i });
const text = JSON.stringify([...m.values()].map((v) => ({ i: v.i, s: v.s })));
let caught = 0;
try { throw new TypeError("churn") } catch (e) { caught = e.message.length }
return JSON.parse(text).length + caught;
"#;

const STATEFUL: &str = r#"
let items = [];
return {
  push(n) { items.push({ n, label: "item " + n }); return items.length },
  total() { return items.reduce((s, x) => s + x.n, 0) },
};
"#;

/// One whole lifetime: a run, then a session that is called, saved, restored and called again.
fn lifetime(rt: &Runtime) -> Result<(), String> {
    rt.execute(CHURN).result.map_err(message)?;
    let (mut session, started) = rt.session(STATEFUL, &ProgramOptions::new());
    started.result.map_err(message)?;
    for n in 0..20 {
        call(&mut session, "push", &[json!(n)])?;
    }
    let bytes = to_bytes(&session.save().map_err(|e| e.to_string())?);
    drop(session);
    let state = from_bytes(&bytes).map_err(|e| e.to_string())?;
    let mut restored = rt.restore_session(&state).map_err(|e| e.to_string())?;
    call(&mut restored, "total", &[])?;
    Ok(())
}

fn no_leak() -> Result<bool, String> {
    let rt = Runtime::make();
    for _ in 0..50 {
        lifetime(&rt)?;
    }
    let warm = live();
    for _ in 0..500 {
        lifetime(&rt)?;
    }
    let grown = (live() - warm).max(0);
    println!("gate leak.bytes={grown}");
    if grown != 0 {
        eprintln!("no-leak: {grown} bytes still live after 500 more lifetimes");
    }
    Ok(grown == 0)
}

fn durable() -> Result<bool, String> {
    let rt = Runtime::make();
    let (mut steady, started) = rt.session(STATEFUL, &ProgramOptions::new());
    started.result.map_err(message)?;
    let (mut hopping, _) = rt.session(STATEFUL, &ProgramOptions::new());
    let mut snapshot_bytes = 0;
    let mut ok = true;
    for n in 0..200 {
        let want = call(&mut steady, "push", &[json!(n)])?;
        let got = call(&mut hopping, "push", &[json!(n)])?;
        let bytes = to_bytes(&hopping.save().map_err(|e| e.to_string())?);
        snapshot_bytes += bytes.len();
        hopping = rt
            .restore_session(&from_bytes(&bytes).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        if want != got {
            eprintln!("durable: call {n} answered {got} after restoring, {want} without");
            ok = false;
        }
    }
    let (want, got) = (
        call(&mut steady, "total", &[])?,
        call(&mut hopping, "total", &[])?,
    );
    if want != got {
        eprintln!("durable: total {got} after restoring, {want} without");
        ok = false;
    }
    println!("gate snapshot.bytes={snapshot_bytes}");
    Ok(ok)
}

const INTERP: [(&str, &str, i64); 3] = [
    (
        "fib",
        "const fib = (n) => (n < 2 ? n : fib(n - 1) + fib(n - 2)); return fib(27)",
        196418,
    ),
    (
        "array callbacks",
        "const a = Array.from({ length: 300000 }, (_, i) => i); return a.map((x) => x * 2).filter((x) => x % 3 === 0).reduce((s, x) => s + x, 0)",
        29999700000,
    ),
    (
        "objects",
        "let s = 0; for (let i = 0; i < 600000; i++) { const p = { x: i, y: i + 1 }; s += p.x + p.y } return s",
        360000000000,
    ),
];

fn interp() -> Result<bool, String> {
    let rt = Runtime::make();
    let mut ok = true;
    for (name, code, want) in INTERP {
        match rt.execute(code).result {
            Ok(v) if v.to_json() == json!(want) => {}
            Ok(v) => {
                eprintln!("interp: {name} returned {}, expected {want}", v.to_json());
                ok = false;
            }
            Err(e) => return Err(format!("{name}: {}", e.message.to_string_lossy())),
        }
    }
    Ok(ok)
}

fn main() -> ExitCode {
    let gate = std::env::args().nth(1).unwrap_or_default();
    let result = match gate.as_str() {
        "zero-alloc" => zero_alloc(),
        "no-leak" => no_leak(),
        "durable" => durable(),
        "interp" => interp(),
        _ => Err(format!(
            "unknown gate {gate:?}: zero-alloc, no-leak, durable or interp"
        )),
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("{gate}: {e}");
            ExitCode::FAILURE
        }
    }
}
