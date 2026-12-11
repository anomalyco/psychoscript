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
| `numeric-loop` | 4.22 | 3.33 | 3.73 | 0.79x | 0.88x | 1.12x |
| `closure-recursion` | 1.30 | 1.18 | 1.20 | 0.91x | 0.92x | 1.01x |
| `array-callbacks` | 8.95 | 7.48 | 7.40 | 0.84x | 0.83x | 0.99x |
| `promise-fan-out` | 0.86 | 0.72 | 0.75 | 0.83x | 0.86x | 1.03x |
| `tool-fan-out` | 0.49 | 0.18 | 0.24 | 0.37x | 0.50x | 1.35x |
| `json-round-trip` | 8.36 | 7.51 | 7.27 | 0.90x | 0.87x | 0.97x |
| `generator-iteration` | 1.21 | 1.03 | 1.02 | 0.85x | 0.85x | 0.99x |
| `string-building` | 3.22 | 2.87 | 2.84 | 0.89x | 0.88x | 0.99x |
| `map-set-ops` | 4.63 | 3.47 | 3.39 | 0.75x | 0.73x | 0.98x |
| `typed-fill` | 20.63 | 18.69 | 18.72 | 0.91x | 0.91x | 1.00x |
| `typed-matrix` | 23.23 | 20.33 | 19.92 | 0.88x | 0.86x | 0.98x |
| `vertex-transform` | 10.49 | 7.83 | 7.98 | 0.75x | 0.76x | 1.02x |
| `host-bytes` | 1.15 | 0.73 | 0.83 | 0.63x | 0.72x | 1.14x |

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
| Rust `embed` | 2.49 | 2.40 | 2.85 | 4.36 |
| Blood Native CLI | 2.37 | 2.06 | 2.60 | 3.45 |
| Rust + Blood C11 `.dylib` (`embed_blood`) | 2.61 | 2.44 | 2.98 | 3.91 |

## 3. Peak RSS per Benchmark Case (MiB, `/usr/bin/time -l`)

| Benchmark | Rust (MiB) | Blood Native (MiB) | Blood C-ABI (MiB) |
|---|---:|---:|---:|
| `numeric-loop` | 4.72 | 3.66 | 4.11 |
| `closure-recursion` | 4.77 | 3.66 | 4.22 |
| `array-callbacks` | 7.73 | 5.48 | 6.03 |
| `promise-fan-out` | 8.47 | 7.69 | 8.20 |
| `tool-fan-out` | 7.00 | 4.47 | 5.00 |
| `json-round-trip` | 14.95 | 19.61 | 20.03 |
| `generator-iteration` | 4.83 | 3.83 | 4.36 |
| `string-building` | 7.95 | 11.19 | 11.67 |
| `map-set-ops` | 8.05 | 6.16 | 6.80 |
| `typed-fill` | 5.48 | 4.25 | 4.70 |
| `typed-matrix` | 5.16 | 3.86 | 4.31 |
| `vertex-transform` | 5.19 | 3.94 | 4.36 |
| `host-bytes` | 5.42 | 4.08 | 4.50 |

## 4. Artifact Sizes & Build Store Footprint

| Artifact | Unstripped | Stripped |
|---|---:|---:|
| `blood/bin/libpsychoscript_blood.dylib` (`--cdylib`) | 4.30 MiB (4,508,992 B) | 3.03 MiB (3,176,896 B) |
| `blood/bin/psychoscript-blood` (native Blood CLI) | 2.62 MiB (2,743,776 B) | 2.62 MiB (2,743,792 B) |
| `blood/crates/psychoscript-blood/target/release/examples/embed_blood` (Rust FFI host binary) | 0.59 MiB (614,624 B) | 0.47 MiB (493,640 B) |
| `rust/target/release/examples/embed` (Rust `psychoscript`) | 12.61 MiB (13,220,208 B) | 11.67 MiB (12,239,464 B) |
| `rust/target/release/psychoscript-bench` (Rust bench binary) | 12.73 MiB (13,348,736 B) | 11.77 MiB (12,339,368 B) |
| `libpsychoscript.rlib` (Rust release rlib) | 25.49 MiB (26,729,320 B) | n/a |
| Blood `.blood/` store footprint | 493M | — |
| Rust `target/` footprint (debug + release) | 464M | — |
