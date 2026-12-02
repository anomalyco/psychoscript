//! What the collector must keep that the conformance cases do not reach.

use psychoscript::Runtime;

/// A closure only the heap holds swaps the value out of its cell while a cycle marks, so the cell no longer refers to
/// it when the collector gets there: the value it returned must survive anyway. Cycles overlap the swap reliably only
/// with `PSYCHOSCRIPT_GC_STRESS=1`. The padding closure keeps `x` off cell 0, which any zero on the stack keeps.
#[test]
fn a_value_swapped_out_of_a_cell_survives_the_cycle() {
    let code = r#"
        function make() {
          let pad = 0
          const g = () => pad
          let x = { v: g() }
          return (y) => {
            const old = x
            x = y
            return old
          }
        }
        const holder = { f: make() }
        let bad = 0
        for (let i = 1; i < 2000; i++) {
          const old = holder.f({ v: i })
          for (let j = 0; j < 300; j++) [j, { j }]
          if (old.v !== i - 1) bad++
        }
        return bad
    "#;
    let outcome = Runtime::make().execute(code);
    assert_eq!(outcome.json().unwrap(), serde_json::json!(0));
}

/// Map keys and property names made and dropped all the time: their atoms are freed and their ids reused, so the
/// atom table stays near what is live (about 2,000 keys) instead of growing by one per key ever used (about 200,000
/// here). The run stops for the host every round, where it reports its heap.
#[cfg(feature = "gc-stats")]
#[test]
fn atoms_of_dropped_keys_are_freed() {
    use std::sync::{Arc, Mutex};

    use psychoscript::{HostFunction, HostValue};

    let code = r#"
        const m = new Map()
        let n = 0
        for (let round = 0; round < 200; round++) {
          for (let j = 0; j < 500; j++, n++) {
            m.set("key" + n, n)
            if (n >= 1000) m.delete("key" + (n - 1000))
            const o = { [`dyn${n}`]: n }
            o[`dyn${n + 1}`] = n
            delete o[`dyn${n}`]
          }
          await tick()
        }
        let sum = 0
        for (const [k, v] of m) if (k === "key" + v) sum += 1
        return [m.size, sum, m.get("key" + (n - 1))]
    "#;
    let peak = Arc::new(Mutex::new(0u64));
    let seen = peak.clone();
    let rt = Runtime::make().globals(move |run| {
        let (run, seen) = (run.clone(), seen.clone());
        [(
            "tick",
            HostFunction::new_async(move |_, _| {
                let atoms = run.heap_stats().atoms;
                let mut p = seen.lock().unwrap();
                *p = (*p).max(atoms);
                async { Ok(HostValue::Undefined) }
            }),
        )]
    });
    let outcome = rt.execute(code);
    assert_eq!(
        outcome.json().unwrap(),
        serde_json::json!([1000, 1000, 99999])
    );
    let peak = *peak.lock().unwrap();
    assert!(peak > 0 && peak < 40_000, "{peak} atoms at most");
}

/// `JSON.stringify` keeps an object's keys while a replacer runs, and the replacer may delete the properties and
/// allocate enough for cycles to run: the keys still left to write, held by nothing but the walk, must keep their
/// atoms, or they would print under another key's name. Cycles overlap the walk reliably only with
/// `PSYCHOSCRIPT_GC_STRESS=1`.
#[test]
fn keys_only_json_stringify_holds_survive() {
    let code = r#"
        function churn() {
          const a = []
          for (let i = 0; i < 200; i++) a.push({ i })
          return a.length
        }
        let bad = 0
        for (let r = 0; r < 40; r++) {
          const o = {}
          for (let k = 0; k < 10; k++) o["p" + r + "_" + k] = k
          const first = "p" + r + "_0"
          const got = JSON.stringify(o, function (key, v) {
            churn()
            if (key === first) for (const k of Object.keys(this)) if (k !== first) delete this[k]
            return v === undefined ? "gone" : v
          })
          let want = '{"' + first + '":0'
          for (let k = 1; k < 10; k++) want += ',"p' + r + "_" + k + '":"gone"'
          if (got !== want + "}") bad++
        }
        return bad
    "#;
    let outcome = Runtime::make().execute(code);
    assert_eq!(outcome.json().unwrap(), serde_json::json!(0));
}

/// Accessor halves only an accessor holds: a getter and setter defined and replaced on a long-lived object while cycles
/// run (a write of a pair into an object already traced must reach the collector), and an accessor's pair copied by
/// `defineProperty` from a descriptor that is then dropped. Cycles overlap the writes reliably only with
/// `PSYCHOSCRIPT_GC_STRESS=1`.
#[test]
fn accessor_halves_survive_the_cycle() {
    let code = r#"
        const holder = { n: 0 }
        let bad = 0
        for (let i = 1; i < 1500; i++) {
          const v = { i }
          Object.defineProperty(holder, "x", { get() { return v }, set(w) { v.i = w }, configurable: true })
          const lit = { get y() { return [i] } }
          holder.lit = lit
          for (let j = 0; j < 200; j++) [j, { j }]
          holder.x = holder.x.i + 1
          if (holder.x.i !== i + 1 || holder.lit.y[0] !== i) bad++
        }
        return bad
    "#;
    let outcome = Runtime::make().execute(code);
    assert_eq!(outcome.json().unwrap(), serde_json::json!(0));
}

/// A transient spike of objects across multiple 256 KiB heap chunks is collected and its trailing chunks truncated at
/// the host stop, while live objects allocated before and after the spike stay intact.
#[cfg(feature = "gc-stats")]
#[test]
fn transient_spike_is_reclaimed_and_live_data_survives() {
    use std::sync::{Arc, Mutex};
    use std::task::{Poll, Waker};

    use psychoscript::{HostFunction, HostValue};

    let code = r#"
        const keep = { label: "before", items: [1, 2, 3] }
        function makeSpike(count) {
          const spike = []
          for (let i = 0; i < count; i++) spike.push({ i, pair: [i, i + 1] })
          return spike.length
        }
        // Create the gate promise before the spike so it sits in chunk 0; open() wakes it only after the spike dies,
        // leaving every trailing 256 KiB chunk FREE when await p stops for gc_idle().
        const p = gate()
        const n = makeSpike(25000)
        open()
        await p
        const after = []
        for (let i = 0; i < 200; i++) after.push({ i })
        await tick()
        return [keep.label, keep.items[2], n, after.length, after[199].i]
    "#;
    let counts = Arc::new(Mutex::new(Vec::<(u64, u64, u64)>::new()));
    let gate_state = Arc::new(Mutex::new((false, Option::<Waker>::None)));
    let seen = counts.clone();
    let rt = Runtime::make().globals(move |run| {
        let (run1, seen1, g1) = (run.clone(), seen.clone(), gate_state.clone());
        let g2 = gate_state.clone();
        let (run2, seen2) = (run.clone(), seen.clone());
        [
            (
                "gate",
                HostFunction::new_async(move |_, _| {
                    let (run, seen, g) = (run1.clone(), seen1.clone(), g1.clone());
                    async move {
                        // Stay pending until `open()` runs AND yield once after opening so the host stop runs
                        // `gc_idle` + `publish_stats` first.
                        let mut armed = false;
                        std::future::poll_fn(|cx| {
                            let mut st = g.lock().unwrap();
                            if !st.0 {
                                st.1 = Some(cx.waker().clone());
                                return Poll::Pending;
                            }
                            if !armed {
                                armed = true;
                                cx.waker().wake_by_ref();
                                return Poll::Pending;
                            }
                            Poll::Ready(())
                        })
                        .await;
                        let s = run.heap_stats();
                        seen.lock()
                            .unwrap()
                            .push((s.objects, s.heap_len, s.peak_objects));
                        Ok(HostValue::Undefined)
                    }
                }),
            ),
            (
                "open",
                HostFunction::new(move |_, _| {
                    let mut st = g2.lock().unwrap();
                    st.0 = true;
                    if let Some(w) = st.1.take() {
                        w.wake();
                    }
                    HostValue::Undefined
                }),
            ),
            (
                "tick",
                HostFunction::new_async(move |_, _| {
                    let (run, seen) = (run2.clone(), seen2.clone());
                    async move {
                        let mut yielded = false;
                        std::future::poll_fn(|cx| {
                            if yielded {
                                Poll::Ready(())
                            } else {
                                yielded = true;
                                cx.waker().wake_by_ref();
                                Poll::Pending
                            }
                        })
                        .await;
                        let s = run.heap_stats();
                        seen.lock()
                            .unwrap()
                            .push((s.objects, s.heap_len, s.peak_objects));
                        Ok(HostValue::Undefined)
                    }
                }),
            ),
        ]
    });
    let outcome = rt.execute(code);
    assert_eq!(
        outcome.json().unwrap(),
        serde_json::json!(["before", 3, 25000, 200, 199])
    );
    let seen = counts.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[0].2 >= 40_000,
        "expected spike peak >= 40_000 objects, saw {seen:?}"
    );
    // Under `PSYCHOSCRIPT_GC_STRESS=1`, `gc_idle` is disabled in favour of tiny allocation-paced steps.
    if std::env::var_os("PSYCHOSCRIPT_GC_STRESS").is_none_or(|v| v != "1") {
        assert!(
            seen[0].0 < 5_000 && seen[1].0 < 5_000,
            "expected spike live objects reclaimed, saw (objects, heap_len, peak) = {seen:?}"
        );
        // `heap_len` drops from >50_000 straight back below 5_000 only when `Heap::truncate_trailing` shrinks the arena.
        assert!(
            seen[0].1 < 5_000 && seen[1].1 < 5_000,
            "expected heap_len truncated after spike, saw (objects, heap_len, peak) = {seen:?}"
        );
    }
}
