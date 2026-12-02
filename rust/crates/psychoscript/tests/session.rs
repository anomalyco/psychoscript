use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use psychoscript::{
    Clock, DiagnosticKind, HostFunction, HostValue, Limits, Namespace, ProgramOptions, Resolved,
    Runtime, Session, Val,
};

#[test]
fn session_calls_stateful_exports_and_direct_host_functions_with_this() {
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let rt = Runtime::make().globals({
        let log = log.clone();
        move |_| {
            let log = log.clone();
            vec![
                (
                    "record",
                    HostValue::Function(HostFunction::direct(move |ctx, args| {
                        let msg = ctx.as_str(args.get(0)).unwrap_or("");
                        let n = args.get(1).as_f64().unwrap_or(0.0);
                        log.lock().unwrap().push(format!("{msg}:{n}"));
                        Ok(Val::num(n * 2.0))
                    })),
                ),
                (
                    "sumArray",
                    HostValue::Function(HostFunction::direct(|ctx, args| {
                        let mut sum = 0.0;
                        ctx.array_for_each(args.get(0), |v| {
                            if let Some(x) = v.as_f64() {
                                sum += x;
                            }
                        });
                        Ok(Val::num(sum))
                    })),
                ),
                (
                    "readThisAndMany",
                    HostValue::Function(HostFunction::direct(|ctx, args| {
                        let k_tag = ctx.key("tag");
                        let tag = ctx.obj_get_str(args.this(), k_tag).unwrap_or("none");
                        let mut sum = 0.0;
                        for i in 0..args.len() {
                            sum += args.get(i).as_f64().unwrap_or(0.0);
                        }
                        Ok(ctx.new_str(&format!("{tag}:{sum}")))
                    })),
                ),
            ]
        }
    });

    let mut sess = rt
        .session_with(
            r#"
            let count = 0;
            function click(delta) {
                count += delta;
                return count;
            }
            function render(label) {
                const doubled = record(label, count);
                return sumArray([doubled, 10, 20]);
            }
            function callMethod() {
                const host = { tag: "btn", fn: readThisAndMany };
                // 10 args exercises >8 args direct dispatch path too.
                return host.fn(1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
            }
            function readReceiver() {
                return this.value;
            }
            function triple(x) {
                return x * 3;
            }
            return { click, render, callMethod, readReceiver, triple };
            "#,
            &ProgramOptions::default(),
        )
        .expect("session init");

    let exports = sess.exports();
    assert!(sess.ctx().is_plain_object(exports));
    let click = sess.export_fn("click").expect("click export");
    let render = sess.export_fn("render").expect("render export");
    let call_method = sess.export_fn("callMethod").expect("callMethod export");
    let read_receiver = sess.export_fn("readReceiver").expect("readReceiver export");
    let k_triple = sess.key("triple");
    let triple_val = sess.ctx().obj_get(exports, k_triple).expect("triple val");
    sess.set_global("globalMultiplier", triple_val);
    let global_mul = sess.global_fn("globalMultiplier").expect("global fn");

    assert_eq!(
        sess.call_fn(click, &[Val::num(3.0)]).unwrap().as_f64(),
        Some(3.0)
    );
    assert_eq!(
        sess.call_fn(click, &[Val::num(4.0)]).unwrap().as_f64(),
        Some(7.0)
    );

    let label = sess.ctx().new_str("panel");
    let out = sess.call_fn(render, &[label]).unwrap();
    assert_eq!(out.as_f64(), Some(44.0));
    assert_eq!(*log.lock().unwrap(), vec!["panel:7".to_owned()]);

    let method_out = sess.call_fn(call_method, &[]).unwrap();
    assert_eq!(sess.ctx().as_str(method_out), Some("btn:55"));

    let receiver = {
        let mut ctx = sess.ctx();
        let k_val = ctx.key("value");
        ctx.new_object_with(&[(k_val, Val::num(99.0))])
    };
    assert_eq!(
        sess.call_fn_with_this(read_receiver, receiver, &[])
            .unwrap()
            .as_f64(),
        Some(99.0)
    );
    assert_eq!(
        sess.call_fn(global_mul, &[Val::num(6.0)]).unwrap().as_f64(),
        Some(18.0)
    );
    let global_fn_val = sess.global("globalMultiplier").expect("global val");
    assert_eq!(
        sess.call_val(global_fn_val, Val::UNDEFINED, &[Val::num(5.0)])
            .unwrap()
            .as_f64(),
        Some(15.0)
    );
}

#[test]
fn direct_host_function_inside_namespace_works_without_panicking() {
    let rt = Runtime::make().globals(|_| {
        vec![(
            "api",
            HostValue::Namespace(Namespace::new(
                |_| Ok(Vec::new()),
                |path| {
                    let name = path.last().and_then(|s| s.as_str()).unwrap_or("");
                    match name {
                        "add" => Resolved::Function(HostFunction::direct(|_ctx, args| {
                            let a = args.get(0).as_f64().unwrap_or(0.0);
                            let b = args.get(1).as_f64().unwrap_or(0.0);
                            Ok(Val::num(a + b))
                        })),
                        "fail" => Resolved::Function(HostFunction::direct(|ctx, _| {
                            Err(ctx.type_error("ns boom"))
                        })),
                        _ => Resolved::Function(HostFunction::direct(|_ctx, _| Ok(Val::UNDEFINED))),
                    }
                },
            )),
        )]
    });

    let mut sess = rt
        .session(
            r#"
            function run() {
                const sum = api.math.add(19, 23);
                let msg = "";
                try {
                    api.fail();
                } catch (e) {
                    msg = e.message;
                }
                return sum + ":" + msg;
            }
            return { run };
            "#,
        )
        .expect("session init");

    let run = sess.export_fn("run").unwrap();
    let out = sess.call_fn(run, &[]).unwrap();
    assert_eq!(sess.ctx().as_str(out), Some("42:ns boom"));
}

#[test]
fn pinned_callbacks_and_objects_survive_full_gc() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            let total = 0;
            function makeHandler(step) {
                return (x) => {
                    total += x * step;
                    return total;
                };
            }
            function churn() {
                let acc = 0;
                for (let i = 0; i < 5000; i++) {
                    const o = { a: i, b: "item-" + i };
                    acc += o.a;
                }
                return acc;
            }
            return { makeHandler, churn };
            "#,
        )
        .expect("session init");

    let make_handler = sess.export_fn("makeHandler").unwrap();
    let churn = sess.export_fn("churn").unwrap();
    let cb_val = sess.call_fn(make_handler, &[Val::num(10.0)]).unwrap();
    let cb = sess.pin_fn(cb_val).expect("pin closure");

    assert_eq!(
        sess.call_fn(cb, &[Val::num(2.0)]).unwrap().as_f64(),
        Some(20.0)
    );
    let _ = sess.call_fn(churn, &[]).unwrap();
    sess.collect_garbage();
    assert_eq!(
        sess.call_fn(cb, &[Val::num(5.0)]).unwrap().as_f64(),
        Some(70.0)
    );
}

#[test]
fn gc_write_barrier_protects_white_objects_pinned_or_globalized_mid_mark() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            function makeEphemeral(tag) {
                return { tag, nested: { payload: "alive-" + tag, n: 42 } };
            }
            function allocatePressure() {
                const keep = [];
                for (let i = 0; i < 6000; i++) {
                    keep.push({ i, text: "fill-" + i });
                }
                return keep.length;
            }
            function readGlobalPayload() {
                return midMarkGlobal.nested.payload;
            }
            return { makeEphemeral, allocatePressure, readGlobalPayload };
            "#,
        )
        .expect("session init");

    let make_ephemeral = sess.export_fn("makeEphemeral").unwrap();
    let allocate_pressure = sess.export_fn("allocatePressure").unwrap();
    let read_global_payload = sess.export_fn("readGlobalPayload").unwrap();

    // Ensure GC starts cleanly from Phase::Idle.
    sess.collect_garbage();

    // Create two unrooted objects while GC is idle (both start WHITE on next mark cycle).
    let tag_a = sess.ctx().new_str("pin");
    let tag_b = sess.ctx().new_str("global");
    let white_for_pin = sess.call_fn(make_ephemeral, &[tag_a]).unwrap();
    let white_for_global = sess.call_fn(make_ephemeral, &[tag_b]).unwrap();

    // Allocate >64K slots directly from Rust so heap crosses gc.trigger while still in Phase::Idle,
    // then run a single gc_step() to transition deterministically into Phase::Mark while both
    // unrooted objects are WHITE.
    {
        let mut ctx = sess.ctx();
        for _ in 0..75_000 {
            let _ = ctx.new_object(0);
        }
    }
    sess.gc_step();

    // Root both WHITE objects mid-mark via pin_val and set_global.
    let pinned_handle = sess.pin_val(white_for_pin);
    sess.set_global("midMarkGlobal", white_for_global);

    // Finish the mark/sweep cycle and allocate over any freed slots.
    sess.collect_garbage();
    let _ = sess.call_fn(allocate_pressure, &[]).unwrap();
    sess.collect_garbage();

    let k_nested = sess.key("nested");
    let k_payload = sess.key("payload");
    let k_n = sess.key("n");

    {
        let ctx = sess.ctx();
        let val = ctx.get_val(pinned_handle);
        let nested = ctx.obj_get(val, k_nested).expect("nested survived GC");
        assert_eq!(ctx.obj_get_str(nested, k_payload), Some("alive-pin"));
        assert_eq!(ctx.obj_get_f64(nested, k_n), Some(42.0));
    }

    let global_payload = sess.call_fn(read_global_payload, &[]).unwrap();
    assert_eq!(sess.ctx().as_str(global_payload), Some("alive-global"));
}

#[test]
fn call_direct_mid_mark_write_barrier_protects_white_argument_stored_in_black_container() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            let blackBox = null;
            function makeEphemeral() {
                return { inner: { secret: "survived-call-direct" } };
            }
            function allocBlackAndStore(v) {
                // Allocated during Phase::Mark => immediately BLACK; storing v into it relies on
                // call_direct having shaded v on entry!
                blackBox = { held: v };
            }
            function readSecret() {
                return blackBox.held.inner.secret;
            }
            return { makeEphemeral, allocBlackAndStore, readSecret };
            "#,
        )
        .expect("session init");

    let make_ephemeral = sess.export_fn("makeEphemeral").unwrap();
    let alloc_and_store = sess.export_fn("allocBlackAndStore").unwrap();
    let read_secret = sess.export_fn("readSecret").unwrap();

    sess.collect_garbage();
    let white_arg = sess.call_fn(make_ephemeral, &[]).unwrap();

    // Enter Phase::Mark while white_arg is unrooted (WHITE).
    {
        let mut ctx = sess.ctx();
        for _ in 0..75_000 {
            let _ = ctx.new_object(0);
        }
    }
    sess.gc_step();

    // Pass WHITE arg into JS via call_fn; JS stores it into a freshly allocated BLACK object.
    let _ = sess.call_fn(alloc_and_store, &[white_arg]).unwrap();

    // Sweep and churn heap.
    sess.collect_garbage();
    {
        let mut ctx = sess.ctx();
        for _ in 0..5_000 {
            let _ = ctx.new_object(0);
        }
    }
    sess.collect_garbage();

    let out = sess.call_fn(read_secret, &[]).unwrap();
    assert_eq!(sess.ctx().as_str(out), Some("survived-call-direct"));
}

#[test]
fn exports_stay_rooted_independently_of_user_pin_slot_zero() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            return {
                ping() { return "still-alive"; },
            };
            "#,
        )
        .expect("session init");

    // First user pin takes pinned slot 0; unpinning it must never affect Session::exports.
    let first_pin = sess.pin_val(Val::num(123.0));
    assert_eq!(first_pin.raw() as u32, 0);
    sess.unpin_val(first_pin);
    sess.collect_garbage();
    {
        let mut ctx = sess.ctx();
        for _ in 0..5_000 {
            let _ = ctx.new_object(0);
        }
    }
    sess.collect_garbage();

    let ping = sess.export_fn("ping").expect("exports still rooted");
    let out = sess.call_fn(ping, &[]).unwrap();
    assert_eq!(sess.ctx().as_str(out), Some("still-alive"));
}

#[test]
fn pin_handles_reject_aba_reuse_and_reuse_undefined_slots() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            function fnA() { return 1; }
            function fnB() { return 2; }
            return { fnA, fnB };
            "#,
        )
        .expect("session init");

    let k_fn_a = sess.key("fnA");
    let k_fn_b = sess.key("fnB");
    let exports = sess.exports();
    let fn_a_val = sess.ctx().obj_get(exports, k_fn_a).unwrap();
    let fn_b_val = sess.ctx().obj_get(exports, k_fn_b).unwrap();

    let h_a = sess.pin_fn(fn_a_val).unwrap();
    let slot_a = h_a.raw() as u32;
    let gen_a = (h_a.raw() >> 32) as u32;
    assert_eq!(gen_a, 1);
    sess.unpin_fn(h_a);

    // Next pin must reuse the same slot with an incremented generation.
    let h_b = sess.pin_fn(fn_b_val).unwrap();
    let slot_b = h_b.raw() as u32;
    let gen_b = (h_b.raw() >> 32) as u32;
    assert_eq!(slot_a, slot_b);
    assert_eq!(gen_b, gen_a + 1);

    // Stale handle h_a must read as undefined and fail to call (never invoking fnB!).
    assert!(sess.get_fn(h_a).is_undefined());
    assert!(sess.call_fn(h_a, &[]).is_err());

    // Unpinning stale h_a must NOT free h_b.
    sess.unpin_fn(h_a);
    assert_eq!(sess.call_fn(h_b, &[]).unwrap().as_f64(), Some(2.0));

    // Pinning and unpinning Val::UNDEFINED repeatedly must reuse the same slot without leaking.
    let first_undef = sess.pin_val(Val::UNDEFINED);
    let first_idx = first_undef.raw() as u32;
    sess.unpin_val(first_undef);
    for _ in 0..200 {
        let h = sess.pin_val(Val::UNDEFINED);
        assert_eq!(h.raw() as u32, first_idx);
        sess.unpin_val(h);
    }
}

#[test]
fn local_host_functions_are_reclaimed_by_gc_and_stale_vals_are_bounds_checked() {
    struct DropCounter(Rc<Cell<usize>>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            let current = null;
            function setHandler(fn) { current = fn; }
            function invoke(x) { return current(x); }
            return { setHandler, invoke };
            "#,
        )
        .expect("session init");

    let set_handler = sess.export_fn("setHandler").unwrap();
    let invoke = sess.export_fn("invoke").unwrap();
    let drops = Rc::new(Cell::new(0usize));
    let mut last_stale_fn = Val::UNDEFINED;

    for i in 0..32usize {
        let guard = DropCounter(drops.clone());
        let local_fn = sess.ctx().new_local_fn("handler", move |_ctx, args| {
            let _keep = &guard;
            let x = args.get(0).as_f64().unwrap_or(0.0);
            Ok(Val::num(x + i as f64))
        });
        last_stale_fn = local_fn;
        let _ = sess.call_fn(set_handler, &[local_fn]).unwrap();
        let out = sess.call_fn(invoke, &[Val::num(10.0)]).unwrap();
        assert_eq!(out.as_f64(), Some(10.0 + i as f64));
    }

    // Clear the final reference and collect garbage; all 32 local closures must be dropped
    // and trailing heap chunks truncated.
    let _ = sess.call_fn(set_handler, &[Val::NULL]).unwrap();
    let stale_obj = sess.ctx().new_object(1);
    sess.collect_garbage();
    assert_eq!(drops.get(), 32);

    // Accessing swept / truncated stale Vals via HostCtx must return None/false cleanly, never panic!
    let k_x = sess.key("x");
    {
        let mut ctx = sess.ctx();
        assert!(!ctx.is_fn(last_stale_fn));
        assert!(!ctx.is_object(stale_obj));
        assert!(!ctx.is_plain_object(stale_obj));
        assert!(!ctx.is_array(stale_obj));
        assert!(!ctx.is_bytes(stale_obj));
        assert!(!ctx.obj_is_frozen(stale_obj));
        assert_eq!(ctx.obj_id(stale_obj), None);
        assert!(ctx.obj_get(stale_obj, k_x).is_none());
        assert!(!ctx.obj_for_each(stale_obj, |_, _| {}));
        assert!(!ctx.array_for_each(stale_obj, |_| {}));
        assert_eq!(ctx.array_len(stale_obj), None);
        assert!(ctx.array_get(stale_obj, 0).is_none());
        assert_eq!(ctx.as_bytes(stale_obj), None);
        assert_eq!(ctx.pin_fn(last_stale_fn), None);
        ctx.obj_set(stale_obj, k_x, Val::num(1.0));
        ctx.array_push(stale_obj, Val::num(1.0));
    }
    assert!(sess.call_val(last_stale_fn, Val::UNDEFINED, &[]).is_err());
}

#[test]
fn pinned_keys_vs_dynamic_unrooted_keys() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            function readKey(obj, name) { return obj[name]; }
            return { readKey };
            "#,
        )
        .expect("session init");

    let read_key = sess.export_fn("readKey").unwrap();
    let fixed_k = sess.key("fixedProp");

    // Warm up and measure baseline memory.
    sess.collect_garbage();
    let baseline = sess.memory_bytes();

    // Create many transient objects using dynamic unrooted keys via obj_set_str.
    for round in 0..4 {
        {
            let mut ctx = sess.ctx();
            for i in 0..500 {
                let obj = ctx.new_object(2);
                ctx.obj_set_str(
                    obj,
                    &format!("dynamic_ephemeral_key_{round}_{i}_payload_padding"),
                    Val::num(i as f64),
                );
                ctx.obj_set_str(
                    obj,
                    &format!("other_dynamic_key_{round}_{i}"),
                    Val::bool(true),
                );
            }
        }
        sess.collect_garbage();
    }

    let after_dynamic = sess.memory_bytes();
    // Dynamic keys were not permanently rooted in host_atoms, so heap stays close to baseline.
    assert!(
        after_dynamic < baseline + 64 * 1024,
        "dynamic keys leaked memory: baseline={baseline}, after={after_dynamic}"
    );

    // Pinned key still works cleanly after repeated full GCs.
    let obj = {
        let mut ctx = sess.ctx();
        ctx.new_object_with(&[(fixed_k, Val::num(777.0))])
    };
    let name_val = sess.ctx().new_str("fixedProp");
    assert_eq!(
        sess.call_fn(read_key, &[obj, name_val]).unwrap().as_f64(),
        Some(777.0)
    );
    assert_eq!(sess.ctx().key_name(fixed_k), "fixedProp");
}

#[test]
fn host_ctx_inspects_dense_and_sparse_arrays_and_sliced_bytes_and_object_invariants() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            function makeDenseWithHole() {
                const a = [1, , 3];
                return a;
            }
            function makeSparseWithAccessor() {
                const a = [10, 20];
                a[10000005] = 30;
                Object.defineProperty(a, "extra", {
                    get() { return 999; },
                    enumerable: true,
                    configurable: true,
                });
                return a;
            }
            function makeFrozen() {
                return Object.freeze({ x: 1, y: "hi" });
            }
            function makeWithAccessorAndSymbol() {
                const o = { a: 1, [Symbol.toStringTag]: "Custom" };
                Object.defineProperty(o, "acc", {
                    get() { return 123; },
                    enumerable: true,
                    configurable: true,
                });
                return o;
            }
            function objectKeys(o) {
                return Object.keys(o).join(",");
            }
            function makeByteViews() {
                const ab = new ArrayBuffer(12);
                const full = new Uint8Array(ab);
                for (let i = 0; i < 12; i++) full[i] = i + 1;
                const sub = full.subarray(3, 7);
                const offsetView = new Uint8Array(ab, 4, 4);
                const i32 = new Int32Array(ab, 0, 2);
                return { ab, sub, offsetView, i32 };
            }
            function echoBytes(u8) {
                const out = new Uint8Array(u8.length);
                for (let i = 0; i < u8.length; i++) out[i] = u8[i] ^ 0xFF;
                return out;
            }
            return {
                makeDenseWithHole,
                makeSparseWithAccessor,
                makeFrozen,
                makeWithAccessorAndSymbol,
                objectKeys,
                makeByteViews,
                echoBytes,
            };
            "#,
        )
        .expect("session init");

    let make_dense = sess.export_fn("makeDenseWithHole").unwrap();
    let make_sparse = sess.export_fn("makeSparseWithAccessor").unwrap();
    let make_frozen = sess.export_fn("makeFrozen").unwrap();
    let make_acc_sym = sess.export_fn("makeWithAccessorAndSymbol").unwrap();
    let object_keys = sess.export_fn("objectKeys").unwrap();
    let make_byte_views = sess.export_fn("makeByteViews").unwrap();
    let echo_bytes = sess.export_fn("echoBytes").unwrap();

    // Dense array with hole
    let dense = sess.call_fn(make_dense, &[]).unwrap();
    {
        let ctx = sess.ctx();
        assert!(ctx.is_array(dense));
        assert_eq!(ctx.type_name(dense), "array");
        assert_eq!(ctx.array_len(dense), Some(3));
        assert_eq!(ctx.array_get(dense, 0).and_then(Val::as_i64), Some(1));
        assert!(ctx.array_get(dense, 1).unwrap().is_undefined());
        assert_eq!(ctx.array_get(dense, 2).and_then(Val::as_i64), Some(3));
        assert!(ctx.array_get(dense, 3).is_none());

        let mut seen = Vec::new();
        assert!(ctx.array_for_each(dense, |v| seen.push(v.as_i64())));
        assert_eq!(seen, vec![Some(1), None, Some(3)]);
    }

    // Sparse array with an accessor at 10_000_004: must NOT leak internal Kind::Accessor!
    let sparse = sess.call_fn(make_sparse, &[]).unwrap();
    {
        let ctx = sess.ctx();
        assert!(ctx.is_array(sparse));
        assert_eq!(ctx.array_len(sparse), Some(10_000_006));
        assert_eq!(ctx.array_get(sparse, 0).and_then(Val::as_i64), Some(10));
        assert_eq!(ctx.array_get(sparse, 1).and_then(Val::as_i64), Some(20));
        assert!(ctx.array_get(sparse, 500_000).unwrap().is_undefined());
        assert!(ctx.array_get(sparse, 10_000_004).unwrap().is_undefined());
        assert_eq!(
            ctx.array_get(sparse, 10_000_005).and_then(Val::as_i64),
            Some(30)
        );
        assert!(ctx.array_get(sparse, 10_000_006).is_none());

        let mut seen = Vec::new();
        assert!(ctx.array_for_each(sparse, |v| {
            // None of the yielded items may be an internal accessor object.
            assert!(!v.is_obj_ref());
            seen.push(v.as_i64());
        }));
        assert_eq!(seen, vec![Some(10), Some(20), Some(30)]);
    }

    // Pushing to sparse array extends length cleanly.
    sess.ctx().array_push(sparse, Val::num(40.0));
    assert_eq!(sess.ctx().array_len(sparse), Some(10_000_007));
    assert_eq!(
        sess.ctx()
            .array_get(sparse, 10_000_006)
            .and_then(Val::as_i64),
        Some(40)
    );

    // Bytes views: subarray, byteOffset, ArrayBuffer, Int32Array, and type_name
    let views = sess.call_fn(make_byte_views, &[]).unwrap();
    let k_ab = sess.key("ab");
    let k_sub = sess.key("sub");
    let k_off = sess.key("offsetView");
    let k_i32 = sess.key("i32");
    {
        let ctx = sess.ctx();
        let ab = ctx.obj_get(views, k_ab).unwrap();
        let sub = ctx.obj_get(views, k_sub).unwrap();
        let off = ctx.obj_get(views, k_off).unwrap();
        let i32_v = ctx.obj_get(views, k_i32).unwrap();

        assert_eq!(ctx.type_name(ab), "ArrayBuffer");
        assert_eq!(
            ctx.as_bytes(ab),
            Some(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12][..])
        );
        assert_eq!(ctx.type_name(sub), "Uint8Array");
        assert_eq!(ctx.as_bytes(sub), Some(&[4, 5, 6, 7][..]));
        assert_eq!(ctx.as_bytes(off), Some(&[5, 6, 7, 8][..]));
        assert_eq!(ctx.type_name(i32_v), "Int32Array");
        assert_eq!(ctx.as_bytes(i32_v), Some(&[1, 2, 3, 4, 5, 6, 7, 8][..]));
    }

    let input_bytes = sess.ctx().new_bytes(&[0x00, 0x0F, 0xAA, 0xFF]);
    assert!(sess.ctx().is_bytes(input_bytes));
    assert_eq!(sess.ctx().type_name(input_bytes), "Uint8Array");
    assert_eq!(
        sess.ctx().as_bytes(input_bytes),
        Some(&[0x00, 0x0F, 0xAA, 0xFF][..])
    );
    let echoed = sess.call_fn(echo_bytes, &[input_bytes]).unwrap();
    assert_eq!(
        sess.ctx().as_bytes(echoed),
        Some(&[0xFF, 0xF0, 0x55, 0x00][..])
    );

    // Frozen object must refuse obj_set mutations cleanly.
    let frozen = sess.call_fn(make_frozen, &[]).unwrap();
    let k_x = sess.key("x");
    let k_z = sess.key("z");
    sess.ctx().obj_set(frozen, k_x, Val::num(999.0));
    sess.ctx().obj_set(frozen, k_z, Val::num(123.0));
    {
        let ctx = sess.ctx();
        assert!(ctx.is_object(frozen));
        assert!(ctx.is_plain_object(frozen));
        assert!(ctx.obj_is_frozen(frozen));
        assert!(ctx.obj_id(frozen).is_some());
        assert!(!ctx.is_fn(frozen));
        assert_eq!(ctx.obj_get_f64(frozen, k_x), Some(1.0));
        assert!(ctx.obj_get(frozen, k_z).is_none());

        let mut pairs = Vec::new();
        assert!(ctx.obj_for_each(frozen, |k, v| {
            pairs.push((k.to_owned(), v.as_i64(), ctx.to_string_lossy(v)));
        }));
        assert_eq!(
            pairs,
            vec![
                ("x".to_owned(), Some(1), None),
                ("y".to_owned(), None, Some("hi".to_owned())),
            ]
        );

        let mut keys = Vec::new();
        assert!(ctx.obj_for_each_key(frozen, |k, name, _| {
            if name == "x" {
                // "x" was rooted above via sess.key("x"), so obj_for_each_key yields Some(Key).
                let k = k.expect("rooted key x");
                assert_eq!(ctx.key_name(k), "x");
            } else {
                // "y" was never rooted via ctx.key(...), so no unrooted Key escapes.
                assert_eq!(k, None);
            }
            keys.push(name.to_owned());
        }));
        assert_eq!(keys, vec!["x".to_owned(), "y".to_owned()]);
    }

    // Symbol keys (like Symbol.toStringTag) must be skipped by obj_for_each/obj_for_each_key,
    // and overwriting a configurable accessor via obj_set resets flags to a normal data property.
    let sym_obj = sess.call_fn(make_acc_sym, &[]).unwrap();
    let k_acc = sess.key("acc");
    {
        let ctx = sess.ctx();
        let mut names = Vec::new();
        assert!(ctx.obj_for_each(sym_obj, |k, _| names.push(k.to_owned())));
        assert_eq!(names, vec!["a".to_owned()]);
        assert!(ctx.obj_get(sym_obj, k_acc).is_none());
    }
    sess.ctx().obj_set(sym_obj, k_acc, Val::num(555.0));
    assert_eq!(sess.ctx().obj_get_f64(sym_obj, k_acc), Some(555.0));

    // Duplicate keys in new_object_with must deduplicate (last wins) so Object.keys has no dupes.
    let k_a = sess.key("a");
    let k_b = sess.key("b");
    let dedup_obj = sess.ctx().new_object_with(&[
        (k_a, Val::num(1.0)),
        (k_b, Val::num(2.0)),
        (k_a, Val::num(3.0)),
    ]);
    assert_eq!(sess.ctx().obj_get_f64(dedup_obj, k_a), Some(3.0));
    let keys_str = sess.call_fn(object_keys, &[dedup_obj]).unwrap();
    assert_eq!(sess.ctx().as_str(keys_str), Some("a,b"));

    // Val predicates & strict integer conversions
    assert!(Val::UNDEFINED.is_nullish());
    assert!(Val::NULL.is_nullish());
    assert!(Val::bool(true).is_bool());
    assert_eq!(Val::bool(true).as_bool(), Some(true));
    assert!(Val::num(42.0).is_num());
    assert_eq!(Val::num(42.0).as_i64(), Some(42));
    assert_eq!(Val::num(42.5).as_i64(), None);
    assert_eq!(Val::num(42.0).as_u32(), Some(42));
    assert_eq!(Val::num(-5.0).as_u32(), None);
    assert_eq!(Val::num(f64::NAN).as_u32(), None);
    assert_eq!(Val::num(f64::INFINITY).as_u32(), None);
    assert_eq!(Val::num(1.5).as_u32(), None);
    assert_eq!(Val::num(-5.0).as_i32(), Some(-5));
    assert_eq!(Val::num(f64::NAN).as_i32(), None);
    assert_eq!(Val::num(1e20).as_i32(), None);
    let s = sess.ctx().new_str("hello");
    assert!(s.is_str());
    assert!(frozen.is_obj_ref());
}

#[test]
fn direct_host_errors_and_reentrant_call_fn_val_and_recursion_limit() {
    let rt = Runtime::make().globals(|_| {
        vec![
            (
                "boom",
                HostValue::Function(HostFunction::direct(|ctx, _| {
                    Err(ctx.type_error("bad direct arg"))
                })),
            ),
            (
                "callBack",
                HostValue::Function(HostFunction::direct(|ctx, args| {
                    let f = args.get(0);
                    let arg = args.get(1);
                    ctx.call_fn_val(f, Val::UNDEFINED, &[arg])
                })),
            ),
        ]
    });

    let mut sess = rt
        .session(
            r#"
            function catchBoom() {
                try {
                    boom();
                    return "ok";
                } catch (e) {
                    return e.message;
                }
            }
            function roundTrip(x) {
                return callBack((v) => v * 7, x);
            }
            function mutualRecurse() {
                function ping(n) {
                    return callBack(ping, n + 1);
                }
                try {
                    ping(0);
                    return "no error";
                } catch (e) {
                    return e.name + ":" + e.message;
                }
            }
            return { catchBoom, roundTrip, mutualRecurse };
            "#,
        )
        .expect("session init");

    let catch_boom = sess.export_fn("catchBoom").unwrap();
    let round_trip = sess.export_fn("roundTrip").unwrap();
    let mutual_recurse = sess.export_fn("mutualRecurse").unwrap();

    let out = sess.call_fn(catch_boom, &[]).unwrap();
    assert_eq!(sess.ctx().as_str(out), Some("bad direct arg"));

    let rt_out = sess.call_fn(round_trip, &[Val::num(6.0)]).unwrap();
    assert_eq!(rt_out.as_f64(), Some(42.0));

    let rec_out = sess.call_fn(mutual_recurse, &[]).unwrap();
    let ctx = sess.ctx();
    let rec_msg = ctx.as_str(rec_out).unwrap_or("");
    assert!(
        rec_msg.contains("RangeError") && rec_msg.contains("Maximum call stack size exceeded"),
        "expected RangeError stack overflow, got: {rec_msg}"
    );
}

#[test]
fn drain_jobs_supports_300_awaits_budgeted_draining_and_fatal_loop_cutoff() {
    let rt = Runtime::make().limits(Limits {
        clock: Clock::Wall,
        ..Limits::default()
    });
    let mut sess = rt
        .session(
            r#"
            let total = 0;
            async function awaitMany() {
                let sum = 0;
                for (let i = 0; i < 300; i++) {
                    sum += await i;
                }
                total = sum;
            }
            function getTotal() {
                return total;
            }
            function startInfiniteMicrotasks() {
                function loop() {
                    Promise.resolve().then(loop);
                }
                loop();
            }
            return { awaitMany, getTotal, startInfiniteMicrotasks };
            "#,
        )
        .expect("session init");

    let await_many = sess.export_fn("awaitMany").unwrap();
    let get_total = sess.export_fn("getTotal").unwrap();
    let start_loop = sess.export_fn("startInfiniteMicrotasks").unwrap();

    // Budgeted draining is non-destructive: drain 10 jobs, verify more remain, then finish all 300 awaits!
    let _ = sess.call_fn(await_many, &[]).unwrap();
    assert!(sess.has_pending_jobs());
    assert!(sess.drain_jobs_budget(10).expect("partial drain"));
    assert!(sess.has_pending_jobs());
    sess.drain_jobs().expect("finish 300 awaits");
    assert!(!sess.has_pending_jobs());
    // sum(0..300) = 299 * 300 / 2 = 44850
    assert_eq!(
        sess.call_fn(get_total, &[]).unwrap().as_f64(),
        Some(44_850.0)
    );

    // Infinite microtask loop trips drain_jobs() cap; arm_slice trips fatal SliceExceeded and clears jobs.
    let _ = sess.call_fn(start_loop, &[]).unwrap();
    let cap_err = sess.drain_jobs().expect_err("must cap infinite microtasks");
    assert_eq!(cap_err.kind, DiagnosticKind::SliceExceeded);
    assert!(sess.has_pending_jobs());

    sess.arm_slice(20);
    let fatal_err = sess
        .drain_jobs_budget(usize::MAX)
        .expect_err("slice must cut off runaway microtasks");
    sess.disarm_slice();
    assert_eq!(fatal_err.kind, DiagnosticKind::SliceExceeded);
    assert!(!sess.has_pending_jobs());
}

#[test]
fn take_unhandled_rejections_never_executes_user_to_string_or_getters() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            function triggerRejections() {
                Promise.reject(new TypeError("invalid input"));
                Promise.reject("plain rejection");
                Promise.reject({ toString() { while (true) {} } });
                Promise.reject({
                    [Symbol.toPrimitive]() { while (true) {} },
                    get message() { while (true) {} }
                });
            }
            return { triggerRejections };
            "#,
        )
        .expect("session init");

    let trigger = sess.export_fn("triggerRejections").unwrap();
    let _ = sess.call_fn(trigger, &[]).unwrap();
    sess.drain_jobs().expect("drain rejections");

    let started = Instant::now();
    let rejections = sess.take_unhandled_rejections();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "take_unhandled_rejections took too long"
    );
    assert_eq!(rejections.len(), 4);
    assert_eq!(rejections[0], "TypeError: invalid input");
    assert_eq!(rejections[1], "plain rejection");
    assert_eq!(rejections[2], "[object]");
    assert_eq!(rejections[3], "[object]");
    assert!(sess.take_unhandled_rejections().is_empty());
}

#[test]
fn session_start_enforces_thread_cpu_timeout_and_rejects_incomplete_init() {
    let rt_cpu = Runtime::make().limits(Limits {
        clock: Clock::ThreadCpu,
        timeout_ms: Some(40),
        ..Limits::default()
    });
    let outcome = match rt_cpu.session("while (true) {}") {
        Ok(_) => panic!("infinite loop under ThreadCpu must time out"),
        Err(err) => err,
    };
    let diag = outcome.result.expect_err("expected TimeoutExceeded");
    assert_eq!(diag.kind, DiagnosticKind::TimeoutExceeded);

    // Top-level init that awaits an unresolved promise never completes -> rejected cleanly.
    let rt_pending = Runtime::make();
    let pending_outcome = match rt_pending.session("await new Promise(() => {});") {
        Ok(_) => panic!("incomplete top-level init must fail"),
        Err(err) => err,
    };
    assert!(pending_outcome.result.is_err());
}

#[test]
fn arm_and_disarm_slice_recovers_from_infinite_loops() {
    let rt = Runtime::make().limits(Limits {
        clock: Clock::Wall,
        ..Limits::default()
    });
    let mut sess = rt
        .session(
            r#"
            function spin() {
                while (true) {}
            }
            async function asyncSpin() {
                while (true) {}
            }
            function add(a, b) {
                return a + b;
            }
            return { spin, asyncSpin, add };
            "#,
        )
        .expect("session init");

    let spin = sess.export_fn("spin").unwrap();
    let async_spin = sess.export_fn("asyncSpin").unwrap();
    let add = sess.export_fn("add").unwrap();

    // Sync infinite loop hits SliceExceeded and recovers.
    sess.arm_slice(20);
    let err = sess.call_fn(spin, &[]).expect_err("spin must time out");
    sess.disarm_slice();
    assert_eq!(err.kind, DiagnosticKind::SliceExceeded);

    // After disarm_slice, normal calls work cleanly.
    assert_eq!(
        sess.call_fn(add, &[Val::num(2.0), Val::num(3.0)])
            .unwrap()
            .as_f64(),
        Some(5.0)
    );

    // Async infinite loop also unwinds cleanly (freeing its coroutine) and recovers.
    sess.arm_slice(20);
    let err = sess
        .call_fn(async_spin, &[])
        .expect_err("asyncSpin must time out");
    sess.disarm_slice();
    assert_eq!(err.kind, DiagnosticKind::SliceExceeded);

    sess.arm_slice(200);
    let sum = sess
        .call_fn(add, &[Val::num(10.0), Val::num(25.0)])
        .unwrap();
    sess.disarm_slice();
    assert_eq!(sum.as_f64(), Some(35.0));
}

#[test]
fn collect_garbage_mid_mark_collects_newly_unpinned_objects() {
    struct DropGuard(Rc<Cell<usize>>);
    impl Drop for DropGuard {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    let rt = Runtime::make();
    let mut sess = rt.session("return {};").expect("session init");

    sess.collect_garbage();
    let drops = Rc::new(Cell::new(0usize));
    let guard = DropGuard(drops.clone());
    let local_fn = sess.ctx().new_local_fn("ephemeral", move |_, _| {
        let _keep = &guard;
        Ok(Val::UNDEFINED)
    });
    let h = sess.pin_val(local_fn);
    assert_eq!(drops.get(), 0);

    // Cross GC trigger and enter Phase::Mark while h is still pinned (so local_fn is marked live
    // in the in-progress cycle).
    {
        let mut ctx = sess.ctx();
        for _ in 0..75_000 {
            let _ = ctx.new_object(0);
        }
    }
    sess.gc_step();
    assert_eq!(drops.get(), 0);

    // Unpin h mid-mark, then call collect_garbage() ONCE. It must finish the in-progress cycle
    // and run a fresh full cycle so the newly unpinned closure is actually swept and dropped!
    sess.unpin_val(h);
    sess.collect_garbage();
    assert_eq!(
        drops.get(),
        1,
        "expected unpinned mid-mark closure to be actually swept and dropped"
    );
}

#[test]
fn single_call_fn_with_many_transient_allocations_runs_incremental_gc_without_oom() {
    let rt = Runtime::make().limits(Limits {
        max_heap_bytes: Some(8 * 1024 * 1024),
        ..Limits::default()
    });
    let mut sess = rt
        .session(
            r#"
            function allocateTransient() {
                let sum = 0;
                for (let i = 0; i < 260000; i++) {
                    const tmp = { x: i, y: i + 1 };
                    sum += tmp.x & 1;
                }
                return sum;
            }
            return { allocateTransient };
            "#,
        )
        .expect("session init");

    let alloc_fn = sess.export_fn("allocateTransient").unwrap();
    let out = sess
        .call_fn(alloc_fn, &[])
        .expect("incremental GC must prevent OOM on 260k transient objects");
    assert_eq!(out.as_f64(), Some(130_000.0));
}

#[test]
fn per_session_user_data_and_nested_session_drop_safety() {
    #[derive(Clone)]
    struct AppState {
        hits: Rc<Cell<u32>>,
    }

    let rt = Runtime::make().globals(|_| {
        vec![(
            "bump",
            HostValue::Function(HostFunction::direct(|ctx, _| {
                let next = ctx
                    .with_user_data::<AppState, u32>(|s| {
                        let v = s.hits.get() + 1;
                        s.hits.set(v);
                        v
                    })
                    .unwrap_or(0);
                Ok(Val::num(next as f64))
            })),
        )]
    });

    let mut outer = rt
        .session("return { go: () => bump() };")
        .expect("outer session");
    let state = AppState {
        hits: Rc::new(Cell::new(0)),
    };
    outer.set_user_data(state.clone());

    let go = outer.export_fn("go").unwrap();
    assert_eq!(outer.call_fn(go, &[]).unwrap().as_f64(), Some(1.0));
    assert_eq!(outer.call_fn(go, &[]).unwrap().as_f64(), Some(2.0));
    assert_eq!(outer.get_user_data::<AppState>().unwrap().hits.get(), 2);

    outer.with_user_data_mut::<AppState, _>(|s| s.hits.set(10));
    assert_eq!(outer.call_fn(go, &[]).unwrap().as_f64(), Some(11.0));

    // Store a nested Session inside user_data to ensure dropping outer does not re-entrantly
    // borrow SESSION_STORES while removing the outer store.
    struct NestedSession(#[allow(dead_code)] Session);
    let inner = rt.session("return {};").expect("inner session");
    outer.set_user_data(NestedSession(inner));
    drop(outer);
}

#[test]
fn direct_callback_reentering_js_cannot_bypass_arm_slice() {
    let rt = Runtime::make()
        .limits(Limits {
            clock: Clock::Wall,
            ..Limits::default()
        })
        .globals(|_| {
            vec![(
                "callBack",
                HostValue::Function(HostFunction::direct(|ctx, args| {
                    ctx.call_fn_val(args.get(0), Val::UNDEFINED, &[])
                })),
            )]
        });

    let mut sess = rt
        .session(
            r#"
            function spinViaDirect() {
                for (;;) {
                    callBack(() => {
                        let x = 0;
                        for (let i = 0; i < 500; i++) x += i;
                        return x;
                    });
                }
            }
            return { spinViaDirect };
            "#,
        )
        .expect("session init");

    let spin = sess.export_fn("spinViaDirect").unwrap();
    sess.arm_slice(25);
    let err = sess
        .call_fn(spin, &[])
        .expect_err("direct re-entry must still trip arm_slice");
    sess.disarm_slice();
    assert_eq!(err.kind, DiagnosticKind::SliceExceeded);
}

#[test]
fn obj_set_preserves_existing_data_property_descriptor_flags() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            function makeObj() {
                const o = {};
                Object.defineProperty(o, "hidden", {
                    value: 1,
                    writable: true,
                    enumerable: false,
                    configurable: false,
                });
                return o;
            }
            function inspect(o) {
                const d = Object.getOwnPropertyDescriptor(o, "hidden");
                return [d.value, d.writable, d.enumerable, d.configurable].join(":");
            }
            return { makeObj, inspect };
            "#,
        )
        .expect("session init");

    let make_obj = sess.export_fn("makeObj").unwrap();
    let inspect = sess.export_fn("inspect").unwrap();

    let obj = sess.call_fn(make_obj, &[]).unwrap();
    let k_hidden = sess.key("hidden");
    sess.ctx().obj_set(obj, k_hidden, Val::num(42.0));

    let out = sess.call_fn(inspect, &[obj]).unwrap();
    assert_eq!(sess.ctx().as_str(out), Some("42:true:false:false"));
}

#[test]
fn writing_stale_post_gc_val_sanitizes_to_undefined_without_panicking() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            function inspectProp(o, arg) {
                return typeof o.stale + ":" + typeof arg;
            }
            return { inspectProp };
            "#,
        )
        .expect("session init");

    let inspect_prop = sess.export_fn("inspectProp").unwrap();

    // Allocate an unrooted object and sweep + truncate trailing heap chunks so its Id is OOB.
    let stale_obj = sess.ctx().new_object(1);
    sess.collect_garbage();

    let holder = sess.ctx().new_object(1);
    let k_stale = sess.key("stale");
    sess.ctx().obj_set(holder, k_stale, stale_obj);

    let out = sess.call_fn(inspect_prop, &[holder, stale_obj]).unwrap();
    assert_eq!(sess.ctx().as_str(out), Some("undefined:undefined"));
}

#[test]
fn cross_session_handles_are_rejected_for_read_call_and_unpin() {
    let rt = Runtime::make();
    let mut sess_a = rt
        .session("function a() { return 111; } return { a, val: { x: 1 } };")
        .expect("session a");
    let mut sess_b = rt
        .session("function b() { return 222; } return { b, val: { x: 2 } };")
        .expect("session b");

    let fn_a = sess_a.export_fn("a").unwrap();
    let fn_b = sess_b.export_fn("b").unwrap();

    let k_val_a = sess_a.key("val");
    let k_val_b = sess_b.key("val");
    let exp_a = sess_a.exports();
    let exp_b = sess_b.exports();
    let v_a = sess_a.ctx().obj_get(exp_a, k_val_a).unwrap();
    let v_b = sess_b.ctx().obj_get(exp_b, k_val_b).unwrap();
    let h_a = sess_a.pin_val(v_a);
    let h_b = sess_b.pin_val(v_b);

    // Handle from Session A must NEVER read, call, or unpin Session B's matching slot.
    assert!(sess_b.get_fn(fn_a).is_undefined());
    assert!(sess_b.get_val(h_a).is_undefined());
    assert!(sess_b.call_fn(fn_a, &[]).is_err());
    sess_b.unpin_fn(fn_a);
    sess_b.unpin_val(h_a);

    // Session B's own handles remain completely intact!
    assert_eq!(sess_b.call_fn(fn_b, &[]).unwrap().as_f64(), Some(222.0));
    let k_x_b = sess_b.key("x");
    let b_val = sess_b.get_val(h_b);
    assert_eq!(sess_b.ctx().obj_get_f64(b_val, k_x_b), Some(2.0));
}

#[test]
fn std_bigint_prototype_stays_rooted_after_replacing_bigint_global() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            function touchBigInt() {
                return BigInt(1).toString();
            }
            function formatLiteral() {
                return (12345678901234567890n).toString();
            }
            return { touchBigInt, formatLiteral };
            "#,
        )
        .expect("session init");

    let touch = sess.export_fn("touchBigInt").unwrap();
    let format_lit = sess.export_fn("formatLiteral").unwrap();

    let s1 = sess.call_fn(touch, &[]).unwrap();
    assert_eq!(sess.ctx().as_str(s1), Some("1"));

    // Overwrite BigInt global and force full GC + churn; std.bigint must remain rooted!
    sess.set_global("BigInt", Val::UNDEFINED);
    sess.collect_garbage();
    {
        let mut ctx = sess.ctx();
        for _ in 0..5_000 {
            let _ = ctx.new_object(0);
        }
    }
    sess.collect_garbage();

    let s2 = sess.call_fn(format_lit, &[]).unwrap();
    assert_eq!(sess.ctx().as_str(s2), Some("12345678901234567890"));
}

#[test]
fn array_from_async_and_iter_close_run_cleanly_under_session_and_gc_stress() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            let out = null;
            async function run() {
                let closed = 0;
                const iter = {
                    i: 0,
                    [Symbol.iterator]() { return this; },
                    next() {
                        if (this.i++ < 5) {
                            return { value: Promise.reject("stop-" + this.i), done: false };
                        }
                        return { value: undefined, done: true };
                    },
                    return() {
                        closed += 1;
                        // Allocate inside iter_close to exercise GC under stress!
                        for (let j = 0; j < 200; j++) {
                            const o = { j, s: "close-" + j };
                            if (o.j < 0) break;
                        }
                        return { value: undefined, done: true };
                    },
                };
                try {
                    await Array.fromAsync(iter);
                    out = "unexpected-ok";
                } catch (e) {
                    out = e + ":closed=" + closed;
                }
            }
            function getOut() { return out; }
            return { run, getOut };
            "#,
        )
        .expect("session init");

    let run_fn = sess.export_fn("run").unwrap();
    let get_out = sess.export_fn("getOut").unwrap();

    let _ = sess.call_fn(run_fn, &[]).unwrap();
    sess.drain_jobs().expect("drain Array.fromAsync");
    let out = sess.call_fn(get_out, &[]).unwrap();
    assert_eq!(sess.ctx().as_str(out), Some("stop-1:closed=1"));
}

#[test]
fn stale_raw_val_during_phase_sweep_is_sanitized_to_undefined() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            function makeEphemeral() {
                return { tag: "doomed-in-sweep" };
            }
            return { makeEphemeral };
            "#,
        )
        .expect("session init");

    let make_ephemeral = sess.export_fn("makeEphemeral").unwrap();
    sess.collect_garbage();

    // Allocate many unrooted objects so sweeping takes multiple incremental gc_step() calls,
    // and keep a raw unpinned Val to the last doomed object (high heap id, near end of sweep range).
    {
        let mut ctx = sess.ctx();
        for _ in 0..80_000 {
            let _ = ctx.new_object(0);
        }
    }
    let doomed_obj = sess.call_fn(make_ephemeral, &[]).unwrap();
    let doomed_str = sess.ctx().new_str("doomed-sweep-string");

    // Advance incremental GC steps until Mark finishes and Phase::Sweep begins (works under both
    // normal mode and PSYCHOSCRIPT_GC_STRESS=1). Once Phase::Sweep starts, live_obj rejects the
    // doomed WHITE slot even before the sweep cursor reaches it.
    let mut entered_sweep = false;
    for _ in 0..500 {
        sess.gc_step();
        if !sess.ctx().is_object(doomed_obj) {
            entered_sweep = true;
            break;
        }
    }
    assert!(
        entered_sweep,
        "GC must reject doomed WHITE object upon entering Phase::Sweep"
    );

    // Even if we're mid-Sweep before doomed_obj's slot is reached, sanitize_val / pin_val / live_obj
    // must treat the unswept WHITE slot as dead (undefined) rather than pinning a doomed id!
    let pinned_obj = sess.pin_val(doomed_obj);
    let pinned_str = sess.pin_val(doomed_str);
    assert!(sess.get_val(pinned_obj).is_undefined());
    assert!(sess.get_val(pinned_str).is_undefined());
    assert!(!sess.ctx().is_object(doomed_obj));
    assert_eq!(sess.ctx().as_str(doomed_str), None);

    // Finish sweep cleanly; pinned handles stay safely undefined.
    sess.collect_garbage();
    assert!(sess.get_val(pinned_obj).is_undefined());
    assert!(sess.get_val(pinned_str).is_undefined());
}

#[test]
fn standalone_execute_runs_have_distinct_handle_session_ids() {
    let saved = Arc::new(Mutex::new(None::<psychoscript::ValHandle>));
    let rt = Runtime::make().globals({
        let saved = saved.clone();
        move |_| {
            let saved = saved.clone();
            vec![(
                "pinOrRead",
                HostValue::Function(HostFunction::direct(move |ctx, args| {
                    let mut guard = saved.lock().unwrap();
                    if let Some(prev_handle) = *guard {
                        // Must reject handle created in an earlier Runtime::execute VM!
                        let v = ctx.get_val(prev_handle);
                        return Ok(Val::bool(v.is_undefined()));
                    }
                    let h = ctx.pin_val(args.get(0));
                    *guard = Some(h);
                    Ok(Val::bool(true))
                })),
            )]
        }
    });

    let r1 = rt.execute("return pinOrRead({ a: 1 });").result.unwrap();
    assert_eq!(r1, psychoscript::Data::Bool(true));

    // In a second standalone execute() VM, reading the handle from run 1 must return undefined.
    let r2 = rt.execute("return pinOrRead({ a: 2 });").result.unwrap();
    assert_eq!(r2, psychoscript::Data::Bool(true));
}
