use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use psychoscript::{
    CompileOptions, CompiledModule, Data, DiagnosticKind, HostError, HostFunction, HostValue,
    ProgramOptions, RunOutcome, Runtime, Val, from_bytes, to_bytes,
};

#[test]
fn precompiled_module_runs_in_multiple_sessions_across_threads() {
    let rt = Runtime::make();
    let module: CompiledModule = rt
        .compile_module(
            r#"
            let count = 0;
            const big = 9007199254740993n;
            const map = new Map([["k", 7]]);
            const re = /^hi-(\d+)$/;
            function tag(parts, v) {
                return parts.raw[0] + ":" + v + ":" + parts.raw[1];
            }
            function step(delta) {
                count += delta;
                const m = re.exec("hi-" + count);
                return {
                    count,
                    bigStr: big.toString(),
                    fromMap: map.get("k"),
                    matched: m ? Number(m[1]) : -1,
                    tagged: tag`pre${count}post`,
                };
            }
            return { step };
            "#,
            "counter.js",
        )
        .expect("compile_module");

    assert_eq!(module.name(), "counter.js");
    assert!(module.code().contains("function step"));

    // Run the exact same Arc-backed CompiledModule in two independent Sessions on two threads
    // without recompiling.
    let m1 = module.clone();
    let m2 = module.clone();

    let h1 = std::thread::spawn(move || {
        let m = m1.clone();
        let rt = Runtime::make().globals(move |_| {
            let m = m.clone();
            vec![(
                "loadCounter",
                HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&m))),
            )]
        });
        let (mut sess, init) = rt.session(
            "const c = loadCounter(); return { step: (d) => c.step(d) };",
            &ProgramOptions::new(),
        );
        init.json().expect("session 1 init");
        let r1 = sess
            .call("step", &[Data::from(serde_json::json!(3))])
            .json()
            .expect("step 1");
        let r2 = sess
            .call("step", &[Data::from(serde_json::json!(4))])
            .json()
            .expect("step 2");
        (r1, r2)
    });

    let h2 = std::thread::spawn(move || {
        let m = m2.clone();
        let rt = Runtime::make().globals(move |_| {
            let m = m.clone();
            vec![(
                "loadCounter",
                HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&m))),
            )]
        });
        let (mut sess, init) = rt.session(
            "const c = loadCounter(); return { step: (d) => c.step(d) };",
            &ProgramOptions::new(),
        );
        init.json().expect("session 2 init");
        // Independent state: starts at 0, not polluted by thread 1.
        sess.call("step", &[Data::from(serde_json::json!(10))])
            .json()
            .expect("step")
    });

    let (r1, r2) = h1.join().expect("thread 1");
    assert_eq!(r1["count"], serde_json::json!(3));
    assert_eq!(
        r2,
        serde_json::json!({
            "count": 7,
            "bigStr": "9007199254740993",
            "fromMap": 7,
            "matched": 7,
            "tagged": "pre:7:post",
        })
    );
    assert_eq!(h2.join().expect("thread 2")["count"], serde_json::json!(10));

    // Also verify Session::eval_compiled directly returns the module's JSON value.
    let pure_mod = rt
        .compile_module("const x = 19 + 23; return { answer: x };", "pure.js")
        .expect("compile pure.js");
    let (mut sess, init) = rt.session("return {};", &ProgramOptions::new());
    init.json().expect("session init");
    assert_eq!(
        sess.eval_compiled(&pure_mod)
            .json()
            .expect("Session::eval_compiled"),
        serde_json::json!({ "answer": 42 })
    );
}

#[test]
fn multi_file_require_chain_stack_traces_and_function_to_string() {
    let compiler_rt = Runtime::make();

    let leaf_src = "\
function greet(name) { return 'hi ' + name; }
function failInLeaf() {
    throw new Error('boom from leaf');
}
function typeErrorInLeaf() {
    const x = null;
    return x.missing;
}
return { greet, failInLeaf, typeErrorInLeaf };
";

    let helper_src = "\
const leaf = require('leaf.js');
function callLeaf() {
    return leaf.failInLeaf();
}
function callTypeError() {
    return leaf.typeErrorInLeaf();
}
function helperFn(a, b) { return a + b; }
return { callLeaf, callTypeError, helperFn, greet: leaf.greet };
";

    let init_src = "\
function runChain() {
    const helper = require('helper.js');
    try {
        helper.callLeaf();
    } catch (e) {
        return e.stack;
    }
}
function runUncaught() {
    const helper = require('helper.js');
    return helper.callLeaf();
}
function runVmTypeError() {
    const helper = require('helper.js');
    try {
        helper.callTypeError();
    } catch (e) {
        return e.stack;
    }
}
function runUncaughtTypeError() {
    const helper = require('helper.js');
    return helper.callTypeError();
}
function inspectSources() {
    const helper = require('helper.js');
    return [helper.helperFn.toString(), helper.greet.toString()];
}
return { runChain, runUncaught, runVmTypeError, runUncaughtTypeError, inspectSources };
";

    let leaf_mod = compiler_rt
        .compile_module(leaf_src, "leaf.js")
        .expect("compile leaf");
    let helper_mod = compiler_rt
        .compile_module(helper_src, "helper.js")
        .expect("compile helper");
    let init_prog = compiler_rt
        .compile_with(init_src, &CompileOptions::new().module_name("init.js"))
        .expect("compile init");

    let registry: Arc<HashMap<String, CompiledModule>> = Arc::new(HashMap::from([
        ("leaf.js".to_owned(), leaf_mod),
        ("helper.js".to_owned(), helper_mod),
    ]));
    let require_calls = Arc::new(Mutex::new(Vec::<String>::new()));

    let rt = Runtime::make().globals({
        let reg = registry.clone();
        let calls = require_calls.clone();
        move |_| {
            let reg = reg.clone();
            let calls = calls.clone();
            vec![(
                "require",
                HostValue::Function(HostFunction::direct(move |ctx, args| {
                    let Some(spec) = ctx.text(args.get(0)).map(|s| s.into_owned()) else {
                        return Err(ctx.type_error("require expects a string"));
                    };
                    calls.lock().unwrap().push(spec.clone());
                    let Some(module) = reg.get(&spec) else {
                        return Err(ctx.error(&format!("module not found: {spec}")));
                    };
                    ctx.eval_compiled(module)
                })),
            )]
        }
    });

    let (mut sess, init) = rt.session(&init_prog, &ProgramOptions::new());
    init.json().expect("start session");

    // 1. Caught Error.stack contains exact leaf.js, helper.js, and init.js frames.
    let stack = sess
        .call("runChain", &[])
        .json()
        .expect("runChain")
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        stack.contains("Error: boom from leaf"),
        "missing error header: {stack}"
    );
    assert!(
        stack.contains("at failInLeaf (leaf.js:3:11)"),
        "missing leaf frame with exact line:col: {stack}"
    );
    assert!(
        stack.contains("at callLeaf (helper.js:3:12)"),
        "missing helper frame with exact line:col: {stack}"
    );
    assert!(
        stack.contains("at runChain (init.js:4:9)"),
        "missing init frame with exact line:col: {stack}"
    );

    // Confirm custom require was called for both helper.js and leaf.js (never clobbered).
    assert_eq!(*require_calls.lock().unwrap(), vec!["helper.js", "leaf.js"]);

    // 2. Uncaught Error bubbles into Outcome Diagnostic with exact frames.
    let diag = sess
        .call("runUncaught", &[])
        .result
        .expect_err("expected uncaught error");
    let msg = diag.message_lossy();
    assert!(msg.contains("at failInLeaf (leaf.js:3:11)"), "msg: {msg}");
    assert!(msg.contains("at callLeaf (helper.js:3:12)"), "msg: {msg}");

    // 3. VM-thrown TypeError inside leaf.js resolves exact leaf.js & helper.js frames + location.
    let te_stack = sess
        .call("runVmTypeError", &[])
        .json()
        .expect("runVmTypeError")
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        te_stack.contains("at typeErrorInLeaf (leaf.js:7:"),
        "missing VM TypeError leaf frame: {te_stack}"
    );
    assert!(
        te_stack.contains("at callTypeError (helper.js:6:"),
        "missing VM TypeError helper frame: {te_stack}"
    );

    let te_diag = sess
        .call("runUncaughtTypeError", &[])
        .result
        .expect_err("expected uncaught TypeError");
    assert_eq!(te_diag.location.map(|(l, _)| l), Some(7));

    // 4. Function.prototype.toString() slices each sub-module's own source text accurately.
    let sources = sess
        .call("inspectSources", &[])
        .json()
        .expect("inspectSources");
    assert_eq!(
        sources,
        serde_json::json!([
            "function helperFn(a, b) { return a + b; }",
            "function greet(name) { return 'hi ' + name; }"
        ])
    );
}

#[test]
fn eval_module_gc_safety_and_source_size_options() {
    let rt = Runtime::make().globals(|_| {
        vec![(
            "loadDynamic",
            HostValue::Function(HostFunction::direct(|ctx, _| {
                ctx.eval_module(
                    r#"
                    const obj = { uniqueDynamicPropName: "hello-dynamic-gc" };
                    function readIt() {
                        return obj.uniqueDynamicPropName;
                    }
                    return { readIt };
                    "#,
                    "dynamic.js",
                )
            })),
        )]
    });

    let (mut sess, init) = rt.session(
        r#"
        const mod = loadDynamic();
        function churnAndRead() {
            let junk = [];
            for (let i = 0; i < 2000; i++) junk.push({ k: "tmp" + i });
            return mod.readIt();
        }
        return { churnAndRead };
        "#,
        &ProgramOptions::new(),
    );
    init.json().expect("session init");

    // Repeated calls run gc_idle() between turns and incremental GC during churn, verifying
    // dynamically loaded module atoms and constants remain rooted.
    for _ in 0..3 {
        let v = sess
            .call("churnAndRead", &[])
            .json()
            .expect("call after GC");
        assert_eq!(v, serde_json::json!("hello-dynamic-gc"));
    }

    // Session::eval_module convenience helper works directly and returns ParseError on bad syntax
    // without poisoning the session.
    assert_eq!(
        sess.eval_module("return 6 * 7;", "direct.js")
            .json()
            .expect("Session::eval_module"),
        serde_json::json!(42)
    );
    let parse_err = sess
        .eval_module("const = ;", "bad_syntax.js")
        .result
        .expect_err("expected syntax error");
    assert_eq!(parse_err.kind, DiagnosticKind::ParseError);
    // Session remains healthy after a compile error in eval_module.
    assert_eq!(
        sess.call("churnAndRead", &[])
            .json()
            .expect("session still healthy"),
        serde_json::json!("hello-dynamic-gc")
    );

    // Synchronous module rejects top-level await cleanly.
    let err = rt
        .compile_module("const x = await Promise.resolve(1); return x;", "bad.js")
        .expect_err("top-level await must fail in sync module");
    assert_eq!(err.kind, DiagnosticKind::ParseError);

    // Default 256 KiB source size cap stays intact, while CompileOptions::max_source_bytes overrides it.
    let huge = format!(
        "const pad = '{}'; return pad.length;",
        "a".repeat(260 * 1024)
    );
    let too_big = rt
        .compile(&huge)
        .expect_err("default 256 KiB cap must reject >256 KiB source");
    assert_eq!(too_big.kind, DiagnosticKind::ParseError);

    let ok_compiled = rt
        .compile_with(&huge, &CompileOptions::new().max_source_bytes(512 * 1024))
        .expect("custom max_source_bytes should accept >256 KiB source");
    let outcome = rt.execute(&ok_compiled);
    assert_eq!(
        outcome.json().expect("run large compiled"),
        serde_json::json!(260 * 1024)
    );
}

#[test]
fn opt_in_typescript_stripping_works_and_default_js_mode_rejects_ts() {
    // 1. Default Runtime (typescript: false) still rejects TypeScript syntax.
    let js_rt = Runtime::make();
    for snippet in [
        "const x: number = 1; return x;",
        "type Foo = number; return 1;",
        "interface Bar { a: string } return 1;",
        "const v = 1 as number; return v;",
    ] {
        let res = js_rt.compile(snippet);
        assert!(
            res.is_err(),
            "typescript: false should reject TS syntax: {snippet}"
        );
        assert_eq!(res.unwrap_err().kind, DiagnosticKind::ParseError);
    }

    // 2. Opt-in TypeScript runtime strips erasable TS syntax cleanly.
    let ts_rt = Runtime::make()
        .typescript(true)
        .globals(|_| vec![("hostBase", HostValue::Number(100.0))]);

    let ts_program = r#"
        import type { Ghost } from "ghost-types";
        export type LocalId = string | number;
        export interface Boxed<T> {
            value: T;
        }
        export type * from "ghost-types";

        declare const hostBase: number;
        declare function unusedAmbient(x: number): void;
        declare class AmbientOnly { x: number }

        type Pair<A, B> = { first: A; second: B };
        interface Named { name: string }

        function add(a: number, b: number): number;
        function add(a: string, b: string): string;
        function add(a: any, b: any): any {
            return a + b;
        }

        function withThis(this: { n: number }, delta?: number): number {
            return this.n + (delta ?? 1);
        }

        const identity = <T,>(x: T): T => x;
        const numIdentity = identity<number>;

        class Counter<T extends number> implements Boxed<T> {
            [key: string]: any;
            declare ghostField: string;
            readonly value: T;
            private step: number = 2;

            constructor(initial: T);
            constructor(initial: T) {
                this.value = initial;
            }

            inc(times?: number): number;
            inc(times: number = 1): number {
                return (this.value as number) + this.step * times;
            }
        }

        const pair = { first: hostBase, second: 23 } satisfies Pair<number, number>;
        const maybeStr: string | null = "hello";
        const len = maybeStr!.length;
        const castVal = <number>7;
        const box = { n: 10 };
        const holder: { x?: number } = {};
        holder.x! = 9;
        const counter = new Counter<number>(5);

        return {
            sum: add(pair.first, pair.second),
            concat: add("a", "b"),
            thisRes: withThis.call(box, 4),
            idRes: numIdentity(42),
            len,
            castVal,
            assigned: holder.x,
            counterInc: counter.inc(3),
        };
    "#;

    let outcome = ts_rt.execute(ts_program);
    let val = outcome.json().expect("TS program should execute");
    assert_eq!(
        val,
        serde_json::json!({
            "sum": 123,
            "concat": "ab",
            "thisRes": 14,
            "idRes": 42,
            "len": 5,
            "castVal": 7,
            "assigned": 9,
            "counterInc": 11,
        })
    );

    // 3. TypeScript precompiled module with accurate .ts stack traces.
    let ts_mod = ts_rt
        .compile_module(
            r#"
type Input = { x: number };
function compute(v: Input): number {
    throw new Error("ts boom: " + v.x);
}
return { compute };
"#,
            "math.ts",
        )
        .expect("compile_module TS");

    let ts_sess_rt = Runtime::make().typescript(true).globals({
        let ts_mod = ts_mod.clone();
        move |_| {
            let ts_mod = ts_mod.clone();
            vec![
                (
                    "loadMath",
                    HostValue::Function(HostFunction::direct(move |ctx, _| {
                        ctx.eval_compiled(&ts_mod)
                    })),
                ),
                (
                    "loadInlineTs",
                    HostValue::Function(HostFunction::direct(|ctx, _| {
                        ctx.eval_module(
                            "const greet = (who: string): string => 'hello ' + who; return greet('ts');",
                            "inline.ts",
                        )
                    })),
                ),
            ]
        }
    });

    let (mut sess, init) = ts_sess_rt.session(
        "const m = loadMath(); return { run: (x: number) => m.compute({ x }), inline: () => loadInlineTs() };",
        &ProgramOptions::new(),
    );
    init.json().expect("TS session");
    let err = sess
        .call("run", &[Data::from(serde_json::json!(99))])
        .result
        .expect_err("expected TS runtime error");
    let err_msg = err.message_lossy();
    assert!(
        err_msg.contains("at compute (math.ts:4:11)"),
        "expected math.ts:4:11 frame, got: {err_msg}"
    );

    // 4. HostCtx::eval_module inherits session's typescript setting.
    assert_eq!(
        sess.call("inline", &[])
            .json()
            .expect("HostCtx::eval_module TS"),
        serde_json::json!("hello ts")
    );

    // 5. Non-erasable TypeScript constructs fail with clear ParseError.
    for (label, bad_ts) in [
        ("enum", "enum Color { Red, Green } return Color.Red;"),
        ("const enum", "const enum Dir { Up = 1 } return Dir.Up;"),
        (
            "namespace",
            "namespace Foo { export const x = 1; } return Foo.x;",
        ),
        (
            "parameter property",
            "class A { constructor(public x: number) {} } return new A(1).x;",
        ),
        (
            "readonly parameter property",
            "class A { constructor(readonly x: number) {} } return new A(1).x;",
        ),
        ("import =", "import x = require('foo'); return x;"),
        ("export =", "const x = 1; export = x;"),
    ] {
        let err = ts_rt
            .compile(bad_ts)
            .expect_err(&format!("{label} must be rejected"));
        assert_eq!(
            err.kind,
            DiagnosticKind::ParseError,
            "{label} should return ParseError"
        );
        let msg = err.message_lossy();
        assert!(
            msg.contains("erasable TypeScript"),
            "{label} error should mention erasable TypeScript, got: {msg}"
        );
    }
}

#[test]
fn ts_wrappers_preserve_this_delete_typeof_compound_assign_update_and_ambient_syntax() {
    let ts_rt = Runtime::make().typescript(true);

    // 1. Call & tagged-template `this` preservation, plus `(0, o.m)()` still dropping `this`.
    let calls_out = ts_rt
        .execute(
            r#"
            class Base {
                tag: string = "base";
                who(): string { return this.tag; }
            }
            class Sub extends Base {
                tag: string = "sub";
                callSuper(): string { return super.who!(); }
            }
            const o: any = {
                tag: "obj",
                m(): string { return this ? this.tag : "undef"; },
                t(parts: TemplateStringsArray, v: number): string {
                    return this.tag + ":" + parts[0] + v;
                },
            };
            const maybe: any = o;
            const nil: any = null;
            const indirect = (0, o.m)();
            return {
                bang: o.m!(),
                asAny: (o.m as any)(),
                optBang: maybe?.m!(),
                optNil: nil?.m!() === undefined,
                superBang: new Sub().callSuper(),
                tagged: o.t!`v=${7}`,
                indirect,
            };
            "#,
        )
        .json()
        .expect("TS call/tagged-template preservation");
    assert_eq!(
        calls_out,
        serde_json::json!({
            "bang": "obj",
            "asAny": "obj",
            "optBang": "obj",
            "optNil": true,
            "superBang": "sub",
            "tagged": "obj:v=7",
            "indirect": "undef",
        })
    );

    // 2. delete with TS wrappers and optional chaining.
    let del_out = ts_rt
        .execute(
            r#"
            const o: any = { a: 1, b: 2, c: 3 };
            const nil: any = null;
            const d1 = delete o.a!;
            const d2 = delete (o.b as any);
            const d3 = delete o?.c!;
            const d4 = delete nil?.x!;
            return {
                d1, d2, d3, d4,
                hasA: "a" in o,
                hasB: "b" in o,
                hasC: "c" in o,
            };
            "#,
        )
        .json()
        .expect("TS delete");
    assert_eq!(
        del_out,
        serde_json::json!({
            "d1": true,
            "d2": true,
            "d3": true,
            "d4": true,
            "hasA": false,
            "hasB": false,
            "hasC": false,
        })
    );

    // 3. Compound/logical assignments, update expressions, and super targets with TS wrappers.
    let mut_out = ts_rt
        .execute(
            r#"
            let x: number | null = 10;
            (x as number) += 2;
            const pre = ++x!;

            const o: any = { x: 5, c: 20 };
            o.x! += 1;
            o.y! ??= 99;
            o.x! ??= 777;
            const post = o.c!++;

            class Parent {
                _v: number = 0;
                get val(): number { return this._v; }
                set val(v: number) { this._v = v; }
            }
            class Child extends Parent {
                run(): number {
                    super.val! = 3;
                    super.val! += 4;
                    return this._v;
                }
                forSuper(): string {
                    try {
                        for (super.val! of [1]) {}
                        return "no-throw";
                    } catch (e: any) {
                        return e.name;
                    }
                }
            }
            const ch = new Child();
            return {
                x,
                pre,
                ox: o.x,
                oy: o.y,
                oc: o.c,
                post,
                superVal: ch.run(),
                forSuper: ch.forSuper(),
            };
            "#,
        )
        .json()
        .expect("TS compound/update/super");
    assert_eq!(
        mut_out,
        serde_json::json!({
            "x": 13,
            "pre": 13,
            "ox": 6,
            "oy": 99,
            "oc": 21,
            "post": 20,
            "superVal": 7,
            "forSuper": "SyntaxError",
        })
    );

    // 4. typeof with TS wrappers on undeclared globals.
    let typeof_out = ts_rt
        .execute(
            r#"
            return [typeof undeclaredVar!, typeof (undeclaredVar as any)];
            "#,
        )
        .json()
        .expect("TS typeof");
    assert_eq!(typeof_out, serde_json::json!(["undefined", "undefined"]));

    // 5. Ambient/type-only TS edge cases: export {}, export default interface, declare enum,
    //    declare class, declare global, abstract accessor.
    let ambient_out = ts_rt
        .execute(
            r#"
            export {};
            export default interface DefaultIface { id: string }
            declare enum ExternalStatus { Ok = 1, Fail = 2 }
            declare class ExternalClass {
                readonly x: number;
                constructor(x: number);
            }
            declare global {
                enum GlobalAmbientEnum { A }
            }
            abstract class AbstractHolder {
                abstract accessor label: string;
                ping(): string { return "ok"; }
            }
            class ConcreteHolder extends AbstractHolder {
                getLabel(): string { return this.ping(); }
            }
            return new ConcreteHolder().getLabel();
            "#,
        )
        .json()
        .expect("TS ambient & type-only edge cases");
    assert_eq!(ambient_out, serde_json::json!("ok"));

    // 6. CompileOptions::typescript = None inherits Runtime::typescript(true).
    let inherited = ts_rt
        .compile_with(
            "const n: number = 41; return n + 1;",
            &CompileOptions::new().module_name("inherited.ts"),
        )
        .expect("compile_with should inherit Runtime::typescript(true)");
    assert_eq!(
        ts_rt.execute(&inherited).json().unwrap(),
        serde_json::json!(42)
    );

    let overridden = ts_rt.compile_with(
        "const n: number = 41; return n + 1;",
        &CompileOptions::new().typescript(false),
    );
    assert!(
        overridden.is_err(),
        "explicit CompileOptions::typescript(false) must override Runtime::typescript(true)"
    );
}

#[test]
fn typescript_program_suspends_and_resumes_via_snapshot() {
    let ts_code = r#"
        type Acc = { total: number };
        const state: Acc = { total: 0 };
        for (let i: number = 0; i < 2_000_000; i++) {
            state.total! = ((state.total as number) + i) % 1_000_003;
        }
        return state.total;
    "#;

    let rt = Runtime::make().typescript(true);
    let expected = rt.execute(ts_code).json().expect("baseline TS run");
    let prog = rt.program(ts_code, &ProgramOptions::new());
    let suspender = prog.suspender();
    let (outcome, answer) = std::thread::scope(|s| {
        let h = s.spawn(move || suspender.suspend(None));
        std::thread::sleep(std::time::Duration::from_millis(5));
        (
            prog.run_resumable().expect("run_resumable"),
            h.join().unwrap(),
        )
    });
    let suspended = match outcome {
        RunOutcome::Suspended(s) => s,
        RunOutcome::Done(o) => panic!("expected suspension, got complete: {:?}", o.result),
    };
    assert!(matches!(
        answer.expect("suspend answer"),
        RunOutcome::Suspended(_)
    ));

    let bytes = to_bytes(&suspended.state);
    let decoded = from_bytes(&bytes).expect("from_bytes");
    let resumed = rt.resume(&decoded).expect("resume TS snapshot");
    let final_outcome = match resumed.run_resumable().expect("run resumed TS") {
        RunOutcome::Done(o) => o,
        RunOutcome::Suspended(_) => panic!("unexpected second suspend"),
    };
    assert_eq!(final_outcome.json().expect("resumed result"), expected);
}

#[test]
fn load_module_preserves_custom_globals_under_lazy_builtins_and_gc_stress() {
    let compiler_rt = Runtime::make();
    // Module references `console`, `Map`, `URL`, `Uint8Array`, and `Set` (triggering lazy groups).
    let mod_compiled = compiler_rt
        .compile_module(
            r#"
            const u = new URL("https://example.com/a?b=1");
            const bytes = new Uint8Array([1, 2, 3]);
            const s = new Set([10, 20]);
            function check() {
                return {
                    consoleTag: console.tag,
                    mapTag: Map.tag,
                    urlHost: u.hostname,
                    bytesLen: bytes.length,
                    setSize: s.size,
                };
            }
            return { check };
            "#,
            "lazy_globals.js",
        )
        .expect("compile lazy_globals");

    // Host overrides `console` (referenced at init) and `Map` (NOT referenced at init) via
    // Runtime::globals; neither may be clobbered when loading a module that triggers lazy built-ins.
    let rt = Runtime::make().globals({
        let m = mod_compiled.clone();
        move |_| {
            let m = m.clone();
            vec![
                (
                    "console",
                    HostValue::object([("tag", HostValue::from("custom-console"))]),
                ),
                (
                    "Map",
                    HostValue::object([("tag", HostValue::from("custom-map"))]),
                ),
                (
                    "loadLazy",
                    HostValue::Function(HostFunction::direct(move |ctx, _| ctx.eval_compiled(&m))),
                ),
            ]
        }
    });

    let (mut sess, init) = rt.session(
        "const initTag = console.tag; const mod = loadLazy(); return { check: () => ({ initTag, ...mod.check() }) };",
        &ProgramOptions::new(),
    );
    init.json().expect("session init");

    let res = sess.call("check", &[]).json().expect("check");
    assert_eq!(
        res,
        serde_json::json!({
            "initTag": "custom-console",
            "consoleTag": "custom-console",
            "mapTag": "custom-map",
            "urlHost": "example.com",
            "bytesLen": 3,
            "setSize": 2,
        })
    );
}

#[test]
fn host_ctx_eval_module_syntax_error_has_single_prefix_and_host_call_reports_module_location() {
    let seen_loc: Arc<Mutex<Option<(u32, u32)>>> = Arc::new(Mutex::new(None));
    let caller_mod = Runtime::make()
        .compile_module(
            "\
function invokeHost() {
    const padding = 1;
    hostFail();
}
return { invokeHost };
",
            "caller.js",
        )
        .expect("compile caller.js");

    let rt = Runtime::make().globals({
        let seen_loc = seen_loc.clone();
        let caller_mod = caller_mod.clone();
        move |_| {
            let seen_loc = seen_loc.clone();
            let caller_mod = caller_mod.clone();
            vec![
                (
                    "hostFail",
                    HostValue::Function(HostFunction::new(move |_args, call| {
                        *seen_loc.lock().unwrap() = call.location();
                        Err(HostError::located("TypeError", "bad host input"))
                    })),
                ),
                (
                    "loadBroken",
                    HostValue::Function(HostFunction::direct(|ctx, _| {
                        ctx.eval_module("const = ;", "broken.js")
                    })),
                ),
                (
                    "loadCaller",
                    HostValue::Function(HostFunction::direct(move |ctx, _| {
                        ctx.eval_compiled(&caller_mod)
                    })),
                ),
                (
                    "noop",
                    HostValue::Function(HostFunction::direct(|_, _| Ok(Val::undefined()))),
                ),
            ]
        }
    });

    let (mut sess, init) = rt.session(
        "const caller = loadCaller(); return { broken: () => loadBroken(), invoke: () => caller.invokeHost() };",
        &ProgramOptions::new(),
    );
    init.json().expect("session init");

    // 1. HostCtx::eval_module syntax error must NOT double-prefix "SyntaxError: SyntaxError: ...".
    let syntax_err = sess
        .call("broken", &[])
        .result
        .expect_err("expected syntax error");
    let syntax_msg = syntax_err.message_lossy();
    assert!(
        syntax_msg.starts_with("SyntaxError: "),
        "expected SyntaxError header, got: {syntax_msg}"
    );
    assert!(
        !syntax_msg.contains("SyntaxError: SyntaxError:"),
        "must not double-prefix SyntaxError: {syntax_msg}"
    );

    // 2. Host call inside a named module resolves Call::location() and Diagnostic.location against
    //    that module's source (line 3, col 5 in caller.js, NOT init.js).
    let host_err = sess
        .call("invoke", &[])
        .result
        .expect_err("expected located host error");
    assert_eq!(*seen_loc.lock().unwrap(), Some((3, 5)));
    assert_eq!(host_err.location, Some((3, 5)));
    let host_msg = host_err.message_lossy();
    assert!(
        host_msg.contains("caller.js:3:5"),
        "expected caller.js:3:5 in host error stack, got: {host_msg}"
    );
}
