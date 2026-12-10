# Value labels (Rust only)

Labels let a host mark values that come from it, follow them through everything the program computes from them,
and decide what happens when one of them would steer the program. They serve two kinds of host:

- **Pending and provenance** (an infrastructure tool): a resource's output that doesn't exist yet is a placeholder
  labeled `pending:<ref>`; an output that exists is labeled with where it came from. Whatever the program builds
  from them (```${bucket.arn}/*```, `name + "-logs"`, a record holding them) still says so when it reaches the next
  resource, and a branch on a pending value can stop the run there (a cut).
- **Secrecy and integrity** (code mode): a secret or untrusted result is labeled; the host sees the labels on every
  argument and result that carries them, and refuses control flow it doesn't trust.

Labels are opaque to the VM: it keeps sets of them and unions them. What a label means, and which decisions are
allowed, is the host's.

## Turning it on

Labels are behind the `labels` feature of the `psychoscript` crate, and then off for a runtime until it turns them on:

```toml
psychoscript = { version = "...", features = ["labels"] }
```

```rust
use psychoscript::{Decision, DecisionKind, Failure, HostFunction, HostValue, Labels, Runtime};

let runtime = Runtime::make()
    .labels(|d: &Decision| {
        if d.labels.any_prefixed("pending:") {
            return Err(Failure::new("Cut", format!("{:?} on a value known after apply", d.kind)));
        }
        Ok(())
    })
    .globals(|_| [(
        "bucketArn",
        HostValue::from(HostFunction::new(|_, _| {
            HostValue::from("").labeled(Labels::new(["pending:bucket.arn"]))
        })),
    )]);
```

Without the feature the crate builds as if labels didn't exist: none of the code below is compiled, and the
dispatch loop is the same, instruction for instruction (the callgrind gate below). With the feature, a runtime that
doesn't call `Runtime::labels` makes no labeled value; its only cost is the code being there (see Performance).

## API

| What | Where |
|---|---|
| A label, a set of them | `Label` (an `Arc<str>`; encode ids or small payloads in it), `Labels` (sorted, deduplicated: `new`, `iter`, `contains`, `any_prefixed`, `union`, `retain`) |
| Turn labels on, with the hook | `Runtime::labels(hook)`, `hook: Fn(&Decision) -> Result<(), Failure>` |
| A host function's result with labels, anywhere in it | `HostValue::Labeled(Box<HostValue>, Labels)`, made with `HostValue::labeled(labels)` (never nested) |
| Labels on what a host function gets | each labeled value of its arguments arrives as `HostValue::Labeled`, wherever it is; `labels()` (its own), `unlabeled()`, `all_labels()` (its own and everything it holds) |
| Explicit declassification | `HostValue::declassify(pick)`: the labels `pick` chooses taken off the value and all it holds. A host function the program calls to declassify returns that. For a direct function (`HostFunction::direct`), `HostCtx::labels`, `HostCtx::label` and `HostCtx::unlabel` work on the program's value in place |
| A direct function's view | `HostCtx`'s methods read a labeled value as the value itself (`text`, `bytes`, `keys`, `is_array`, a call of it, a write to it); what `get`, `get_index` and `for_each_own` read from a labeled object carries its labels, as in the program. `Val`'s own methods don't see through labels |
| The decision | `Decision { kind, labels, location, module, detail }`: `location` is the 1-based line and column, as `Call::location` gives it, in the named module `module` (`Session::eval_module`, `HostCtx::eval_module`) or, when that is `None`, the program; `detail` names the built-in for `DecisionKind::Builtin` |

A `Failure` from the hook is thrown where the decision is, as a host function's `Failure` is (`Host.fail`): the
program can catch it, and uncaught it ends the run with its kind and message. The program's own `try` can swallow it;
a host that must know about every refusal remembers it in the hook.

A runtime without labels refuses a labeled host value (a `TypeError` at the call), so a host can't lose labels it means
the program to keep.

## What carries labels

A derived value carries the union of the labels of what it was derived from. "Labeled" below means: with the labels of
the operands.

| The program does | Result |
|---|---|
| Arithmetic, `-x`, `++`/`--`, bitwise operators, `**` | labeled |
| `+` with text, template literals, `String(x)`, ```${x}``` | labeled text |
| `===`, `!==`, `==`, `<` and the other comparisons, `in`, `instanceof` | labeled boolean |
| `!x`, `typeof x` | labeled |
| `o.k`, `o[i]` with a plain key, `.length` | the member, with the labels of `o` (a member stored labeled keeps its own too) |
| A method call on a labeled value (`s.toUpperCase()`) | the built-in method runs on the value; its result is labeled. A built-in method found through the value's prototype is not itself labeled; an own member of a labeled object is |
| Writing through a labeled object (`o.k = v`) | the write reaches the object; what is stored keeps its own labels |
| Storing a labeled value (in an object, an array, a Map, a closure) | kept with its labels |
| Destructuring (`const { a } = o`, `const [x, y] = arr`) | each binding labeled |
| Object spread and rest (`{ ...o }`) | each copied value labeled |
| `JSON.stringify` around labeled values, at any depth | labeled text |
| `JSON.parse` of labeled text | a labeled object: what is read from it is labeled |
| `Number(x)`, `parseInt`, `Math.*`, the `String.prototype` and `Number.prototype` methods, `encodeURIComponent`, `Object.keys/values/entries`, `Array.isArray` | labeled |
| `arr.join`, `includes`, `indexOf`, `slice`, `concat`, `flat`, `at` on a labeled array or one holding labeled values | labeled |
| `push`, `unshift`, `fill`, `splice`, `Array.of`, `Promise.resolve` and the other promise functions | store their arguments with their labels |
| `filter`, `find`, `some`, `every`, `findIndex` whose callback returns labeled values | the result is labeled |
| A host function's argument | crosses as `HostValue::Labeled` |
| The program's result | crosses as data without labels once the hook allows it (`DecisionKind::Result`) |

## What asks the hook

A labeled value that decides control flow asks the hook before it does. Allowed, the program goes on with the value
itself; refused, the failure is thrown there.

| The program does | `DecisionKind` |
|---|---|
| `if`, `?:`, a loop test (`while`, `for`, `do`), a `switch` case, a fused comparison and jump | `Branch` |
| `&&`, `\|\|` | `Logical` |
| `??`, `?.`, a default value (`(a = 1) => a`, `const { a = 1 } = o`) | `Nullish` |
| `for-of`, `for-in`, `yield*`, a spread (`[...arr]`, `f(...arr)`), a rest element, a callback built-in (`map`, `forEach`, `reduce`, ...) on a labeled array | `Iterate` |
| `o[k]`, `o[k] = v`, `delete o[k]`, a computed key in a literal or class, with `k` labeled | `Key` |
| `Map`/`Set`/`WeakMap`/`WeakSet` `get`, `set`, `has`, `delete`, `add` with a labeled key | `MapKey` |
| Calling or `new`-ing a labeled function, `call`/`apply`/`bind` of one | `Callee` |
| `throw` of a labeled value | `Throw` |
| `sort` of labeled values, or with a comparator that returns one | `Sort` |
| A built-in with no label semantics given a labeled value, `console.*` with one anywhere in its arguments | `Builtin` (`detail` names it) |
| The program's result holds labeled values | `Result` |

Implicit flows the hook allows are the host's: the VM doesn't keep a label on the program counter, so a value assigned
under an allowed branch is not labeled by it. A host that wants no implicit flow refuses the decision.

## Failing closed

- Every built-in has a class (`label_vm.rs`, `class_of`): what it does with a labeled receiver and arguments. One with
  no class asks the hook (`DecisionKind::Builtin`); allowed, it runs on the values and its result carries all their
  labels.
- A labeled value a built-in meets inside its arguments, through the VM's conversions (to text, a number, a key, a
  comparison, truthiness), labels the built-in's result, in the call or in each step of its native frame.
- Outside a built-in, a conversion that meets a labeled value where no instruction expects one doesn't drop it: the
  instruction fails with a located `TypeError` ("... doesn't take a labeled value"). So does a conversion of a labeled
  object that would call the program (its own `valueOf`, `toString`, getters in a spread), which would see the value
  without its labels.
- A labeled function passed as a callback to a built-in is not callable (`TypeError`).

## Snapshots

Labeled values and the run's label sets are part of its saved state: they survive `program.suspend()`,
`to_bytes`/`from_bytes` and resume, and the hook (host configuration) is the resuming runtime's. A state saved with
labels on refuses to resume in a runtime without them. `snapshot::FORMAT` is 5.

## Rust only

The TypeScript reference has no labels. They are a Rust embedder feature, like `Limits::max_heap_bytes`: no
conformance recording turns them on, and the parity and recording suites run without them. Their tests are
`crates/psychoscript/tests/labels.rs` (`cargo test -p psychoscript --features labels --test labels`, also with
`PSYCHOSCRIPT_ROUNDTRIP=1` and `PSYCHOSCRIPT_GC_STRESS=1`).

## Performance

Instructions retired (callgrind) on the 9 standard programs, against `dev`:

- Without the feature: the same, within 0.01% (`scripts/callgrind-gate.sh`).
- With the feature and labels off: +0.3% to +6.1%. The most is `array-callbacks`, whose built-ins step a native
  frame per callback; the labeled paths themselves are out of line, behind type checks the fast paths already make.
- With labels on and no labeled value in the run: +0.3% to +6.5%. Until a run holds its first labeled value its
  built-ins run as with labels off; from then on each takes its label class.
- A program that derives everything from two labeled host values (`bench/examples/labels_bench.rs`, 20,000 rounds of
  templates, arithmetic, `toUpperCase`, objects and `JSON.stringify`): +52% over the same program with plain values.

`psychoscript-bench --labels` (with its `labels` feature) runs the standard programs with labels on.

## Known gaps

- No program-counter label: implicit flows are only as safe as the hook's refusals (above).
- Built-ins called through program code that runs inside a built-in (a program getter or `toString` a built-in
  calls) collect labels for the outer built-in's result rather than failing closed.
- A labeled promise is awaited as a plain value; `await` of a promise for a labeled value works.
- Error messages and `console` output show a labeled value's text once allowed; they carry no labels.
- `typeof` of a labeled value is labeled, so a type test on a pending value asks the hook.
- A key the hook allowed (`o[k]` with `k` labeled) labels the member read with the key's labels, but `o[k] += 1`
  (which converts the key once) reads it without them.
- Label sets are interned for the life of a run and never collected.
- The hook allows or refuses; it can't answer a decision (take a branch without reading the value), which a host
  that previews both outcomes of a branch on a value it doesn't know yet would need.
- A decision carries labels, not the value or the operation that made it: a host can't tell `if (x)` from
  `if (x !== null)`, or a string with text around a labeled part from the part alone.
- Derivations never ask the hook: arithmetic, string methods and conversions carry labels silently. A host that must
  refuse a derivation finds it where the value reaches it.
- Labels say that a string holds a labeled part, not where.
- A built-in already running when a run's first labeled value appears (see Performance) runs on without its label
  class: it carries values through, and a conversion of a labeled one fails closed.
- With the feature, `HostValue` has a variant more: an exhaustive `match` on it in another crate of the same build
  needs a wildcard arm.
