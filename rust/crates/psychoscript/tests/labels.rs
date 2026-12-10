//! Value labels (Rust only, the `labels` feature, `Runtime::labels`): propagation, the control-flow hook, and
//! snapshots.
#![cfg(feature = "labels")]
#![expect(clippy::unwrap_used, reason = "tests")]

use std::sync::{Arc, Mutex};

use psychoscript::{
    Decision, DecisionKind, Failure, HostFunction, HostValue, Label, Labels, Runtime,
};

type Seen = Arc<Mutex<Vec<(DecisionKind, Vec<String>, Option<(u32, u32)>)>>>;
type Sunk = Arc<Mutex<Vec<HostValue>>>;

fn labels(names: &[&str]) -> Labels {
    Labels::new(names.iter().copied())
}

/// A runtime whose `secret(name)` returns the text `name` labeled `secret:name`, `pending(name)` an empty string
/// labeled `pending:name`, `known(name, value)` the value labeled `from:name`, and `sink(x)` keeps what it got. The hook
/// records each decision and refuses those on a label in `refuse`.
fn runtime(refuse: &'static [&'static str]) -> (Runtime, Seen, Sunk) {
    let seen: Seen = Arc::default();
    let sunk: Sunk = Arc::default();
    let (s, k) = (seen.clone(), sunk.clone());
    let rt = Runtime::make()
        .labels(move |d: &Decision<'_>| {
            let names: Vec<String> = d.labels.iter().map(|l| l.as_str().to_owned()).collect();
            s.lock().unwrap().push((d.kind, names.clone(), d.location));
            if std::env::var_os("LABELS_DEBUG").is_some() {
                eprintln!(
                    "decision {:?} {:?} {:?} {:?}",
                    d.kind, names, d.location, d.detail
                );
            }
            if names
                .iter()
                .any(|n| refuse.iter().any(|r| n.starts_with(r)))
            {
                return Err(Failure::new(
                    "LabelCut",
                    format!("{:?} on {}", d.kind, names.join(",")),
                ));
            }
            Ok(())
        })
        .globals(move |_| {
            let k = k.clone();
            [
                (
                    "secret",
                    HostValue::from(HostFunction::new(|args, _| {
                        let name = args[0].as_str().unwrap_or("").to_owned();
                        HostValue::from(name.clone()).labeled(labels(&[&format!("secret:{name}")]))
                    })),
                ),
                (
                    "pending",
                    HostValue::from(HostFunction::new(|args, _| {
                        let name = args[0].as_str().unwrap_or("").to_owned();
                        HostValue::from("").labeled(labels(&[&format!("pending:{name}")]))
                    })),
                ),
                (
                    "known",
                    HostValue::from(HostFunction::new(|args, _| {
                        let name = args[0].as_str().unwrap_or("").to_owned();
                        args.get(1)
                            .cloned()
                            .unwrap_or_default()
                            .labeled(labels(&[&format!("from:{name}")]))
                    })),
                ),
                (
                    "sink",
                    HostValue::from(HostFunction::new(move |args, _| {
                        k.lock()
                            .unwrap()
                            .push(args.into_iter().next().unwrap_or_default());
                        HostValue::Undefined
                    })),
                ),
            ]
        });
    (rt, seen, sunk)
}

fn names(l: &Labels) -> Vec<&str> {
    l.iter().map(Label::as_str).collect()
}

#[test]
fn concat_and_templates_carry_labels() {
    let (rt, seen, sunk) = runtime(&[]);
    let out = rt.execute(
        r#"
        const k = secret("a")
        sink("x" + k)
        sink(`pre-${k}-post`)
        sink(`${k}`)
        sink(k + 1)
        sink("plain")
        "#,
    );
    assert!(out.result.is_ok(), "{:?}", out.result);
    let sunk = sunk.lock().unwrap();
    assert_eq!(names(&sunk[0].all_labels()), ["secret:a"]);
    assert_eq!(sunk[0].unlabeled().as_str(), Some("xa"));
    assert_eq!(sunk[1].unlabeled().as_str(), Some("pre-a-post"));
    assert_eq!(names(&sunk[1].all_labels()), ["secret:a"]);
    assert_eq!(names(&sunk[2].all_labels()), ["secret:a"]);
    assert_eq!(sunk[3].unlabeled().as_str(), Some("a1"));
    assert!(sunk[4].all_labels().is_empty());
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn branches_ask_the_hook() {
    let (rt, seen, _) = runtime(&["pending:"]);
    let out = rt.execute(
        r#"
        const p = pending("bucket.arn")
        let n = 0
        try { if (p) n = 1 } catch (e) { n = String(e.message) }
        return n
        "#,
    );
    let v = out.json().unwrap();
    assert_eq!(v, serde_json::json!("Branch on pending:bucket.arn"));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, DecisionKind::Branch);
    assert_eq!(seen[0].2, Some((4, 15)));
}

/// Runs `code` and returns what `sink` got: each value's text as JSON (labels off) and its labels, with the hook's
/// decisions (kind and labels).
/// What `sink` got (each value as JSON, labels off, and its labels), the decisions, and the run's result.
type Sinks = (
    Vec<(serde_json::Value, Vec<String>)>,
    Vec<(DecisionKind, Vec<String>)>,
    Result<serde_json::Value, String>,
);

fn sinks(refuse: &'static [&'static str], code: &str) -> Sinks {
    let (rt, seen, sunk) = runtime(refuse);
    let out = rt.execute(code);
    let result = out
        .json()
        .map_err(|d| format!("{:?}: {}", d.kind, d.message));
    let sunk = sunk
        .lock()
        .unwrap()
        .iter()
        .map(|v| {
            let labels = v
                .all_labels()
                .iter()
                .map(|l| l.as_str().to_owned())
                .collect();
            let plain = v.clone().declassify(|_| true);
            (plain.to_json().unwrap_or(serde_json::Value::Null), labels)
        })
        .collect();
    let seen = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(k, l, _)| (*k, l.clone()))
        .collect();
    (sunk, seen, result)
}

fn one(code: &str) -> (serde_json::Value, Vec<String>) {
    let (sunk, seen, result) = sinks(&[], code);
    assert!(result.is_ok(), "{result:?}");
    assert!(seen.is_empty(), "unexpected decisions {seen:?}");
    assert_eq!(sunk.len(), 1, "{sunk:?}");
    sunk.into_iter().next().unwrap()
}

use serde_json::json;

#[test]
fn arithmetic_and_comparisons_are_labeled() {
    assert_eq!(
        one(r#"sink(known("n", 2) * 3 + 1)"#),
        (json!(7), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 2) > 1)"#),
        (json!(true), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 2) === 2)"#),
        (json!(true), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 2) !== known("m", 2))"#),
        (json!(false), vec!["from:m".to_owned(), "from:n".to_owned()])
    );
    assert_eq!(
        one(r#"const x = known("n", 5); let y = x; y++; sink(y)"#),
        (json!(6), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(-known("n", 5))"#),
        (json!(-5), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(!known("n", 0))"#),
        (json!(true), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(typeof known("n", 0))"#),
        (json!("number"), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 6) % 4)"#),
        (json!(2), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 6) | 1)"#),
        (json!(7), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", "a") == "a")"#),
        (json!(true), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("n", 2) ** 3)"#),
        (json!(8), vec!["from:n".to_owned()])
    );
}

#[test]
fn members_carry_the_labels_of_what_they_are_read_through() {
    assert_eq!(
        one(r#"sink(known("r", { a: { b: 1 } }).a.b)"#),
        (json!(1), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("r", "abc").length)"#),
        (json!(3), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("r", [1, 2]).length)"#),
        (json!(2), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("r", [1, 2])[1])"#),
        (json!(2), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"const r = known("r", { a: 1 }); sink(r["a"])"#),
        (json!(1), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("r", { a: 1 }).missing)"#),
        (json!(null), vec!["from:r".to_owned()])
    );
}

#[test]
fn json_and_conversions_carry_labels() {
    assert_eq!(
        one(r#"sink(JSON.stringify({ x: secret("a"), y: 1 }))"#),
        (json!("{\"x\":\"a\",\"y\":1}"), vec!["secret:a".to_owned()])
    );
    assert_eq!(
        one(r#"sink(JSON.parse(known("j", '{"a":[1,2]}')).a[1])"#),
        (json!(2), vec!["from:j".to_owned()])
    );
    assert_eq!(
        one(r#"sink(String(known("n", 5)))"#),
        (json!("5"), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(Number(known("n", "5")))"#),
        (json!(5), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(parseInt(known("n", "42px")))"#),
        (json!(42), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(Math.max(known("n", 5), 9))"#),
        (json!(9), vec!["from:n".to_owned()])
    );
    assert_eq!(
        one(r#"sink(JSON.stringify([1, [secret("b")]]))"#),
        (json!("[1,[\"b\"]]"), vec!["secret:b".to_owned()])
    );
}

#[test]
fn string_methods_carry_labels() {
    assert_eq!(
        one(r#"sink(secret("abc").toUpperCase())"#),
        (json!("ABC"), vec!["secret:abc".to_owned()])
    );
    assert_eq!(
        one(r#"sink(secret("abc").slice(1))"#),
        (json!("bc"), vec!["secret:abc".to_owned()])
    );
    assert_eq!(
        one(r#"sink(secret("a,b").split(",")[1])"#),
        (json!("b"), vec!["secret:a,b".to_owned()])
    );
    assert_eq!(
        one(r#"sink(secret("abc").startsWith("a"))"#),
        (json!(true), vec!["secret:abc".to_owned()])
    );
    assert_eq!(
        one(r#"sink("xabc".includes(secret("abc")))"#),
        (json!(true), vec!["secret:abc".to_owned()])
    );
    assert_eq!(
        one(r#"sink(secret("abc").replace("b", "B"))"#),
        (json!("aBc"), vec!["secret:abc".to_owned()])
    );
    assert_eq!(
        one(r#"sink(secret("abc").padStart(5, "-"))"#),
        (json!("--abc"), vec!["secret:abc".to_owned()])
    );
}

#[test]
fn arrays_spread_and_destructuring_carry_labels() {
    assert_eq!(
        one(r#"sink([secret("a"), "b"].join("-"))"#),
        (json!("a-b"), vec!["secret:a".to_owned()])
    );
    assert_eq!(
        one(r#"sink([1, secret("a")].includes("a"))"#),
        (json!(true), vec!["secret:a".to_owned()])
    );
    assert_eq!(
        one(r#"sink([1, secret("a")].indexOf("a"))"#),
        (json!(1), vec!["secret:a".to_owned()])
    );
    assert_eq!(
        one(r#"sink({ ...known("r", { a: 1 }) }.a)"#),
        (json!(1), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"const { a } = known("r", { a: 1 }); sink(a)"#),
        (json!(1), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"const [x, y] = known("r", [1, 2]); sink(y)"#),
        (json!(2), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"const { a, ...rest } = known("r", { a: 1, b: 2 }); sink(rest.b)"#),
        (json!(2), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(known("r", [3, 4]).slice(1)[0])"#),
        (json!(4), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"sink(Object.keys(known("r", { a: 1, b: 2 })).length)"#),
        (json!(2), vec!["from:r".to_owned()])
    );
    assert_eq!(
        one(r#"const a = [1]; a.push(secret("x")); sink(a[1])"#),
        (json!("x"), vec!["secret:x".to_owned()])
    );
}

#[test]
fn a_host_function_gets_labels_wherever_they_are() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"sink({ a: secret("a"), list: [pending("p"), 1], n: 2 })"#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert!(seen.is_empty());
    assert_eq!(sunk[0].0, json!({ "a": "a", "list": ["", 1], "n": 2 }));
    assert_eq!(sunk[0].1, ["pending:p", "secret:a"]);
}

#[test]
fn control_flow_on_labeled_values_asks_the_hook() {
    let cases: &[(&str, DecisionKind)] = &[
        ("if (k) {}", DecisionKind::Branch),
        ("k ? 1 : 2", DecisionKind::Branch),
        ("k && 1", DecisionKind::Logical),
        ("k || 1", DecisionKind::Logical),
        ("k ?? 1", DecisionKind::Nullish),
        ("k?.length", DecisionKind::Nullish),
        ("while (k) { break }", DecisionKind::Branch),
        ("for (; k;) { break }", DecisionKind::Branch),
        ("do {} while (k)", DecisionKind::Branch),
        ("switch (k) { case 'a': break }", DecisionKind::Branch),
        ("if (k === 'a') {}", DecisionKind::Branch),
        ("if (k.length > 1) {}", DecisionKind::Branch),
        ("for (const c of k) {}", DecisionKind::Iterate),
        (
            "for (const c in known('o', { a: 1 })) {}",
            DecisionKind::Iterate,
        ),
        ("const o = {}; o[k] = 1", DecisionKind::Key),
        ("const o = {}; o[k]", DecisionKind::Key),
        ("new Map().get(k)", DecisionKind::MapKey),
        ("new Set().add(k)", DecisionKind::MapKey),
        ("known('f', 1); (k ? 1 : 2)", DecisionKind::Branch),
        ("throw k", DecisionKind::Throw),
        ("[k, 'b'].sort()", DecisionKind::Sort),
        (
            "[1, 2].sort((a, b) => known('n', a - b))",
            DecisionKind::Sort,
        ),
        (
            "const o = known('o', {}); o.f = (x) => x; o.f(1)",
            DecisionKind::Callee,
        ),
        ("[...known('l', [1, 2])]", DecisionKind::Iterate),
        (
            "const [a, ...rest] = known('l', [1, 2, 3])",
            DecisionKind::Iterate,
        ),
        ("const o = {}; delete o[k]", DecisionKind::Key),
        ("({ [k]: 1 })", DecisionKind::Key),
        (
            "for (const [a, b] of known('m', [[1, 2]])) {}",
            DecisionKind::Iterate,
        ),
        ("Math.max(...known('l', [1, 2]))", DecisionKind::Iterate),
        ("known('a', [1, 2]).map(x => x)", DecisionKind::Iterate),
        (
            "for (let i = 0; i < k.length; i++) {}",
            DecisionKind::Branch,
        ),
        (
            "const f = (a = 1) => a; f(known('u', undefined))",
            DecisionKind::Nullish,
        ),
    ];
    for (code, kind) in cases {
        let program = format!(
            "const k = secret('a'); try {{ {code} }} catch (e) {{ return String(e.message) }}"
        );
        let (_, seen, result) = sinks(&["secret:", "from:"], &program);
        assert!(!seen.is_empty(), "{code}: no decision, {result:?}");
        assert_eq!(seen[0].0, *kind, "{code}: {seen:?}");
        let message = result.unwrap();
        assert!(
            message.as_str().unwrap().contains(&format!("{kind:?}")),
            "{code}: {message}"
        );
    }
}

#[test]
fn an_allowed_decision_goes_on_with_the_value() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"
        const k = known("n", 3)
        let n = 0
        if (k > 2) n += 1
        for (const x of known("l", [1, 2])) n += x
        sink(n)
        return k ? "yes" : "no"
        "#,
    );
    assert_eq!(result.unwrap(), json!("yes"));
    assert_eq!(sunk[0].0, json!(4));
    let kinds: Vec<DecisionKind> = seen.iter().map(|s| s.0).collect();
    assert_eq!(
        kinds,
        [
            DecisionKind::Branch,
            DecisionKind::Iterate,
            DecisionKind::Branch
        ]
    );
}

#[test]
fn an_uncaught_refusal_fails_the_run_with_its_kind() {
    let (rt, _, _) = runtime(&["pending:"]);
    let out = rt.execute("const p = pending('x')\nif (p) {}\nreturn 1");
    let e = out.result.unwrap_err();
    assert_eq!(e.kind.name(), "LabelCut");
    assert!(
        e.message.to_string().contains("Branch on pending:x"),
        "{}",
        e.message
    );
}

#[test]
fn a_builtin_without_label_semantics_asks_the_hook() {
    let (_, seen, result) = sinks(&[], r#"sink(Object.assign({}, known("r", { a: 1 })))"#);
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(seen[0].0, DecisionKind::Builtin);
    let (_, seen, _) = sinks(&[], r#"console.log({ a: secret("x") })"#);
    assert_eq!(seen[0].0, DecisionKind::Builtin);
}

#[test]
fn a_runtime_without_labels_refuses_a_labeled_host_value() {
    let rt = Runtime::make().globals(|_| {
        [(
            "secret",
            HostValue::from(HostFunction::new(|_, _| {
                HostValue::from("x").labeled(labels(&["secret"]))
            })),
        )]
    });
    let out = rt.execute("return secret()");
    let e = out.result.unwrap_err();
    assert!(e.message.to_string().contains("labels"), "{}", e.message);
}

#[test]
fn the_result_crosses_without_labels_once_allowed() {
    let (rt, seen, _) = runtime(&[]);
    let out = rt.execute(r#"return { a: secret("x") }"#);
    assert_eq!(out.json().unwrap(), json!({ "a": "x" }));
    assert_eq!(seen.lock().unwrap()[0].0, DecisionKind::Result);
    let (rt, _, _) = runtime(&["secret:"]);
    let out = rt.execute(r#"return { a: secret("x") }"#);
    assert_eq!(out.result.unwrap_err().kind.name(), "LabelCut");
}

/// `tick()`: an idempotent asynchronous call, pending until `open`, then 1.
#[derive(Clone, Default)]
struct Tick(Arc<Mutex<(bool, usize, Option<std::task::Waker>)>>);

impl Tick {
    fn function(&self) -> HostValue {
        let t = self.clone();
        HostValue::from(
            HostFunction::new_async(move |_, _| {
                let t = t.clone();
                t.0.lock().unwrap().1 += 1;
                std::future::poll_fn(move |cx| {
                    let mut s = t.0.lock().unwrap();
                    if s.0 {
                        return std::task::Poll::Ready(Ok(HostValue::from(1.0)));
                    }
                    s.2 = Some(cx.waker().clone());
                    std::task::Poll::Pending
                })
            })
            .idempotent(),
        )
    }

    fn calls(&self) -> usize {
        self.0.lock().unwrap().1
    }

    fn open(&self) {
        let mut s = self.0.lock().unwrap();
        s.0 = true;
        if let Some(w) = s.2.take() {
            w.wake();
        }
    }
}

fn suspending_runtime(tick: &Tick, sunk: &Sunk, seen: &Seen) -> Runtime {
    let (s, k, tick) = (seen.clone(), sunk.clone(), tick.clone());
    Runtime::make()
        .labels(move |d: &Decision<'_>| {
            let names: Vec<String> = d.labels.iter().map(|l| l.as_str().to_owned()).collect();
            s.lock().unwrap().push((d.kind, names, d.location));
            Ok(())
        })
        .globals(move |_| {
            let k = k.clone();
            [
                (
                    "secret",
                    HostValue::from(HostFunction::new(|args, _| {
                        let name = args[0].as_str().unwrap_or("").to_owned();
                        HostValue::from(name.clone()).labeled(labels(&[&format!("secret:{name}")]))
                    })),
                ),
                (
                    "sink",
                    HostValue::from(HostFunction::new(move |args, _| {
                        k.lock()
                            .unwrap()
                            .push(args.into_iter().next().unwrap_or_default());
                        HostValue::Undefined
                    })),
                ),
                ("tick", tick.function()),
            ]
        })
}

#[test]
fn labels_survive_a_suspend_and_resume_from_bytes() {
    let code = r#"
        const s = secret("a")
        const t = `x-${s}`
        const o = { s, list: [s, 2] }
        const n = await tick()
        sink(t)
        sink(o)
        sink(o.list[0] + n)
        if (s) sink("branched")
        return 1
    "#;
    let tick = Tick::default();
    let (sunk, seen): (Sunk, Seen) = Default::default();
    let rt = suspending_runtime(&tick, &sunk, &seen);
    let program = rt.program(code, &psychoscript::ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = std::thread::scope(|scope| {
        let t = tick.clone();
        let h = scope.spawn(move || {
            while t.calls() == 0 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            loop {
                match suspender.suspend(None) {
                    Err(e) if !e.running.is_empty() => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                    r => return r,
                }
            }
        });
        let outcome = program.run_resumable().unwrap();
        h.join().unwrap().unwrap();
        outcome
    });
    let psychoscript::RunOutcome::Suspended(s) = outcome else {
        panic!("expected a suspended run");
    };
    assert!(sunk.lock().unwrap().is_empty());
    let bytes = psychoscript::to_bytes(&s.state);
    // A runtime without labels can't resume a state that has them.
    let plain = Runtime::make().globals(move |_| {
        [
            ("secret", HostValue::Undefined),
            ("sink", HostValue::Undefined),
            ("tick", HostValue::Undefined),
        ]
    });
    assert!(plain.resume_bytes(&bytes).is_err());
    tick.open();
    let fresh = suspending_runtime(&tick, &sunk, &seen);
    let out = match fresh.resume_bytes(&bytes).unwrap().run_resumable().unwrap() {
        psychoscript::RunOutcome::Done(o) => o,
        psychoscript::RunOutcome::Suspended(_) => panic!("expected an ended run"),
    };
    assert_eq!(out.json().unwrap(), json!(1));
    let sunk = sunk.lock().unwrap();
    assert_eq!(sunk[0].unlabeled().as_str(), Some("x-a"));
    assert_eq!(names(&sunk[0].all_labels()), ["secret:a"]);
    assert_eq!(names(&sunk[1].all_labels()), ["secret:a"]);
    assert_eq!(sunk[2].unlabeled().as_str(), Some("a1"));
    assert_eq!(names(&sunk[2].all_labels()), ["secret:a"]);
    assert_eq!(sunk[3].as_str(), Some("branched"));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.last().unwrap().0, DecisionKind::Branch);
    assert_eq!(seen.last().unwrap().2, Some((9, 9)));
}

#[test]
fn an_allowed_spread_labels_each_element() {
    let (sunk, seen, result) = sinks(
        &[],
        r#"sink([0, ...known("r", [1, 2])][2]); sink(Math.max(...known("r", [1, 5])))"#,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(sunk[0], (json!(2), vec!["from:r".to_owned()]));
    assert_eq!(sunk[1], (json!(5), vec!["from:r".to_owned()]));
    assert!(
        seen.iter().all(|s| s.0 == DecisionKind::Iterate),
        "{seen:?}"
    );
}

#[test]
fn a_decision_in_a_named_module_names_it() {
    type Sites = Arc<Mutex<Vec<(Option<String>, Option<(u32, u32)>)>>>;
    let sites: Sites = Arc::default();
    let s = sites.clone();
    let rt = Runtime::make()
        .labels(move |d: &Decision<'_>| {
            s.lock()
                .unwrap()
                .push((d.module.map(str::to_owned), d.location));
            Ok(())
        })
        .globals(|_| {
            [
                (
                    "known",
                    HostFunction::new(|_, _| HostValue::from(1.0).labeled(labels(&["from:m"]))),
                ),
                (
                    "load",
                    HostFunction::direct(|ctx, _| ctx.eval_module("\n  if (known()) {}", "lib.js")),
                ),
            ]
        });
    let out = rt.execute("load()\nif (known()) {}");
    assert!(out.result.is_ok(), "{:?}", out.result);
    assert_eq!(
        *sites.lock().unwrap(),
        [
            (Some("lib.js".to_owned()), Some((2, 3))),
            (None, Some((2, 1)))
        ]
    );
}

#[test]
fn a_direct_function_reads_a_labeled_value_as_the_value() {
    let rt = Runtime::make()
        .labels(|_: &Decision<'_>| Ok(()))
        .globals(|_| {
            [
                (
                    "known",
                    HostFunction::new(|args, _| {
                        args.into_iter()
                            .next()
                            .unwrap_or_default()
                            .labeled(labels(&["from:k"]))
                    }),
                ),
                (
                    "look",
                    HostFunction::direct(|ctx, args| {
                        let (s, o, a) = (args.get(0), args.get(1), args.get(2));
                        let text = ctx.text(s).map(|t| t.into_owned()).unwrap_or_default();
                        let member = ctx.get(o, "x")?;
                        let element = ctx.get_index(a, 1)?;
                        let mut own = Vec::new();
                        ctx.for_each_own(o, |_, v| {
                            own.push(v);
                            Ok(())
                        })?;
                        let keys = ctx.keys(o).len();
                        let labeled = |v| ctx.labels(v).is_some();
                        let described = format!(
                            "{text} {} {} {} {keys} {} {}",
                            labeled(member),
                            labeled(element),
                            ctx.is_array(a),
                            own.iter().all(|v| labeled(*v)),
                            labeled(ctx.unlabel(s)),
                        );
                        Ok(ctx.string(&described))
                    }),
                ),
            ]
        });
    let out = rt.execute(r#"return look(known("text"), known({ x: 1, y: 2 }), known([1, 2]))"#);
    assert_eq!(
        out.json().unwrap(),
        serde_json::json!("text true true true 2 true false")
    );
}

#[test]
fn built_ins_take_their_label_classes_with_the_runs_first_labeled_value() {
    // Until a labeled value exists the built-ins run as with labels off; after it, the same built-in labels its
    // result, and so does one that was running when the first labeled value was made (`map` here).
    assert_eq!(
        one(r#""a".toUpperCase(); sink(secret("b").toUpperCase())"#),
        (json!("B"), vec!["secret:b".to_owned()])
    );
    assert_eq!(
        one(r#"sink([1, 2].map((x) => secret("a") + x).join("-"))"#),
        (json!("a1-a2"), vec!["secret:a".to_owned()])
    );
}
