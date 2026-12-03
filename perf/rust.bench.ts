// The Rust implementation's gates, held with strobe. `rust/bench/src/bin/gates.rs` does the work, one gate per run;
// it exits 1 when an absolute gate fails, and prints `gate <name>=<n>` lines that become exact counters here.
//
//   zero-alloc  hot paths (numeric loop, property, closure, array, typed array, method) allocate 0 times per iteration
//   no-leak     a run, a session, a save and a restore give back every byte: 0 bytes grow over 500 lifetimes
//   durable     a session restored from bytes after every call answers as one never stopped; snapshot bytes = base's
//   interp      CPU at most 2% over base
//
//   bunx strobe bench perf/rust.bench.ts --head . --check                                 # absolute gates, once
//   bunx strobe bench perf/rust.bench.ts --head . --check --base origin/dev --noworse count.snapshot.bytes
//   bunx strobe bench perf/rust.bench.ts --base origin/dev --head .                       # timed: CPU verdicts
import { bench, cli, type Context } from "@hona/strobe"

const gates = "./rust/target/release/gates"

/** Runs one gate, fails the run if it failed, and reports its `gate <name>=<n>` lines as `count.<name>`. */
async function gate(ctx: Context<{}>, name: string) {
  const { code, output } = await ctx.exec(`${gates} ${name}`)
  if (code !== 0) throw new Error(`gate ${name} failed:\n${output}`)
  for (const [, metric, value] of output.matchAll(/^gate (\S+)=(\d+)$/gm)) ctx.count(metric, Number(value))
}

export default bench({
  targets: {
    rust: cli(gates, { build: "cd rust && cargo build --release --locked -p psychoscript-bench --bin gates" }),
  },
  cases: {
    "zero-alloc": {
      primary: "cpu.work",
      metrics: ["numeric", "property", "closure", "array", "typed", "method"].map((path) => `count.allocs.${path}`),
      noworse: { "cpu.work": "2%" },
      run: (ctx) => gate(ctx, "zero-alloc"),
    },
    "no-leak": {
      primary: "cpu.work",
      metrics: ["count.leak.bytes"],
      noworse: { "cpu.work": "2%" },
      run: (ctx) => gate(ctx, "no-leak"),
    },
    durable: {
      primary: "cpu.work",
      metrics: ["count.snapshot.bytes"],
      noworse: { "cpu.work": "2%", "count.snapshot.bytes": "0%" },
      run: (ctx) => gate(ctx, "durable"),
    },
    interp: {
      primary: "cpu.work",
      metrics: ["memory.peak"],
      noworse: "2%",
      run: (ctx) => gate(ctx, "interp"),
    },
  },
})
