//! Host-items objects (\`HostCtx::host_items\`): keys an object and its prototypes lack are the host's, so a host can
//! give keyed and indexed access to its collections (\`items["name"]\`, \`items[0]\`) without a \`Proxy\`.

#![cfg(feature = "compiler")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use psychoscript::{
    CompiledModule, Extension, HostCtx, HostFunction, HostItemsHooks, HostValue, ProgramOptions,
    Run, RunOutcome, Runtime, Val, from_bytes, to_bytes,
};
use serde_json::json;

/// \`make(proto)\`: a host-items object over the host's map of names, read and written by key; a missing name reads as
/// undefined. Writes are recorded.
fn runtime(writes: Arc<Mutex<Vec<String>>>) -> Runtime {
    Runtime::make().globals(move |_| {
        let writes = writes.clone();
        let get = HostFunction::direct(|ctx, args| {
            let key = ctx
                .text(args.get(0))
                .map(|k| k.into_owned())
                .unwrap_or_default();
            Ok(match key.as_str() {
                "Cube" => ctx.string("the cube"),
                "stack" => ctx.string("the stack"),
                "0" => ctx.string("first"),
                "-1" => ctx.string("last"),
                _ => Val::undefined(),
            })
        });
        let set = HostFunction::direct(move |ctx, args| {
            let key = ctx
                .text(args.get(0))
                .map(|k| k.into_owned())
                .unwrap_or_default();
            let value = ctx
                .text(args.get(1))
                .map(|v| v.into_owned())
                .unwrap_or_default();
            writes.lock().unwrap().push(format!("{key}={value}"));
            Ok(Val::undefined())
        });
        let make = HostFunction::direct(|ctx, args| {
            let (proto, get, set) = (args.get(0), args.get(1), args.get(2));
            ctx.host_items(proto, get, set)
        });
        let make4 = HostFunction::direct(|ctx, args| {
            ctx.host_items_with_delete(args.get(0), args.get(1), args.get(2), args.get(3))
        });
        let make5 = HostFunction::direct(|ctx, args| {
            ctx.host_items_with(
                args.get(0),
                HostItemsHooks::new(args.get(1))
                    .set(args.get(2))
                    .delete(args.get(3))
                    .keys(args.get(4)),
            )
        });
        let echo = HostFunction::new(|args, _| args.into_iter().next().unwrap_or_default());
        [
            ("get", psychoscript::HostValue::Function(get)),
            ("set", psychoscript::HostValue::Function(set)),
            ("make", psychoscript::HostValue::Function(make)),
            ("make4", psychoscript::HostValue::Function(make4)),
            ("make5", psychoscript::HostValue::Function(make5)),
            ("echo", psychoscript::HostValue::Function(echo)),
        ]
    })
}

fn result(rt: &Runtime, code: &str) -> serde_json::Value {
    let outcome = rt.execute(code);
    outcome
        .json()
        .unwrap_or_else(|e| panic!("{code}: {}", e.message_lossy()))
}

#[test]
fn missing_keys_are_the_hosts() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const proto = { get length() { return 2 }, name: "items", [Symbol.iterator]: function* () { yield 1 } };
        const items = make(proto, get, undefined);
        items.own = "mine";
        return [items["Cube"], items.Cube, items[0], items[-1], items["nope"], items.length, items.name, items.own,
                [...items], typeof items, items[Symbol.toStringTag], JSON.stringify(items), Object.keys(items),
                "Cube" in items];"#,
    );
    assert_eq!(
        out,
        json!([
            "the cube",
            "the cube",
            "first",
            "last",
            null,
            2,
            "items",
            "mine",
            [1],
            "object",
            null,
            "{\"own\":\"mine\"}",
            ["own"],
            false
        ])
    );
}

#[test]
fn writes_of_missing_keys_go_to_the_host() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let rt = runtime(writes.clone());
    let out = result(
        &rt,
        r#"const proto = { set level(v) { this.seen = v } };
        const items = make(proto, get, set);
        items["Cube"] = "a"; items[3] = "b"; items.level = "c";
        const plain = make(null, get, undefined);
        plain.x = 1;
        return [items.seen, Object.keys(items), plain.x];"#,
    );
    // The setter's own write of `seen`, a key the object lacks, is the host's too.
    assert_eq!(out, json!([null, [], 1]));
    assert_eq!(*writes.lock().unwrap(), ["Cube=a", "3=b", "seen=c"]);
}

#[test]
fn host_items_needs_a_function_and_an_object_prototype() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const fail = (f) => { try { f(); return "no error" } catch (e) { return e.message } };
        return [fail(() => make(1, get)), fail(() => make(null, 2))];"#,
    );
    assert_eq!(
        out,
        json!([
            "host_items: the prototype must be an object or null",
            "host_items: get must be a function"
        ])
    );
}

/// A run suspended while it holds a host-items object resumes with the object and its hooks.
#[test]
fn host_items_survive_suspend_and_resume() {
    let rt = runtime(Arc::default());
    let code = r#"const items = make({}, get, set);
        let n = 0;
        for (let i = 0; i < 5e7; i++) n += i % 3;
        return [items["Cube"], n > 0];"#;
    let program = rt.program(code, &ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut res = suspender.suspend(None);
            while matches!(&res, Err(e) if !e.running.is_empty()) {
                std::thread::sleep(Duration::from_millis(1));
                res = suspender.suspend(None);
            }
        });
        program.run_resumable().expect("resumable")
    });
    let RunOutcome::Suspended(suspended) = outcome else {
        panic!("the run ended before the suspend")
    };
    let bytes = to_bytes(&suspended.state);
    let resumed = rt
        .resume(&from_bytes(&bytes).expect("from bytes"))
        .expect("resume");
    let RunOutcome::Done(done) = resumed.run_resumable().expect("resumed run") else {
        panic!("suspended again")
    };
    assert_eq!(done.json().expect("result"), json!(["the cube", true]));
}

#[test]
fn stack_key_hits_host_hook_and_replacer_stringify_keeps_own_props() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const items = make({}, get, undefined);
        items.own = "mine";
        const withProtoStack = make({ stack: "proto-stack" }, get, undefined);
        return [
            items.stack,
            items["stack"],
            withProtoStack.stack,
            JSON.stringify(items, (k, v) => v),
            JSON.stringify(items, ["own"]),
        ];"#,
    );
    assert_eq!(
        out,
        json!([
            "the stack",
            "the stack",
            "proto-stack",
            r#"{"own":"mine"}"#,
            r#"{"own":"mine"}"#
        ])
    );
}

#[test]
fn hook_reading_getters_does_not_corrupt_outer_op_access() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const target = { get boom() { return "WRONG"; } };
        const items = make({}, (k) => k + ":" + Object.values(target)[0], (k, v) => {
            Object.values(target);
        });
        const a = items.hello;
        const b = items["world"];
        items.written = 123;
        return [a, b, items.written];"#,
    );
    assert_eq!(out, json!(["hello:WRONG", "world:WRONG", "written:WRONG"]));
}

#[test]
fn circular_checks_walk_own_props_and_allow_set_hook_writes() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let rt = runtime(writes.clone());
    let out = result(
        &rt,
        r#"const plain = make({}, get, undefined);
        const a = {};
        plain.a = a;
        let circularErr = "";
        try {
            a.plain = plain;
        } catch (e) {
            circularErr = e.message;
        }
        const hooked = make({}, get, set);
        hooked.self = hooked;
        return [circularErr.includes("circular"), Object.keys(hooked)];"#,
    );
    assert_eq!(out, json!([true, []]));
    assert_eq!(writes.lock().unwrap().len(), 1);
}

#[test]
fn ic_never_bypasses_host_items_as_receiver_or_prototype() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let rt = runtime(writes.clone());
    let out = result(
        &rt,
        r#"const plain = { Cube: "plain-cube" };
        const items = make({}, get, set);
        const read = (o) => o.Cube;
        const write = (o, v) => { o.Cube = v; };
        const seen = [];
        for (let i = 0; i < 6; i++) {
            const target = i % 2 === 0 ? plain : items;
            seen.push(read(target));
            write(target, "v" + i);
        }
        const itemsNoSet = make({}, get, undefined);
        itemsNoSet.own = "h";
        const childPlain = Object.create({ own: "p" });
        const childItems = Object.create(itemsNoSet);
        const readOwn = (o) => o.own;
        const protoSeen = [];
        for (let i = 0; i < 6; i++) {
            protoSeen.push(readOwn(i % 2 === 0 ? childPlain : childItems));
        }
        return [seen, protoSeen];"#,
    );
    assert_eq!(
        out,
        json!([
            ["plain-cube", "the cube", "v0", "the cube", "v2", "the cube"],
            ["p", "h", "p", "h", "p", "h"]
        ])
    );
    assert_eq!(*writes.lock().unwrap(), ["Cube=v1", "Cube=v3", "Cube=v5"]);
}

#[test]
fn host_items_works_in_cached_boot_image_and_format_val() {
    struct BootExt(CompiledModule);
    impl Extension for BootExt {
        fn globals(&self, _: &Run) -> Vec<(String, HostValue)> {
            let get = HostFunction::direct(|ctx, args| {
                let key = ctx
                    .text(args.get(0))
                    .map(|k| k.into_owned())
                    .unwrap_or_default();
                Ok(if key == "Cube" {
                    ctx.string("boot-cube")
                } else {
                    Val::undefined()
                })
            });
            let make = HostFunction::direct(|ctx, args| {
                ctx.host_items(args.get(0), args.get(1), args.get(2))
            });
            let fmt =
                HostFunction::direct(|ctx, args| Ok(ctx.string(&ctx.format_val(args.get(0)))));
            vec![
                ("get".into(), HostValue::Function(get)),
                ("make".into(), HostValue::Function(make)),
                ("fmt".into(), HostValue::Function(fmt)),
            ]
        }
        fn boot_modules(&self) -> Vec<CompiledModule> {
            vec![self.0.clone()]
        }
    }

    let boot_mod = Runtime::make()
        .compile_module(
            r#"function makeBootItems() {
                const items = make({}, get, undefined);
                items.tag = "ok";
                return items;
            }
            return { makeBootItems };"#,
            "boot.js",
        )
        .expect("compile boot module");
    let rt = Runtime::make().extension(BootExt(boot_mod));
    for _ in 0..2 {
        let out = result(
            &rt,
            r#"const items = makeBootItems();
               console.table([items]);
               return [items.Cube, items.tag, fmt(items)];"#,
        );
        assert_eq!(out, json!(["boot-cube", "ok", r#"{ tag: "ok" }"#]));
    }
}

/// A `delete` hook takes every form of missing-key delete with the object as `this` and the key's text, and the
/// key is gone on the next read.
#[test]
fn delete_hook_handles_every_delete_form() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const data = { a: "A", b: "B", c: "C" };
        const calls = [];
        let items;
        const get = (k) => data[k];
        const del = function (k) {
            if (this !== items) throw new Error("wrong this");
            calls.push(typeof k + ":" + k);
            return delete data[k];
        };
        items = make4({}, get, undefined, del);
        const dynamic = "b";
        const keyed = { toString() { return "c"; } };
        const out = [delete items['a'], delete items.b, delete items[dynamic], delete items[keyed]];
        return [out, items['a'], items.b, items[dynamic], calls, Object.keys(data)];"#,
    );
    assert_eq!(
        out,
        json!([
            [true, true, true, true],
            null,
            null,
            null,
            ["string:a", "string:b", "string:b", "string:c"],
            []
        ])
    );
}

/// An error the `delete` hook throws propagates as itself.
#[test]
fn delete_hook_errors_propagate() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"let items;
        const del = function (k) { throw new Error("no " + k); };
        items = make4({}, () => undefined, undefined, del);
        try {
            delete items['missing'];
            return "no error";
        } catch (e) {
            return [e instanceof Error, e.constructor.name, e.message];
        }"#,
    );
    assert_eq!(out, json!([true, "Error", "no missing"]));
}

/// A truthy `delete` hook result deletes the key; a falsy one throws `TypeError`.
#[test]
fn delete_hook_result_must_be_truthy() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"let verdict = true;
        const items = make4({}, () => "host", undefined, () => verdict);
        const attempt = (v) => {
            verdict = v;
            try {
                return [delete items['k'], "no error"];
            } catch (e) {
                return [e.constructor.name, e.message];
            }
        };
        return [attempt(false), attempt(0), attempt(""), attempt(undefined),
                attempt(null), attempt(NaN), attempt(true), attempt(1), attempt("ok"), attempt({})];"#,
    );
    assert_eq!(
        out,
        json!([
            ["TypeError", "Cannot delete property 'k'."],
            ["TypeError", "Cannot delete property 'k'."],
            ["TypeError", "Cannot delete property 'k'."],
            ["TypeError", "Cannot delete property 'k'."],
            ["TypeError", "Cannot delete property 'k'."],
            ["TypeError", "Cannot delete property 'k'."],
            [true, "no error"],
            [true, "no error"],
            [true, "no error"],
            [true, "no error"]
        ])
    );
}

/// Without a `delete` hook, a missing non-symbol key fails deletion; own properties, symbol keys and inherited
/// keys still delete normally, and a non-configurable own property still throws.
#[test]
fn missing_keys_without_a_delete_hook_fail_deletion() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const get = () => undefined;
        const objs = [make({}, get, undefined), make4({}, get, undefined, undefined), make4({}, get, undefined, null)];
        const attempts = [];
        for (const ob of objs) {
            for (const attempt of [() => delete ob['k'], () => delete ob.k]) {
                try {
                    attempt();
                    attempts.push("no error");
                } catch (e) {
                    attempts.push(e.constructor.name + ":" + e.message);
                }
            }
        }
        const ob = objs[0];
        ob.own = 1;
        const own = [delete ob.own, ob.own];
        ob[Symbol.toStringTag] = 2;
        const symbol = [delete ob[Symbol.toStringTag], ob[Symbol.toStringTag]];
        const wellKnown = delete ob[Symbol.iterator];
        Object.defineProperty(ob, "fixed", { value: 1, configurable: false });
        let fixed;
        try {
            delete ob.fixed;
        } catch (e) {
            fixed = e.constructor.name + ":" + e.message;
        }
        const inherited = delete make({ inherited: "p" }, get, undefined).inherited;
        return [attempts, own, symbol, wellKnown, fixed, inherited];"#,
    );
    let failed = "TypeError:Cannot delete property 'k'.";
    assert_eq!(
        out,
        json!([
            [failed, failed, failed, failed, failed, failed],
            [true, null],
            [true, null],
            true,
            "TypeError:Cannot delete property 'fixed'.",
            true
        ])
    );
}

#[test]
fn host_items_with_delete_validates_its_arguments() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const fail = (f) => {
            try { f(); return "no error"; } catch (e) { return e.constructor.name + ":" + e.message; }
        };
        const get = () => 1;
        const ok = (() => { make4({}, get, null, null); make4(null, get, undefined, undefined); return "ok"; })();
        return [
            fail(() => make4({}, get, undefined, 42)),
            fail(() => make4({}, get, undefined, {})),
            fail(() => make4({}, get, undefined, "delete")),
            fail(() => make4({}, get, 42, undefined)),
            fail(() => make4({}, 2, undefined, undefined)),
            fail(() => make4(1, get)),
            ok
        ];"#,
    );
    assert_eq!(
        out,
        json!([
            "TypeError:host_items: delete must be a function",
            "TypeError:host_items: delete must be a function",
            "TypeError:host_items: delete must be a function",
            "TypeError:host_items: set must be a function",
            "Error:host_items: get must be a function",
            "Error:host_items: the prototype must be an object or null",
            "ok"
        ])
    );
}

#[test]
fn delete_hook_reading_getters_does_not_corrupt_outer_op_access() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const target = { get boom() { return "WRONG"; } };
        const items = make4({}, (k) => k + ":" + Object.values(target)[0], undefined, (k) => {
            Object.values(target);
            return true;
        });
        const a = items.hello;
        const b = items["world"];
        const deleted = delete items['gone'];
        return [a, b, deleted, items.after];"#,
    );
    assert_eq!(
        out,
        json!(["hello:WRONG", "world:WRONG", true, "after:WRONG"])
    );
}

/// A session keeps its host-items object and its `delete` hook across `save` / `restore_session`, and still deletes
/// after the restore.
#[test]
fn delete_hook_survives_session_save_and_restore() {
    let rt = runtime(Arc::default());
    let (mut session, _) = rt.session(
        r#"const data = { k: "v" };
        const items = make4({}, (k) => data[k], undefined, function (k) {
            if (this !== items) throw new Error("wrong this");
            return delete data[k];
        });
        return {
            read: () => [items.k, items['k']],
            removeElem: () => {
                const r = delete items['k'];
                return [r, items.k];
            },
            removeDot: () => delete items.k,
        };"#,
        &ProgramOptions::new(),
    );
    let call = |s: &mut psychoscript::Session, name: &str| s.call(name, &[]).json().unwrap();
    assert_eq!(call(&mut session, "read"), json!(["v", "v"]));
    let bytes = to_bytes(&session.save().expect("save"));
    assert_eq!(call(&mut session, "removeElem"), json!([true, null]));
    let mut restored = rt
        .restore_session(&from_bytes(&bytes).expect("from bytes"))
        .expect("restore");
    assert_eq!(call(&mut restored, "read"), json!(["v", "v"]));
    assert_eq!(call(&mut restored, "removeDot"), json!(true));
    assert_eq!(call(&mut restored, "read"), json!([null, null]));
}

/// A suspended run that holds a host-items object with a `delete` hook resumes and deletes.
#[test]
fn delete_hook_survives_suspend_and_resume() {
    let rt = runtime(Arc::default());
    let code = r#"const data = { k: "v" };
        const items = make4({}, (k) => data[k], undefined, (k) => delete data[k]);
        let n = 0;
        for (let i = 0; i < 5e7; i++) n += i % 3;
        const before = items.k;
        const deleted = delete items['k'];
        return [before, deleted, items.k];"#;
    let program = rt.program(code, &ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut res = suspender.suspend(None);
            while matches!(&res, Err(e) if !e.running.is_empty()) {
                std::thread::sleep(Duration::from_millis(1));
                res = suspender.suspend(None);
            }
        });
        program.run_resumable().expect("resumable")
    });
    let RunOutcome::Suspended(suspended) = outcome else {
        panic!("the run ended before the suspend")
    };
    let bytes = to_bytes(&suspended.state);
    let resumed = rt
        .resume(&from_bytes(&bytes).expect("from bytes"))
        .expect("resume");
    let RunOutcome::Done(done) = resumed.run_resumable().expect("resumed run") else {
        panic!("suspended again")
    };
    assert_eq!(done.json().expect("result"), json!(["v", true, null]));
}

#[test]
fn host_items_with_delete_works_in_cached_boot_image() {
    struct BootExt(CompiledModule);
    impl Extension for BootExt {
        fn globals(&self, _: &Run) -> Vec<(String, HostValue)> {
            let make4 = HostFunction::direct(|ctx, args| {
                ctx.host_items_with_delete(args.get(0), args.get(1), args.get(2), args.get(3))
            });
            vec![("make4".into(), HostValue::Function(make4))]
        }
        fn boot_modules(&self) -> Vec<CompiledModule> {
            vec![self.0.clone()]
        }
    }

    let boot_mod = Runtime::make()
        .compile_module(
            r#"function makeBootItems() {
                const data = { k: "v", keep: "yes" };
                const get = (k) => data[k];
                const del = function (k) { return delete data[k]; };
                return make4({}, get, undefined, del);
            }
            return { makeBootItems };"#,
            "boot-delete.js",
        )
        .expect("compile boot module");
    let rt = Runtime::make().extension(BootExt(boot_mod));
    for _ in 0..2 {
        let out = result(
            &rt,
            r#"const items = makeBootItems();
               return [items.k, delete items.k, items.k, items.keep, delete items['keep'], items.keep];"#,
        );
        assert_eq!(out, json!(["v", true, null, "yes", true, null]));
    }
}

// ---------- `computed`: a hook is told whether the key came from a bracket expression ----------

/// A log of `(key, computed)` reads.
type ReadLog = Arc<Mutex<Vec<(String, bool)>>>;
/// A log of `(key, value, computed)` writes, the value as the hook formats it.
type WriteLog = Arc<Mutex<Vec<(String, String, bool)>>>;
/// A log of `(key, computed)` deletes.
type DeleteLog = Arc<Mutex<Vec<(String, bool)>>>;

fn text_of<'a>(ctx: &HostCtx<'a>, v: Val<'a>) -> String {
    ctx.text(v).map(|t| t.into_owned()).unwrap_or_default()
}

/// A runtime whose host-items hooks record each call's key and `computed` flag. Reads serve a small, generic map;
/// writes and deletes are only recorded. `m` reads as a callable, for method calls and tagged templates.
fn computed_runtime(reads: ReadLog, writes: WriteLog, deletes: DeleteLog) -> Runtime {
    Runtime::make().globals(move |_| {
        let (r, w, d) = (reads.clone(), writes.clone(), deletes.clone());
        let get = HostFunction::direct(move |ctx, args| {
            let key = text_of(ctx, args.get(0));
            let computed = args.get(1).as_bool().unwrap_or(false);
            r.lock().unwrap().push((key.clone(), computed));
            Ok(match key.as_str() {
                "m" => ctx.get_global("Object")?,
                "n" => Val::num(1.0),
                "0" | "k" | "name" | "stack" | "v" => ctx.string("v"),
                _ => Val::undefined(),
            })
        });
        let set = HostFunction::direct(move |ctx, args| {
            let key = text_of(ctx, args.get(0));
            let value = ctx.format_val(args.get(1));
            let computed = args.get(2).as_bool().unwrap_or(false);
            w.lock().unwrap().push((key, value, computed));
            Ok(Val::undefined())
        });
        let del = HostFunction::direct(move |ctx, args| {
            let key = text_of(ctx, args.get(0));
            let computed = args.get(1).as_bool().unwrap_or(false);
            d.lock().unwrap().push((key, computed));
            Ok(Val::bool(true))
        });
        let make =
            HostFunction::direct(|ctx, args| ctx.host_items(args.get(0), args.get(1), args.get(2)));
        let make4 = HostFunction::direct(|ctx, args| {
            ctx.host_items_with_delete(args.get(0), args.get(1), args.get(2), args.get(3))
        });
        [
            ("get", HostValue::Function(get)),
            ("set", HostValue::Function(set)),
            ("del", HostValue::Function(del)),
            ("make", HostValue::Function(make)),
            ("make4", HostValue::Function(make4)),
        ]
    })
}

/// Reads: a static name (`ob.k`) is not computed; every bracket key is (`ob['k']`, `ob[expr]`, `ob[0]`, a key
/// object's `toString`), in every read form: plain, index, method call and tagged template.
#[test]
fn reads_report_whether_the_key_was_computed() {
    let reads: ReadLog = Arc::default();
    let rt = computed_runtime(reads.clone(), Arc::default(), Arc::default());
    let out = result(
        &rt,
        r#"const ob = make({}, get, undefined);
        const key = "k";
        const f = () => "k";
        const keyObj = { toString() { return "k" } };
        const a = ob.k;
        const b = ob['k'];
        const c = ob[key];
        const d = ob[f()];
        const e = ob[0];
        const g = ob[keyObj];
        const h = ob.stack;
        const i = ob['stack'];
        const j = ob.m();
        const l = ob['m']();
        const m = ob.m`x`;
        const n = ob['m']`x`;
        return [a, b, c, d, e, g, h, i, typeof j, typeof l, typeof m, typeof n];"#,
    );
    assert_eq!(
        out,
        json!([
            "v", "v", "v", "v", "v", "v", "v", "v", "object", "object", "object", "object"
        ])
    );
    assert_eq!(
        *reads.lock().unwrap(),
        [
            ("k".to_owned(), false),
            ("k".to_owned(), true),
            ("k".to_owned(), true),
            ("k".to_owned(), true),
            ("0".to_owned(), true),
            ("k".to_owned(), true),
            ("stack".to_owned(), false),
            ("stack".to_owned(), true),
            ("m".to_owned(), false),
            ("m".to_owned(), true),
            ("m".to_owned(), false),
            ("m".to_owned(), true),
        ]
    );
}

/// The fused element reads the compiler emits for a local base and key (`GetElemLocalOff`, and the
/// `LocalStore(.., GET_ELEM, ..)` a statement read into a local uses) are computed too.
#[test]
fn fused_local_element_reads_report_computed() {
    let reads: ReadLog = Arc::default();
    let rt = computed_runtime(reads.clone(), Arc::default(), Arc::default());
    let out = result(
        &rt,
        r#"const ob = make({}, get, undefined);
        const direct = (o, k) => o[k];
        const into = (o, k) => { let x = 0; x = o[k]; return x; };
        let total = "";
        for (let i = 0; i < 3; i++) total += direct(ob, "k");
        return [into(ob, "k"), total];"#,
    );
    assert_eq!(out, json!(["v", "vvv"]));
    let k = || ("k".to_owned(), true);
    assert_eq!(*reads.lock().unwrap(), [k(), k(), k(), k()]);
}

/// Writes: a static name is not computed and every bracket key is, including a key object's `toString` and the
/// fused forms the compiler emits for a statement write with local operands (`SetElemLocalOff` for a pure value,
/// `SetElemDrop` otherwise).
#[test]
fn writes_report_whether_the_key_was_computed() {
    let writes: WriteLog = Arc::default();
    let rt = computed_runtime(Arc::default(), writes.clone(), Arc::default());
    let out = result(
        &rt,
        r#"const ob = make({}, get, set);
        const key = "k";
        const keyObj = { toString() { return "k" } };
        const side = () => "side";
        const pure = (o, k) => { o[k] = 6; };
        const impure = (o, k) => { o[k] = side(); };
        ob.a = 1;
        ob['b'] = 2;
        ob[key] = 3;
        ob[0] = 4;
        ob[keyObj] = 5;
        pure(ob, "c");
        impure(ob, "d");
        return [1];"#,
    );
    assert_eq!(out, json!([1]));
    let w = |key: &str, value: &str, computed: bool| (key.to_owned(), value.to_owned(), computed);
    assert_eq!(
        *writes.lock().unwrap(),
        [
            w("a", "1", false),
            w("b", "2", true),
            w("k", "3", true),
            w("0", "4", true),
            w("k", "5", true),
            w("c", "6", true),
            w("d", "side", true),
        ]
    );
}

/// A compound assignment, an update and a logical assignment report the same `computed` for the read and the write,
/// from the access form alone.
#[test]
fn compound_updates_and_logical_assignment_report_computed() {
    let reads: ReadLog = Arc::default();
    let writes: WriteLog = Arc::default();
    let rt = computed_runtime(reads.clone(), writes.clone(), Arc::default());
    let out = result(
        &rt,
        r#"const ob = make({}, get, set);
        const key = "n";
        const a = ob.n += 1;
        const b = ob['n'] += 1;
        const c = ob[key] += 1;
        ob.n++;
        ++ob.n;
        ob['n']++;
        ++ob['n'];
        ob.n2 ??= 5;
        ob['n3'] ??= 6;
        const keep = ob.n ??= 7;
        return [a, b, c, keep];"#,
    );
    assert_eq!(out, json!([2, 2, 2, 1]));
    assert_eq!(
        *reads.lock().unwrap(),
        [
            ("n".to_owned(), false),
            ("n".to_owned(), true),
            ("n".to_owned(), true),
            ("n".to_owned(), false),
            ("n".to_owned(), false),
            ("n".to_owned(), true),
            ("n".to_owned(), true),
            ("n2".to_owned(), false),
            ("n3".to_owned(), true),
            ("n".to_owned(), false),
        ]
    );
    let w = |key: &str, value: &str, computed: bool| (key.to_owned(), value.to_owned(), computed);
    assert_eq!(
        *writes.lock().unwrap(),
        [
            w("n", "2", false),
            w("n", "2", true),
            w("n", "2", true),
            w("n", "2", false),
            w("n", "2", false),
            w("n", "2", true),
            w("n", "2", true),
            w("n2", "5", false),
            w("n3", "6", true),
        ]
    );
}

/// Optional chaining reports the access form, and a nullish base short-circuits both forms cleanly.
#[test]
fn optional_chaining_reports_computed_and_short_circuits() {
    let reads: ReadLog = Arc::default();
    let rt = computed_runtime(reads.clone(), Arc::default(), Arc::default());
    let out = result(
        &rt,
        r#"const ob = make({}, get, undefined);
        const key = "k";
        const a = ob?.k;
        const b = ob?.['k'];
        const c = ob?.[key];
        const d = null?.k;
        const e = null?.['k'];
        const f = undefined?.[key];
        return [a, b, c, d, e, f];"#,
    );
    assert_eq!(out, json!(["v", "v", "v", null, null, null]));
    assert_eq!(
        *reads.lock().unwrap(),
        [
            ("k".to_owned(), false),
            ("k".to_owned(), true),
            ("k".to_owned(), true),
        ]
    );
}

/// A destructuring read reports `computed` from its key's form: a static name is not computed, and a bracket key
/// (a string literal's or an expression's) is.
#[test]
fn destructuring_reports_computed() {
    let reads: ReadLog = Arc::default();
    let rt = computed_runtime(reads.clone(), Arc::default(), Arc::default());
    let out = result(
        &rt,
        r#"const ob = make({}, get, undefined);
        const key = "k";
        const { k } = ob;
        const { ['k']: a } = ob;
        const { [key]: b } = ob;
        const { ['k']: c = "d" } = ob;
        return [k, a, b, c];"#,
    );
    assert_eq!(out, json!(["v", "v", "v", "v"]));
    assert_eq!(
        *reads.lock().unwrap(),
        [
            ("k".to_owned(), false),
            ("k".to_owned(), true),
            ("k".to_owned(), true),
            ("k".to_owned(), true),
        ]
    );
}

/// Deletes: a static name is not computed and every bracket key is.
#[test]
fn deletes_report_whether_the_key_was_computed() {
    let deletes: DeleteLog = Arc::default();
    let rt = computed_runtime(Arc::default(), Arc::default(), deletes.clone());
    let out = result(
        &rt,
        r#"const ob = make4({}, get, undefined, del);
        const key = "k";
        const keyObj = { toString() { return "k" } };
        return [delete ob.k, delete ob['k'], delete ob[key], delete ob[keyObj]];"#,
    );
    assert_eq!(out, json!([true, true, true, true]));
    assert_eq!(
        *deletes.lock().unwrap(),
        [
            ("k".to_owned(), false),
            ("k".to_owned(), true),
            ("k".to_owned(), true),
            ("k".to_owned(), true),
        ]
    );
}

/// Ordinary objects are unaffected: dot and bracket access agree, and no hook runs.
#[test]
fn ordinary_objects_are_unaffected() {
    let reads: ReadLog = Arc::default();
    let writes: WriteLog = Arc::default();
    let deletes: DeleteLog = Arc::default();
    let rt = computed_runtime(reads.clone(), writes.clone(), deletes.clone());
    let out = result(
        &rt,
        r#"const o = { k: 1 };
        const err = (f) => { try { f(); return "no error" } catch (e) { return e.constructor.name + ":" + e.message } };
        o.k = 2;
        o['k'] = 3;
        const nullish = err(() => null.k);
        return [o.k, o['k'], o.k === o['k'], Object.keys(o),
                nullish === err(() => null['k']),
                err(() => undefined.k) === err(() => undefined['k']),
                nullish];"#,
    );
    assert_eq!(
        out,
        json!([
            3,
            3,
            true,
            ["k"],
            true,
            true,
            "TypeError:Cannot read properties of null (reading 'k')."
        ])
    );
    assert!(reads.lock().unwrap().is_empty());
    assert!(writes.lock().unwrap().is_empty());
    assert!(deletes.lock().unwrap().is_empty());
}

/// A compiled module's bytes (`CompiledModule::to_bytes` / `from_bytes`) carry the access form, so a decoded module
/// still tells the hook which keys were computed.
#[test]
fn computed_distinction_survives_compiled_module_round_trip() {
    let reads: ReadLog = Arc::default();
    let rt = computed_runtime(reads.clone(), Arc::default(), Arc::default());
    let module = rt
        .compile_module(
            r#"const ob = make({}, get, undefined);
            const key = "k";
            return [ob.k, ob['k'], ob[key]];"#,
            "computed.js",
        )
        .expect("compile");
    let decoded = CompiledModule::from_bytes(&module.to_bytes()).expect("from bytes");
    let (mut session, init) = rt.session("null;", &ProgramOptions::new());
    init.result.unwrap();
    let out = session.eval_compiled(&decoded).result.unwrap();
    assert_eq!(out, json!(["v", "v", "v"]));
    assert_eq!(
        *reads.lock().unwrap(),
        [
            ("k".to_owned(), false),
            ("k".to_owned(), true),
            ("k".to_owned(), true),
        ]
    );
}

/// A session keeps the access form of a program's members across `save` / `restore_session`.
#[test]
fn computed_distinction_survives_session_save_and_restore() {
    let reads: ReadLog = Arc::default();
    let writes: WriteLog = Arc::default();
    let rt = computed_runtime(reads.clone(), writes.clone(), Arc::default());
    let (mut session, _) = rt.session(
        r#"const ob = make({}, get, set);
        return {
            readDot: () => ob.k,
            readElem: () => ob['k'],
            writeDot: () => { ob.d = 1; return 1; },
            writeElem: () => { ob['d'] = 2; return 2; },
        };"#,
        &ProgramOptions::new(),
    );
    let call = |s: &mut psychoscript::Session, name: &str| s.call(name, &[]).json().unwrap();
    assert_eq!(call(&mut session, "readDot"), json!("v"));
    let bytes = to_bytes(&session.save().expect("save"));
    assert_eq!(call(&mut session, "readElem"), json!("v"));
    assert_eq!(call(&mut session, "writeDot"), json!(1));
    let mut restored = rt
        .restore_session(&from_bytes(&bytes).expect("from bytes"))
        .expect("restore");
    assert_eq!(call(&mut restored, "readDot"), json!("v"));
    assert_eq!(call(&mut restored, "writeElem"), json!(2));
    assert_eq!(
        *reads.lock().unwrap(),
        [
            ("k".to_owned(), false),
            ("k".to_owned(), true),
            ("k".to_owned(), false),
        ]
    );
    let w = |key: &str, value: &str, computed: bool| (key.to_owned(), value.to_owned(), computed);
    assert_eq!(
        *writes.lock().unwrap(),
        [w("d", "1", false), w("d", "2", true)]
    );
}

/// A run suspended between a dot read and a bracket read resumes with both access forms intact.
#[test]
fn computed_distinction_survives_suspend_and_resume() {
    let reads: ReadLog = Arc::default();
    let rt = computed_runtime(reads.clone(), Arc::default(), Arc::default());
    let code = r#"const ob = make({}, get, undefined);
        let n = 0;
        for (let i = 0; i < 5e7; i++) n += i % 3;
        const a = ob.k;
        const b = ob['k'];
        return [a, b, n > 0];"#;
    let program = rt.program(code, &ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut res = suspender.suspend(None);
            while matches!(&res, Err(e) if !e.running.is_empty()) {
                std::thread::sleep(Duration::from_millis(1));
                res = suspender.suspend(None);
            }
        });
        program.run_resumable().expect("resumable")
    });
    let RunOutcome::Suspended(suspended) = outcome else {
        panic!("the run ended before the suspend")
    };
    let bytes = to_bytes(&suspended.state);
    let resumed = rt
        .resume(&from_bytes(&bytes).expect("from bytes"))
        .expect("resume");
    let RunOutcome::Done(done) = resumed.run_resumable().expect("resumed run") else {
        panic!("suspended again")
    };
    assert_eq!(done.json().expect("result"), json!(["v", "v", true]));
    assert_eq!(
        *reads.lock().unwrap(),
        [("k".to_owned(), false), ("k".to_owned(), true)]
    );
}

/// The flag is the hook's last argument, so a hook that reads only the arguments it knows still works.
#[test]
fn hooks_receive_the_flag_after_their_other_arguments() {
    let arity: Arc<Mutex<Vec<(&'static str, usize)>>> = Arc::default();
    let rt = Runtime::make().globals({
        let arity = arity.clone();
        move |_| {
            let at = arity.clone();
            let get = HostFunction::direct(move |ctx, args| {
                at.lock().unwrap().push(("get", args.len()));
                let text = ctx.format_val(args.get(0));
                Ok(ctx.string(&text))
            });
            let at = arity.clone();
            let set = HostFunction::direct(move |_ctx, args| {
                at.lock().unwrap().push(("set", args.len()));
                Ok(Val::undefined())
            });
            let at = arity.clone();
            let del = HostFunction::direct(move |_ctx, args| {
                at.lock().unwrap().push(("delete", args.len()));
                Ok(Val::bool(true))
            });
            let make4 = HostFunction::direct(|ctx, args| {
                ctx.host_items_with_delete(args.get(0), args.get(1), args.get(2), args.get(3))
            });
            [
                ("get", HostValue::Function(get)),
                ("set", HostValue::Function(set)),
                ("del", HostValue::Function(del)),
                ("make4", HostValue::Function(make4)),
            ]
        }
    });
    let out = result(
        &rt,
        r#"const ob = make4({}, get, set, del);
        ob.k = 1;
        delete ob.k;
        return ob.k;"#,
    );
    assert_eq!(out, json!("k"));
    assert_eq!(
        *arity.lock().unwrap(),
        [("set", 3), ("delete", 2), ("get", 2)]
    );
}

/// A `super` property write lands on `this`, so when a base constructor returns a host-items object the flag follows
/// the `super` member's own form: `super.x = v` is not computed and `super[key] = v` is.
#[test]
fn super_writes_report_whether_the_key_was_computed() {
    let writes: WriteLog = Arc::default();
    let rt = computed_runtime(Arc::default(), writes.clone(), Arc::default());
    let out = result(
        &rt,
        r#"const ob = make({}, get, set);
        class Base { constructor() { return ob; } }
        class Derived extends Base {
            constructor() {
                super();
                super.x = 1;
                const key = "y";
                super[key] = 2;
            }
        }
        new Derived();
        return [1];"#,
    );
    assert_eq!(out, json!([1]));
    let w = |key: &str, value: &str, computed: bool| (key.to_owned(), value.to_owned(), computed);
    assert_eq!(
        *writes.lock().unwrap(),
        [w("x", "1", false), w("y", "2", true)]
    );
}

// ---------- where a read is ----------

/// `make(proto, get, set)` and `at()`, a host function that gives the line and column of its call
/// (`Call::location`).
fn located_runtime() -> Runtime {
    Runtime::make().globals(|_| {
        let make =
            HostFunction::direct(|ctx, args| ctx.host_items(args.get(0), args.get(1), args.get(2)));
        let at = HostFunction::new(|_, call| {
            let (line, col) = call.location().unwrap_or_default();
            HostValue::from(format!("{line}:{col}"))
        });
        [
            ("make", HostValue::Function(make)),
            ("at", HostValue::Function(at)),
        ]
    })
}

/// A host-items object's `get` is called from the read of the missing key, so a host function as `get` is located
/// at the read (`Call::location`), in every read form, and not at the call the reading frame made before it.
#[test]
fn a_host_items_read_is_located_at_the_read() {
    let rt = located_runtime();
    let out = result(
        &rt,
        r#"const ob = make(null, at, undefined);
const k = "x";
String(1); const a = ob.x;
String(2); const b = ob["x"];
String(3); const c = ob[k];
String(4); const d = ((o, key) => { String(0); return o[key] })(ob, k);
String(5); const e = ob?.x;
String(6); const { x: f } = ob;
String(7); const g = `${ob.x}`;
String(8); const h = [ob.x]; h.push(ob.y);
String(9); const i = ((o) => { let r = ""; r = o[k]; return r })(ob);
return [a, b, c, d, e, f, g, h, i];"#,
    );
    assert_eq!(
        out,
        json!([
            "3:22",
            "4:22",
            "5:22",
            "6:55",
            "7:22",
            "8:20",
            "9:25",
            ["10:23", "10:37"],
            "11:48"
        ])
    );
}

/// A program function as `get` sees the read as its caller's place in `new Error().stack`: a member read, a computed
/// one, a method call's and a compound assignment's.
#[test]
fn a_host_items_read_is_the_get_s_caller_in_its_stack() {
    let rt = located_runtime();
    let out = result(
        &rt,
        r#"const seen = [];
const ob = make(null, (key) => { seen.push(new Error().stack.split("\n")[2].trim()); return key === "z" ? () => 1 : 1 }, undefined);
String(1); ob.x;
String(2); ob["y"];
String(3); ob.z();
String(4); ob.v += 1;
return seen;"#,
    );
    assert_eq!(
        out,
        json!([
            "at <program>:3:12",
            "at <program>:4:12",
            "at <program>:5:12",
            "at <program>:6:12"
        ])
    );
}

// ---------- `keys`: host-enumerated keys ----------

/// A `keys` hook makes a host-items object enumerable across JS built-ins, `for...in`, spread/rest,
/// `Object.assign`, `JSON.stringify`, and host crossing. Key-only queries never call `get`,
/// `console.*` display stays side-effect-free (calling neither `keys` nor `get`), value reads pass
/// `computed = true`, and object rest skips excluded keys without re-reading them.
#[test]
fn keys_hook_enables_all_enumeration_and_serialization_forms() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const data = { a: 1, b: "two", undef: undefined, fn: () => 99 };
        const readLog = [];
        const keysCalls = [];
        let items;
        const proto = { protoEnum: "P" };
        items = make5(
            proto,
            function (k, computed) {
                if (this !== items) throw new Error("wrong get this");
                readLog.push(k + ":" + computed);
                return data[k];
            },
            undefined,
            undefined,
            function () {
                if (this !== items) throw new Error("wrong keys this");
                keysCalls.push(arguments.length);
                return Object.keys(data);
            }
        );
        items.own = "O";

        const ks = Object.keys(items);
        const gopn = Object.getOwnPropertyNames(items);
        const gopd = Object.keys(Object.getOwnPropertyDescriptors(items));
        const forIn = [];
        for (const k in items) forIn.push(k);
        const readsAfterKeyOnly = readLog.length;

        const vals = Object.values(items);
        const entries = Object.entries(items);
        const spread = { ...items };
        const assigned = Object.assign({}, items);
        const jsonPlain = JSON.stringify(items);
        const jsonPretty = JSON.stringify(items, null, 2);
        const jsonReplacer = JSON.stringify(items, (k, v) => (k === "a" ? v * 10 : v));
        const jsonAllow = JSON.stringify(items, ["b", "own", "missing"]);

        readLog.length = 0;
        const { a, ...rest } = items;
        const restReads = [...readLog];

        const keysBeforeConsole = keysCalls.length;
        const readsBeforeConsole = readLog.length;
        console.log(items);
        console.table([items]);
        const consoleInvokedHooks =
            keysCalls.length !== keysBeforeConsole || readLog.length !== readsBeforeConsole;

        // Even a throwing `keys`/`get` hook must never fail `console.log` / `console.table`.
        const throwing = make5(
            {},
            () => { throw new Error("display must not call get"); },
            undefined,
            undefined,
            () => { throw new Error("display must not call keys"); }
        );
        throwing.ok = 1;
        console.log(throwing);
        console.table([throwing]);

        return {
            ks,
            gopn,
            gopd,
            forIn,
            readsAfterKeyOnly,
            keysCalls,
            consoleInvokedHooks,
            vals: vals.map((v) => (typeof v === "function" ? "<fn>" : v)),
            entries: entries.map(([k, v]) => [k, typeof v === "function" ? "<fn>" : v]),
            spreadKeys: Object.keys(spread),
            spreadA: spread.a,
            spreadOwn: spread.own,
            assignedKeys: Object.keys(assigned),
            assignedB: assigned.b,
            jsonPlain,
            jsonPrettyHasB: jsonPretty.includes('"b": "two"'),
            jsonReplacer,
            jsonAllow,
            a,
            restKeys: Object.keys(rest),
            restB: rest.b,
            restReads,
            inCheck: "a" in items,
            crossed: items,
        };"#,
    );
    assert_eq!(
        out,
        json!({
            "ks": ["own", "a", "b", "undef", "fn"],
            "gopn": ["own", "a", "b", "undef", "fn"],
            "gopd": ["own"],
            "forIn": ["own", "a", "b", "undef", "fn", "protoEnum"],
            "readsAfterKeyOnly": 0,
            "keysCalls": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            "consoleInvokedHooks": false,
            "vals": ["O", 1, "two", null, "<fn>"],
            "entries": [["own", "O"], ["a", 1], ["b", "two"], ["undef", null], ["fn", "<fn>"]],
            "spreadKeys": ["own", "a", "b", "undef", "fn"],
            "spreadA": 1,
            "spreadOwn": "O",
            "assignedKeys": ["own", "a", "b", "undef", "fn"],
            "assignedB": "two",
            "jsonPlain": r#"{"own":"O","a":1,"b":"two"}"#,
            "jsonPrettyHasB": true,
            "jsonReplacer": r#"{"own":"O","a":10,"b":"two"}"#,
            "jsonAllow": r#"{"b":"two","own":"O"}"#,
            "a": 1,
            "restKeys": ["own", "b", "undef", "fn"],
            "restB": "two",
            "restReads": ["a:false", "b:true", "undef:true", "fn:true"],
            "inCheck": false,
            "crossed": { "own": "O", "a": 1, "b": "two" }
        })
    );
}

/// Own properties (enumerable or non-enumerable) and prototype properties keep precedence over host keys,
/// duplicate host keys are deduplicated preserving first occurrence, array indices sort ascending before
/// strings, and `null` prototypes allow host keys like `"toString"` and `"constructor"`.
#[test]
fn keys_hook_ordering_dedup_and_shadowing() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const proto = { protoEnum: "PE" };
        Object.defineProperty(proto, "protoHidden", { value: "PH", enumerable: false });
        const hostReads = [];
        const items = make5(
            proto,
            (k) => { hostReads.push(k); return "host:" + k; },
            undefined,
            undefined,
            () => ["10", "0", "z", "2", "b", "secret", "protoEnum", "protoHidden", "toString", "a", "z", "0"]
        );
        items["2"] = "own2";
        items.b = "ownB";
        Object.defineProperty(items, "secret", { value: "ownSecret", enumerable: false });

        const ks = Object.keys(items);
        const gopn = Object.getOwnPropertyNames(items);
        const forIn = [];
        for (const k in items) forIn.push(k);
        const entries = Object.entries(items);

        // With a null prototype, names from Object.prototype are ordinary missing keys and belong to the host.
        const nullProto = make5(
            null,
            (k) => "np:" + k,
            undefined,
            undefined,
            () => ["toString", "constructor", "x"]
        );

        // > 16 keys exercises the hash-set deduplication path cleanly.
        const manyKeys = [];
        for (let i = 25; i >= 0; i--) {
            manyKeys.push("k" + i);
            manyKeys.push(String(i));
        }
        manyKeys.push("k10", "5", "k0");
        const many = make5(null, (k) => k, undefined, undefined, () => manyKeys);
        const manyOut = Object.keys(many);

        return {
            ks,
            gopn,
            forIn,
            entries,
            hostReads,
            nullProtoKeys: Object.keys(nullProto),
            nullProtoEntries: Object.entries(nullProto),
            manyLen: manyOut.length,
            manyFirst5: manyOut.slice(0, 5),
            manyAfterInts: manyOut.slice(26, 30),
        };"#,
    );
    assert_eq!(
        out,
        json!({
            "ks": ["0", "2", "10", "b", "z", "a"],
            "gopn": ["0", "2", "10", "b", "secret", "z", "a"],
            "forIn": ["0", "2", "10", "b", "z", "a", "protoEnum"],
            "entries": [
                ["0", "host:0"],
                ["2", "own2"],
                ["10", "host:10"],
                ["b", "ownB"],
                ["z", "host:z"],
                ["a", "host:a"]
            ],
            "hostReads": ["0", "10", "z", "a"],
            "nullProtoKeys": ["toString", "constructor", "x"],
            "nullProtoEntries": [
                ["toString", "np:toString"],
                ["constructor", "np:constructor"],
                ["x", "np:x"]
            ],
            "manyLen": 52,
            "manyFirst5": ["0", "1", "2", "3", "4"],
            "manyAfterInts": ["k25", "k24", "k23", "k22"]
        })
    );
}

/// Combining a `keys` hook with own program getters/setters (`ACCESSORS` flag) keeps all enumeration,
/// spread/rest, `Object.assign`, `JSON.stringify`, host crossing, and display paths consistent.
#[test]
fn keys_hook_with_own_program_accessors() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"let getterCalls = 0;
        const hostReads = [];
        const items = make5(
            {},
            (k, computed) => { hostReads.push(k + ":" + computed); return "h:" + k; },
            undefined,
            undefined,
            () => ["dyn", "hidden", "Cube", "stack"]
        );
        Object.defineProperty(items, "dyn", {
            get() { getterCalls++; return "G" + getterCalls; },
            enumerable: true,
        });
        Object.defineProperty(items, "hidden", {
            get() { throw new Error("hidden getter must not run"); },
            enumerable: false,
        });

        const ks = Object.keys(items);
        const vals = Object.values(items);
        const entries = Object.entries(items);
        const spread = { ...items };
        const { Cube, ...rest } = items;
        const assigned = Object.assign({}, items);
        const jsonStr = JSON.stringify(items);
        console.log(items);

        return {
            ks,
            vals,
            entries,
            spread,
            Cube,
            rest,
            assigned,
            jsonStr,
            crossed: items,
            hostReadsComputed: hostReads.every((s) => s.endsWith(":true") || s === "Cube:false"),
        };"#,
    );
    assert_eq!(
        out,
        json!({
            "ks": ["dyn", "Cube", "stack"],
            "vals": ["G1", "h:Cube", "h:stack"],
            "entries": [["dyn", "G2"], ["Cube", "h:Cube"], ["stack", "h:stack"]],
            "spread": { "dyn": "G3", "Cube": "h:Cube", "stack": "h:stack" },
            "Cube": "h:Cube",
            "rest": { "dyn": "G4", "stack": "h:stack" },
            "assigned": { "dyn": "G5", "Cube": "h:Cube", "stack": "h:stack" },
            "jsonStr": r#"{"dyn":"G6","Cube":"h:Cube","stack":"h:stack"}"#,
            "crossed": { "dyn": "G7", "Cube": "h:Cube", "stack": "h:stack" },
            "hostReadsComputed": true
        })
    );
}

/// `host_items_with` validates `keys`, errors thrown by `keys` propagate, non-array or non-string returns
/// throw `TypeError` (including sparse holes and huge empty arrays), and recursive `keys` hits stack limit.
#[test]
fn keys_hook_validation_errors_and_invalid_returns() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const fail = (f) => {
            try { f(); return "no error"; } catch (e) { return e.constructor.name + ":" + e.message; }
        };
        const get = (k) => k;
        const ok = (() => {
            make5({}, get, null, null, null);
            make5(null, get, undefined, undefined, undefined);
            return "ok";
        })();

        const boom = make5({}, get, undefined, undefined, () => { throw new Error("keys boom"); });
        const badReturn = (val) => make5({}, get, undefined, undefined, () => val);
        const holey = ["a", , "b"];
        const emptySparse = [];
        emptySparse[100] = "x";
        emptySparse.length = 0;
        const denseSparse = [];
        denseSparse[100] = "x";
        denseSparse[0] = "only";
        denseSparse.length = 1;

        let rec;
        rec = make5({}, get, undefined, undefined, () => Object.keys(rec));

        let cyc;
        cyc = make5({}, () => cyc, undefined, undefined, () => ["self"]);

        return {
            argErrors: [
                fail(() => make5({}, get, undefined, undefined, 42)),
                fail(() => make5({}, get, undefined, undefined, {})),
                fail(() => make5({}, get, undefined, undefined, "keys")),
                fail(() => make5({}, get, undefined, 42, () => [])),
                fail(() => make5({}, get, 42, undefined, () => [])),
                fail(() => make5({}, 2, undefined, undefined, () => [])),
                fail(() => make5(1, get, undefined, undefined, () => [])),
                ok,
            ],
            propagate: [
                fail(() => Object.keys(boom)),
                fail(() => Object.values(boom)),
                fail(() => Object.entries(boom)),
                fail(() => Object.getOwnPropertyNames(boom)),
                fail(() => { for (const k in boom) return k; }),
                fail(() => ({ ...boom })),
                fail(() => Object.assign({}, boom)),
                fail(() => JSON.stringify(boom)),
            ],
            invalidReturns: [
                fail(() => Object.keys(badReturn(undefined))),
                fail(() => Object.keys(badReturn(null))),
                fail(() => Object.keys(badReturn(42))),
                fail(() => Object.keys(badReturn("abc"))),
                fail(() => Object.keys(badReturn({}))),
                fail(() => Object.keys(badReturn([1]))),
                fail(() => Object.keys(badReturn(["a", null]))),
                fail(() => Object.keys(badReturn([Symbol.iterator]))),
                fail(() => Object.keys(badReturn(holey))),
                fail(() => Object.keys(badReturn(new Array(5_000_000)))),
            ],
            validSparse: [
                Object.keys(badReturn(emptySparse)),
                Object.keys(badReturn(denseSparse)),
            ],
            recursiveErr: fail(() => Object.keys(rec)).startsWith("RangeError:"),
            circularJson: fail(() => JSON.stringify(cyc)).includes("circular"),
        };"#,
    );
    let bad_ret = "TypeError:host_items: keys must return an array of strings";
    assert_eq!(
        out,
        json!({
            "argErrors": [
                "TypeError:host_items: keys must be a function",
                "TypeError:host_items: keys must be a function",
                "TypeError:host_items: keys must be a function",
                "TypeError:host_items: delete must be a function",
                "TypeError:host_items: set must be a function",
                "Error:host_items: get must be a function",
                "Error:host_items: the prototype must be an object or null",
                "ok"
            ],
            "propagate": [
                "Error:keys boom",
                "Error:keys boom",
                "Error:keys boom",
                "Error:keys boom",
                "Error:keys boom",
                "Error:keys boom",
                "Error:keys boom",
                "Error:keys boom"
            ],
            "invalidReturns": [
                bad_ret, bad_ret, bad_ret, bad_ret, bad_ret,
                bad_ret, bad_ret, bad_ret, bad_ret, bad_ret
            ],
            "validSparse": [[], ["only"]],
            "recursiveErr": true,
            "circularJson": true
        })
    );
}

#[test]
fn keys_hook_reading_getters_does_not_corrupt_outer_op_access() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const target = { get boom() { return "WRONG"; } };
        const items = make5(
            {},
            (k) => k + ":" + Object.values(target)[0],
            undefined,
            undefined,
            () => {
                Object.values(target);
                return ["a", "b"];
            }
        );
        return [
            Object.keys(items),
            Object.values(items),
            JSON.stringify(items),
            { ...items },
            items.after,
        ];"#,
    );
    assert_eq!(
        out,
        json!([
            ["a", "b"],
            ["a:WRONG", "b:WRONG"],
            r#"{"a":"a:WRONG","b":"b:WRONG"}"#,
            { "a": "a:WRONG", "b": "b:WRONG" },
            "after:WRONG"
        ])
    );
}

/// `HostCtx::keys`, `HostCtx::for_each_own`, `HostCtx::format_val`, and `LiveSession::local_fn` all
/// integrate cleanly with `HostItemsHooks::keys`.
#[test]
fn keys_hook_works_with_host_ctx_and_live_session() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let rt = Runtime::make();
    let mut session = rt
        .live_session("return undefined;", &ProgramOptions::new())
        .expect("live session");

    let map = Rc::new(RefCell::new(vec![
        ("hero".to_owned(), 100.0),
        ("boss".to_owned(), 250.0),
    ]));
    let get_calls = Rc::new(RefCell::new(0usize));
    let keys_calls = Rc::new(RefCell::new(0usize));

    session
        .enter(|ctx| {
            let m_get = map.clone();
            let gc = get_calls.clone();
            let get = ctx
                .local_fn("get", move |ctx, args| {
                    *gc.borrow_mut() += 1;
                    let key = ctx.text(args.get(0)).unwrap_or_default();
                    let found = m_get
                        .borrow()
                        .iter()
                        .find(|(k, _)| k.as_str() == key.as_ref())
                        .map(|(_, hp)| *hp);
                    Ok(found.map(Val::num).unwrap_or_else(Val::undefined))
                })
                .expect("local_fn get");
            let m_keys = map.clone();
            let kc = keys_calls.clone();
            let keys = ctx
                .local_fn("keys", move |ctx, _args| {
                    *kc.borrow_mut() += 1;
                    let entries = m_keys.borrow();
                    let arr = ctx.array_with_capacity(entries.len());
                    for (k, _) in entries.iter() {
                        let s = ctx.string(k);
                        ctx.array_push(arr, s)?;
                    }
                    Ok(arr)
                })
                .expect("local_fn keys");
            let items = ctx
                .host_items_with(Val::null(), HostItemsHooks::new(get).keys(keys))
                .expect("host_items_with");
            ctx.set(items, "own", Val::num(7.0)).expect("set own");

            // `format_val` is strictly read-only and never invokes `keys` or `get`.
            assert_eq!(ctx.format_val(items), "{ own: 7 }");
            assert_eq!(*keys_calls.borrow(), 0);
            assert_eq!(*get_calls.borrow(), 0);

            // `HostCtx::keys` invokes `keys` only, never `get`.
            let ks: Vec<String> = ctx
                .keys(items)
                .into_iter()
                .map(|v| ctx.text(v).unwrap().into_owned())
                .collect();
            assert_eq!(ks, ["own", "hero", "boss"]);
            assert_eq!(*keys_calls.borrow(), 1);
            assert_eq!(*get_calls.borrow(), 0);

            // `HostCtx::for_each_own` visits own and host keys with their values.
            let mut seen = Vec::new();
            ctx.for_each_own(items, |k, v| {
                seen.push((k.to_owned(), v.as_f64().unwrap()));
                Ok(())
            })
            .expect("for_each_own");
            assert_eq!(
                seen,
                [
                    ("own".to_owned(), 7.0),
                    ("hero".to_owned(), 100.0),
                    ("boss".to_owned(), 250.0),
                ]
            );
            assert_eq!(*keys_calls.borrow(), 2);
            assert_eq!(*get_calls.borrow(), 2);

            // Dynamic host mutation is immediately reflected on subsequent enumeration.
            map.borrow_mut().push(("npc".to_owned(), 42.0));
            let ks2: Vec<String> = ctx
                .keys(items)
                .into_iter()
                .map(|v| ctx.text(v).unwrap().into_owned())
                .collect();
            assert_eq!(ks2, ["own", "hero", "boss", "npc"]);

            // Errors from `keys` propagate out of `for_each_own` and degrade safely in `HostCtx::keys`.
            let boom_keys = ctx
                .local_fn("boom_keys", |ctx, _| Err(ctx.error("host keys failed")))
                .expect("local_fn boom");
            let boom = ctx
                .host_items_with(Val::null(), HostItemsHooks::new(get).keys(boom_keys))
                .expect("boom host_items");
            assert!(ctx.keys(boom).is_empty());
            let err = ctx
                .for_each_own(boom, |_, _| Ok(()))
                .expect_err("for_each_own should propagate error");
            assert!(ctx.format_val(err).contains("host keys failed"));
        })
        .expect("enter");
}

/// A session keeps a `keys` hook (both with and without `delete`) across `save` / `restore_session`.
#[test]
fn keys_hook_survives_session_save_and_restore() {
    let rt = runtime(Arc::default());
    let (mut session, _) = rt.session(
        r#"const data = { a: 1, b: 2 };
        const itemsNoDel = make5(
            {},
            (k) => data[k],
            undefined,
            undefined,
            function () {
                if (this !== itemsNoDel) throw new Error("wrong this");
                return Object.keys(data);
            }
        );
        const itemsWithDel = make5(
            {},
            (k) => data[k],
            undefined,
            (k) => delete data[k],
            () => Object.keys(data)
        );
        return {
            inspect: () => [
                Object.keys(itemsNoDel),
                Object.entries(itemsNoDel),
                JSON.stringify(itemsWithDel),
            ],
            mutate: () => {
                delete itemsWithDel.a;
                data.c = 3;
                return Object.keys(itemsNoDel);
            },
        };"#,
        &ProgramOptions::new(),
    );
    let call = |s: &mut psychoscript::Session, name: &str| s.call(name, &[]).json().unwrap();
    assert_eq!(
        call(&mut session, "inspect"),
        json!([["a", "b"], [["a", 1], ["b", 2]], r#"{"a":1,"b":2}"#])
    );
    let bytes = to_bytes(&session.save().expect("save"));
    assert_eq!(call(&mut session, "mutate"), json!(["b", "c"]));
    let mut restored = rt
        .restore_session(&from_bytes(&bytes).expect("from bytes"))
        .expect("restore");
    assert_eq!(
        call(&mut restored, "inspect"),
        json!([["a", "b"], [["a", 1], ["b", 2]], r#"{"a":1,"b":2}"#])
    );
    assert_eq!(call(&mut restored, "mutate"), json!(["b", "c"]));
    assert_eq!(
        call(&mut restored, "inspect"),
        json!([["b", "c"], [["b", 2], ["c", 3]], r#"{"b":2,"c":3}"#])
    );
}

/// A suspended run holding a host-items object with a `keys` hook resumes and enumerates cleanly.
#[test]
fn keys_hook_survives_suspend_and_resume() {
    let rt = runtime(Arc::default());
    let code = r#"const data = { x: 10, y: 20 };
        const items = make5({}, (k) => data[k], undefined, undefined, () => Object.keys(data));
        let n = 0;
        for (let i = 0; i < 5e7; i++) n += i % 3;
        return [Object.keys(items), Object.values(items), JSON.stringify(items), n > 0];"#;
    let program = rt.program(code, &ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut res = suspender.suspend(None);
            while matches!(&res, Err(e) if !e.running.is_empty()) {
                std::thread::sleep(Duration::from_millis(1));
                res = suspender.suspend(None);
            }
        });
        program.run_resumable().expect("resumable")
    });
    let RunOutcome::Suspended(suspended) = outcome else {
        panic!("the run ended before the suspend")
    };
    let bytes = to_bytes(&suspended.state);
    let resumed = rt
        .resume(&from_bytes(&bytes).expect("from bytes"))
        .expect("resume");
    let RunOutcome::Done(done) = resumed.run_resumable().expect("resumed run") else {
        panic!("suspended again")
    };
    assert_eq!(
        done.json().expect("result"),
        json!([["x", "y"], [10, 20], r#"{"x":10,"y":20}"#, true])
    );
}

#[test]
fn host_items_with_keys_works_in_cached_boot_image() {
    struct BootExt(CompiledModule);
    impl Extension for BootExt {
        fn globals(&self, _: &Run) -> Vec<(String, HostValue)> {
            let make5 = HostFunction::direct(|ctx, args| {
                ctx.host_items_with(
                    args.get(0),
                    HostItemsHooks::new(args.get(1))
                        .set(args.get(2))
                        .delete(args.get(3))
                        .keys(args.get(4)),
                )
            });
            vec![("make5".into(), HostValue::Function(make5))]
        }
        fn boot_modules(&self) -> Vec<CompiledModule> {
            vec![self.0.clone()]
        }
    }

    let boot_mod = Runtime::make()
        .compile_module(
            r#"function makeBootItems() {
                const data = { alpha: 1, beta: 2 };
                return make5({}, (k) => data[k], undefined, undefined, () => Object.keys(data));
            }
            return { makeBootItems };"#,
            "boot-keys.js",
        )
        .expect("compile boot module");
    let rt = Runtime::make().extension(BootExt(boot_mod));
    for _ in 0..2 {
        let out = result(
            &rt,
            r#"const items = makeBootItems();
               return [Object.keys(items), Object.entries(items), JSON.stringify(items)];"#,
        );
        assert_eq!(
            out,
            json!([
                ["alpha", "beta"],
                [["alpha", 1], ["beta", 2]],
                r#"{"alpha":1,"beta":2}"#
            ])
        );
    }
}

/// Allocates fresh keys and nested objects on every `keys`/`get` invocation across enumeration,
/// spread, JSON, crossing, and chained `HostItems` prototypes to exercise GC rooting.
#[test]
fn keys_hook_gc_rooting_with_fresh_allocations_and_chained_protos() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const protoItems = make5(
            null,
            (k) => ({ from: "proto", k }),
            undefined,
            undefined,
            () => Array.from({ length: 24 }, (_, i) => "p_" + i).concat(["shared"])
        );
        const items = make5(
            protoItems,
            (k) => ({ from: "child", k, nested: [k, k.length] }),
            undefined,
            undefined,
            () => Array.from({ length: 40 }, (_, i) => "c_" + i).concat(["shared"])
        );
        const vals = Object.values(items);
        const entries = Object.entries(items);
        const spread = { ...items };
        const assigned = Object.assign({}, items);
        const jsonObj = JSON.parse(JSON.stringify(items));
        const forIn = [];
        for (const k in items) forIn.push(k);
        const nested = make5(
            null,
            (k) => make5(null, (sub) => k + ":" + sub, undefined, undefined, () => ["x", "y"]),
            undefined,
            undefined,
            () => Array.from({ length: 12 }, (_, i) => "n_" + i)
        );
        const echoed = echo(nested);
        return {
            valsLen: vals.length,
            firstVal: vals[0],
            lastVal: vals[vals.length - 1],
            entriesLen: entries.length,
            spreadKeysLen: Object.keys(spread).length,
            assignedLast: assigned.c_39,
            jsonShared: jsonObj.shared,
            forInLen: forIn.length,
            forInUnique: new Set(forIn).size === forIn.length,
            crossedLast: items.c_39,
            echoedLast: echoed.n_11,
        };"#,
    );
    assert_eq!(
        out,
        json!({
            "valsLen": 41,
            "firstVal": { "from": "child", "k": "c_0", "nested": ["c_0", 3] },
            "lastVal": { "from": "child", "k": "shared", "nested": ["shared", 6] },
            "entriesLen": 41,
            "spreadKeysLen": 41,
            "assignedLast": { "from": "child", "k": "c_39", "nested": ["c_39", 4] },
            "jsonShared": { "from": "child", "k": "shared", "nested": ["shared", 6] },
            "forInLen": 65,
            "forInUnique": true,
            "crossedLast": { "from": "child", "k": "c_39", "nested": ["c_39", 4] },
            "echoedLast": { "x": "n_11:x", "y": "n_11:y" }
        })
    );
}

/// Assigning from a fresh-allocating `HostItems` source into a `HostItems` target with a `set` hook
/// roots all remaining entries across `set` invocations (including under `PSYCHOSCRIPT_GC_STRESS=1`),
/// enumeration reads consistently pass `computed = true`, and hiding an own property during an earlier
/// `get` skips it.
#[test]
fn keys_hook_assign_into_host_target_computed_flag_and_enumerability_mutation() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const written = [];
        const target = make5(
            null,
            () => undefined,
            (k, v) => {
                // Allocate fresh objects inside `set` to force GC cycles under GC stress.
                const scratch = Array.from({ length: 8 }, (_, i) => ({ k, i }));
                written.push([k, v.tag, scratch.length]);
            },
            undefined,
            undefined
        );
        const source = make5(
            null,
            (k, computed) => ({ tag: (computed ? "item:" : "attr:") + k }),
            undefined,
            undefined,
            () => Array.from({ length: 30 }, (_, i) => "e_" + i)
        );
        Object.assign(target, source);

        // Distinguish dot (`computed = false`) from bracket/enumeration (`computed = true`).
        const split = make5(
            null,
            (k, computed) => (computed ? "bracket:" + k : "dot:" + k),
            undefined,
            undefined,
            () => ["Cube"]
        );

        // If an earlier host `get` turns a later own property non-enumerable, `read_host_item_entries` skips it.
        const mut = make5(
            null,
            function (k) {
                if (k === "0") {
                    Object.defineProperty(this, "later", { enumerable: false });
                }
                return "v:" + k;
            },
            undefined,
            undefined,
            () => ["0"]
        );
        mut.later = "should-skip";

        return {
            writtenLen: written.length,
            writtenFirst: written[0],
            writtenLast: written[written.length - 1],
            dotVal: split.Cube,
            valuesVal: Object.values(split),
            entriesVal: Object.entries(split),
            spreadVal: { ...split },
            jsonVal: JSON.stringify(split),
            mutEntries: Object.entries(mut),
        };"#,
    );
    assert_eq!(
        out,
        json!({
            "writtenLen": 30,
            "writtenFirst": ["e_0", "item:e_0", 8],
            "writtenLast": ["e_29", "item:e_29", 8],
            "dotVal": "dot:Cube",
            "valuesVal": ["bracket:Cube"],
            "entriesVal": [["Cube", "bracket:Cube"]],
            "spreadVal": { "Cube": "bracket:Cube" },
            "jsonVal": r#"{"Cube":"bracket:Cube"}"#,
            "mutEntries": [["0", "v:0"]]
        })
    );
}
