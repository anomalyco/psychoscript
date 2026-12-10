//! Value labels (Rust only, `Runtime::labels`): propagation, the control-flow hook, and snapshots.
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
                        k.lock().unwrap().push(args.into_iter().next().unwrap_or_default());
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
