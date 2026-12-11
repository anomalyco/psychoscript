# Rust `psychoscript` vs Blood `psychoscript` (`--cdylib`) Benchmark Comparison
Measured on `m5.lan (Darwin arm64)`.
- **Methodology**: 1 untimed warmup checking result value + **11 timed iterations median** (matching `rust/bench/compare.sh`); cold start = **20 runs median** after 1 warmup (`return 1`); Peak RSS via `/usr/bin/time -l` on 1 warmup run (`--iterations 0`).
- **Three columns**:
  1. **Rust `psychoscript`** (`rust/target/release/psychoscript-bench`)
  2. **Blood Native** (`blood/bin/psychoscript-blood` — pure Blood, zero C-ABI crossing)
  3. **Blood C11 `.dylib` (Rust FFI)** (`blood/crates/psychoscript-blood/target/release/examples/bench_blood_ffi` dynamically linked to `libpsychoscript_blood.dylib`)

## 1. Runtime Benchmarks (Median of 11 Iterations, ms)

| Benchmark | Rust (ms) | Blood Native (ms) | Blood C-ABI (ms) | Blood Native / Rust | Blood C-ABI / Rust | C-ABI / Native |
|---|---:|---:|---:|---:|---:|---:|
| `numeric-loop` | 4.30 | 3.65 | 3.74 | 0.85x | 0.87x | 1.02x |
| `closure-recursion` | 1.35 | 1.21 | 1.18 | 0.90x | 0.88x | 0.97x |
| `array-callbacks` | 8.84 | 5.76 | 5.85 | 0.65x | 0.66x | 1.02x |
| `promise-fan-out` | 0.93 | 0.75 | 0.75 | 0.80x | 0.81x | 1.01x |
| `tool-fan-out` | 0.50 | 0.19 | 0.25 | 0.38x | 0.50x | 1.34x |
| `json-round-trip` | 8.64 | 7.24 | 7.27 | 0.84x | 0.84x | 1.00x |
| `generator-iteration` | 1.14 | 1.01 | 0.99 | 0.89x | 0.87x | 0.98x |
| `string-building` | 3.05 | 2.75 | 2.79 | 0.90x | 0.92x | 1.02x |
| `map-set-ops` | 4.49 | 3.29 | 3.32 | 0.73x | 0.74x | 1.01x |
| `typed-fill` | 20.20 | 15.91 | 16.27 | 0.79x | 0.81x | 1.02x |
| `typed-matrix` | 21.55 | 18.65 | 18.40 | 0.87x | 0.85x | 0.99x |
| `vertex-transform` | 9.49 | 7.05 | 7.12 | 0.74x | 0.75x | 1.01x |
| `host-bytes` | 1.05 | 0.68 | 0.76 | 0.65x | 0.73x | 1.13x |

### Result Value Verification

| Benchmark | Rust Value | Blood Native Value | Blood C-ABI Value | Exact Parity |
|---|---|---|---|---|
| `numeric-loop` | `145003` | `145003` | `145003` | YES |
| `closure-recursion` | `17711` | `17711` | `17711` | YES |
| `array-callbacks` | `[1666633334, 2, 99992]` | `[1666633334, 2, 99992]` | `[1666633334, 2, 99992]` | YES |
| `promise-fan-out` | `5000` | `5000` | `5000` | YES |
| `tool-fan-out` | `1000` | `1000` | `1000` | YES |
| `json-round-trip` | `726380` | `726380` | `726380` | YES |
| `generator-iteration` | `1249975000` | `1249975000` | `1249975000` | YES |
| `string-building` | `258889` | `258889` | `258889` | YES |
| `map-set-ops` | `161996000` | `161996000` | `161996000` | YES |
| `typed-fill` | `25004250000` | `25004250000` | `25004250000` | YES |
| `typed-matrix` | `-2500` | `-2500` | `-2500` | YES |
| `vertex-transform` | `81.15693980455399` | `81.15693980455399` | `81.15693980455399` | YES |
| `host-bytes` | `989211` | `989211` | `989211` | YES |

## 2. Cold Start (`return 1`, Median of 20 Runs)

| Runtime | Median (ms) | Min (ms) | Max (ms) | Peak RSS (MiB) |
|---|---:|---:|---:|---:|
| Rust `embed` | 2.52 | 2.28 | 2.79 | 4.36 |
| Blood Native CLI | 2.27 | 2.03 | 2.54 | 3.34 |
| Rust + Blood C11 `.dylib` (`embed_blood`) | 2.41 | 2.19 | 2.76 | 3.70 |

## 3. Peak RSS per Benchmark Case (MiB, `/usr/bin/time -l`)

| Benchmark | Rust (MiB) | Blood Native (MiB) | Blood C-ABI (MiB) |
|---|---:|---:|---:|
| `numeric-loop` | 4.70 | 3.58 | 3.91 |
| `closure-recursion` | 4.78 | 3.58 | 3.95 |
| `array-callbacks` | 7.73 | 5.31 | 5.66 |
| `promise-fan-out` | 8.50 | 7.45 | 7.86 |
| `tool-fan-out` | 7.00 | 4.20 | 4.64 |
| `json-round-trip` | 14.98 | 19.39 | 19.69 |
| `generator-iteration` | 4.81 | 3.69 | 4.03 |
| `string-building` | 7.94 | 10.97 | 11.33 |
| `map-set-ops` | 8.00 | 5.89 | 6.31 |
| `typed-fill` | 5.45 | 4.02 | 4.42 |
| `typed-matrix` | 5.14 | 3.62 | 4.06 |
| `vertex-transform` | 5.20 | 3.66 | 4.09 |
| `host-bytes` | 5.47 | 3.75 | 4.16 |

## 4. Artifact Sizes & Build Store Footprint

| Artifact | Unstripped | Stripped |
|---|---:|---:|
| `blood/bin/libpsychoscript_blood.dylib` (`--cdylib`) | 3.69 MiB (3,865,776 B) | 2.57 MiB (2,695,408 B) |
| `blood/bin/psychoscript-blood` (native Blood CLI) | 2.22 MiB (2,329,888 B) | 2.22 MiB (2,329,904 B) |
| `blood/crates/psychoscript-blood/target/release/examples/embed_blood` (Rust FFI host binary) | 0.59 MiB (614,000 B) | 0.47 MiB (493,512 B) |
| `rust/target/release/examples/embed` (Rust `psychoscript`) | 12.61 MiB (13,220,208 B) | 11.67 MiB (12,239,464 B) |
| `rust/target/release/psychoscript-bench` (Rust bench binary) | 12.73 MiB (13,348,736 B) | 11.77 MiB (12,339,368 B) |
| `libpsychoscript.rlib` (Rust release rlib) | 25.49 MiB (26,729,320 B) | n/a |
| Blood `.blood/` store footprint | 1.0G | — |
| Rust `target/` footprint (debug + release) | 464M | — |
