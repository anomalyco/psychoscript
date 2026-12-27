# PsychoScript (Blood)

Pure-Blood implementation of the PsychoScript ECMAScript bytecode compiler, VM, garbage collector, durable snapshot engine, native CLI, and C11 shared library (`libpsychoscript_blood`), plus a standalone Rust FFI embedder (`crates/psychoscript-blood`).

See [`ARCHITECTURE.md`](./ARCHITECTURE.md) for the design, workspace package split (`ps` core with `caps: [.Clock]` and zero FFI, `psychoscript.host`, `psychoscript.ffi`, and `psychoscript-cli`), runtime invariants, native Blood API, and C11 ABI contract.

## Prerequisites

- **Blood compiler**: `blood 0.0.23` (self-hosted) in `PATH` with its bundled `std-store` (Linux, macOS, and Windows x64).
- **Blood packages** come from the compiler release. Run `blood pkg fetch` in this directory to verify `regex` against [package.lock](./package.lock). With a warm package cache, use `blood pkg fetch --offline`. The build no longer reads `BLOOD_REPO` or stages `pkg/regex` and its test dependency `pkg/verify`. Blood owns their tests.
- **C11 compiler** (for the C smoke test): `cc` / `clang` / `gcc` with POSIX threads on Linux/macOS; LLVM `clang` + `lld-link` with MSVC C++ Build Tools and the Windows SDK on Windows x64 (set `BLOOD_CC` to `clang.exe`, and run `./build.sh` from Git Bash).
- **Rust toolchain** (optional, for the FFI embedder): Rust `1.99.1` (`cargo`, matching `crates/psychoscript-blood/Cargo.toml`).

## Using the core from Blood

The package name changed from `psychoscript` to `ps`. Its Git subdirectory remains `blood/psychoscript`. Grant `Clock` and provide a clock layer in the caller. The core needs no FFI, host package or terminal access. Consumers should pin Blood 0.0.23 and check their own `package.lock` for the same `regex` commit and hash as this workspace.

To test a revision from the repository root, run the following in a shell with Git and Blood 0.0.23.
It creates a separate consumer and an empty package cache in a temporary directory. It tests the
committed revision, so commit local edits first.

```sh
repo=$(git rev-parse --show-toplevel)
rev=$(git rev-parse HEAD)
dir=$(mktemp -d)
(
    set -eu
    mkdir "$dir/consumer"
    cd "$dir/consumer"
    export BLOOD_PKG_CACHE="$dir/cache"
    cat > package.blood <<EOF
Package {
    name: "probe"
    toolchain: "0.0.23"
    entry: "probe.main"
    deps: [Dep { name: "ps", source: .Git { url: "file://$repo", rev: "$rev", path: "blood/psychoscript" }, caps: [.Clock] }]
    caps: [.Clock]
}
EOF
    cat > main.blood <<'EOF'
namespace probe

pub fn main() -> u8 {
    provide { std.sys.Clock.Live, ps.NoOs, ps.NoHost, ps.NoCodeStore, ps.InternalSecrets } {
        let rt = ps.rt_new()
        let out = ps.rt_eval(mut rt, "return /^test$/.test('test') ? 42 : 0")
        if out.ok && out.value_json == "42" { 0u8 } else { 1u8 }
    }
}
EOF
    blood pkg lock
    blood pkg fetch
    blood load --stage-only .
    blood check --frozen
    blood build probe.main --frozen -o ./probe
    ./probe
)
```

Callers that used `rt_write_outcome_line` now write `ps.rt_outcome_json(mut rt)` and a newline themselves. The borrowed JSON belongs to the runtime. A suspended envelope shows one pending call. Use `ps.rt_pending_calls_json(rt)` for the complete batch.

## Build

From `blood/`:

```sh
./build.sh
```

This fetches the locked `regex` package, stages the Blood workspace (`blood load --stage-only .`), and builds:

- `bin/libpsychoscript_blood.{dylib,so}` (macOS/Linux) or `bin/psychoscript_blood.{dll,lib}` (Windows x64): C11 shared library exporting the 34 public `ps_*` ABI entry points (plus 11 internal `ps__inner_*` trap-guard wrappers)
- `bin/psychoscript_blood.h`: generated C11 header
- `bin/psychoscript-blood` (`bin/psychoscript-blood.exe` on Windows): native Blood CLI (`--eval`, `--file`, `--bench`, `--bench-compiled`, `--fuzz`, `--bench-plan-cache`, `--bench-label-plan`)

On macOS, `blood build` ad-hoc signs both the executable and `--cdylib` outputs directly during linking.

Pass `--smoke` to also compile and run the standalone C11 smoke test (`examples/c_smoke.c`):

```sh
./build.sh --smoke
```

## Tests

### Blood workspace & unit tests

From `blood/`:

```sh
./psychoscript/deps.sh
blood load --stage-only .
blood check --all-errors psychoscript/src/ psychoscript/host/src/ psychoscript/ffi/src/ psychoscript-cli/src/
blood test psychoscript/src/ psychoscript/host/src/ psychoscript/ffi/src/
```

To run the linter:

```sh
blood lint psychoscript/src/ psychoscript/host/src/ psychoscript/ffi/src/ psychoscript-cli/src/
```

With runtime memory scrubbing and allocator cache disabled:

```sh
BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 blood test psychoscript/src/ psychoscript/host/src/ psychoscript/ffi/src/
```

### C11 smoke test

Exercises the `ps_*` C11 ABI entry points, handle hygiene, host callbacks, zero-copy typed-array lending, limits, suspend/snapshot/restore, sessions, multi-threaded handle safety, `--cdylib` trap isolation, labels, `psychoscript-std`, plan mode, module hooks, interrupts, and `>64 KiB` thread-local replies:

```sh
./build.sh --smoke
```

### Rust FFI embedder (`crates/psychoscript-blood`)

Build the Blood library with `./build.sh` first, then run from `blood/crates/psychoscript-blood/`:

```sh
cargo test --test parity
cargo test --test conformance
```

Pass `CONFORMANCE_REPORT=1` (with `-- --nocapture`) to print the per-family conformance scorecard against `rust/conformance/cases/`.

## Benchmarks

To compare Rust `psychoscript`, Blood native CLI (`bin/psychoscript-blood`), and Blood over the C11 FFI (`crates/psychoscript-blood`):

```sh
# 1. Build Blood native CLI and C11 shared library
./build.sh

# 2. Build Rust FFI benchmark & embedder examples
(cd crates/psychoscript-blood && cargo build --release --examples)

# 3. Build Rust reference benchmark & embedder (from ../rust)
(cd ../rust && cargo build --release -p psychoscript-bench --bin psychoscript-bench --example embed)

# 4. Run 3-column comparison
python3 benchmarks/run_comparison.py
```

See [`benchmarks/COMPARISON.md`](./benchmarks/COMPARISON.md) for recorded results.