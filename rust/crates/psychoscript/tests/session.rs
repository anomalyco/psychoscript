use std::sync::{Arc, Mutex};

use psychoscript::{HostFunction, HostValue, Runtime, Val};

#[test]
fn session_calls_stateful_exports_and_direct_host_functions() {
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
            ]
        }
    });

    let mut sess = rt
        .session(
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
            return { click, render };
            "#,
        )
        .expect("session init");

    let click = sess.export_fn("click").expect("click export");
    let render = sess.export_fn("render").expect("render export");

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
    let cb = sess.ctx().pin_fn(cb_val).expect("pin closure");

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
fn host_ctx_builds_and_reads_objects_with_preinterned_keys() {
    let rt = Runtime::make();
    let mut sess = rt
        .session(
            r#"
            function bump(items) {
                return items.map(it => ({ id: it.id, score: it.score + 10, label: it.name }));
            }
            return { bump };
            "#,
        )
        .expect("session init");

    let bump = sess.export_fn("bump").unwrap();
    let k_id = sess.key("id");
    let k_name = sess.key("name");
    let k_score = sess.key("score");
    let k_label = sess.key("label");

    let input = {
        let mut ctx = sess.ctx();
        let arr = ctx.new_array(2);
        for (id, name, score) in [(1, "alpha", 5.0), (2, "beta", 12.0)] {
            let name_val = ctx.new_str(name);
            let obj = ctx.new_object_with(&[
                (k_id, Val::num(id as f64)),
                (k_name, name_val),
                (k_score, Val::num(score)),
            ]);
            ctx.array_push(arr, obj);
        }
        arr
    };

    let out = sess.call_fn(bump, &[input]).unwrap();
    let ctx = sess.ctx();
    assert_eq!(ctx.array_len(out), Some(2));
    let first = ctx.array_get(out, 0).unwrap();
    assert_eq!(ctx.obj_get_f64(first, k_id), Some(1.0));
    assert_eq!(ctx.obj_get_f64(first, k_score), Some(15.0));
    assert_eq!(ctx.obj_get_str(first, k_label), Some("alpha"));
}

#[test]
fn direct_host_function_errors_propagate_to_js_try_catch() {
    let rt = Runtime::make().globals(|_| {
        vec![(
            "boom",
            HostValue::Function(HostFunction::direct(|ctx, _| {
                Err(ctx.type_error("bad direct arg"))
            })),
        )]
    });
    let mut sess = rt
        .session(
            r#"
            function run() {
                try {
                    boom();
                    return "ok";
                } catch (e) {
                    return e.message;
                }
            }
            return { run };
            "#,
        )
        .expect("session init");
    let run = sess.export_fn("run").unwrap();
    let out = sess.call_fn(run, &[]).unwrap();
    assert_eq!(sess.ctx().as_str(out), Some("bad direct arg"));
}
