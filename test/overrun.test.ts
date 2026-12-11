import { describe, expect, test } from "bun:test"
import { Effect } from "effect"
import { Host as EffectHost, Runtime as EffectRuntime } from "../src/effect/index.js"
import { Host, Runtime } from "../src/index.js"

// A run can overrun its timeout inside one native step (a built-in or a RegExp) that the VM cannot cut short. The
// step then ends in a microtask, before the timer's task can run, so the run must check the time once more as it ends.

const TIMEOUT = 10
const busy = (ms: number) => {
  const until = performance.now() + ms
  while (performance.now() < until) {}
}
const runtime = Runtime.make({
  limits: { timeoutMs: TIMEOUT },
  globals: () => ({ block: Host.fn(([ms]) => (busy(ms as number), ms)) }),
})
const timedOut = { ok: false, error: { kind: "TimeoutExceeded", message: `Execution timed out after ${TIMEOUT}ms.` } }

const overruns = [
  ["spread", "const b = new Uint8Array(500_000); let n = 0; for (let i = 0; i < 20; i++) n += [...b].length; return n"],
  ["JSON of bytes", "return JSON.stringify(new Uint8Array(300_000)).length"],
  ["sparse slice", "const a = []; a[10_500_000] = 1; return a.slice(1_000_000).length"],
  ["Array.from an array-like", "return Array.from({ length: 2_000_000 }).length"],
  ["RegExp", 'return /^(a+)+$/.test("a".repeat(26) + "b")'],
  ["sync host call", "return block(40)"],
] as const

describe("a run that overruns its timeout in one native step", () => {
  for (const [name, code] of overruns) {
    test(name, async () => {
      expect(await runtime.execute(code)).toMatchObject(timedOut)
    })
  }

  test("a session cell", async () => {
    const session = runtime.experimental.session()
    expect(await session.eval("return JSON.stringify(new Uint8Array(300_000)).length")).toMatchObject(timedOut)
    expect(await session.eval("return block(40)")).toMatchObject(timedOut)
    // The session stays usable, and a cell within its budget succeeds.
    expect(await session.eval("return 1")).toMatchObject({ ok: true, value: 1 })
  })

  test("a resumed run counts the active time it was saved with", async () => {
    const called = Promise.withResolvers<void>()
    const make = (hang: boolean) =>
      Runtime.make({
        limits: { timeoutMs: 300 },
        globals: () => ({
          later: Host.fn(() => (called.resolve(), hang ? new Promise(() => {}) : 1), { type: "async", idempotent: true }),
        }),
      })
    const program = make(true).program("return await later()")
    const running = program.run()
    await called.promise
    const suspended = await program.suspend()
    expect(await running).toBe(suspended)
    if (!("state" in suspended)) throw new Error("expected a suspended run")
    expect(await make(false).resume(suspended.state).run()).toMatchObject({ ok: true, value: 1 })
    const over = structuredClone(suspended.state)
    ;(over.header.budget as { activeMs: number }).activeMs = 400
    expect(await make(false).resume(over).run()).toMatchObject({
      ok: false,
      error: { kind: "TimeoutExceeded", message: "Execution timed out after 300ms." },
    })
  })

test("an overrun body with host work still to interrupt never returns its value", async () => {
    // The timer can fire while slow host work is being interrupted; the body itself was already late.
    const late = EffectRuntime.make({
      limits: { timeoutMs: 30 },
      globals: () => ({
        block: EffectHost.fn(([ms]) => (busy(ms as number), ms)),
        stubborn: EffectHost.fn(() => Effect.never.pipe(Effect.onInterrupt(() => Effect.sleep(80))), { type: "async" }),
      }),
    })
    expect(await Effect.runPromise(late.execute("stubborn(); block(75); return 42"))).toMatchObject({
      ok: false,
      error: { kind: "TimeoutExceeded", message: "Execution timed out after 30ms." },
    })
  })

  test("the caller's own work after the body ends doesn't count", async () => {
    const quick = Runtime.make({ limits: { timeoutMs: 20 } })
    const running = quick.execute("return 1")
    busy(60)
    expect(await running).toMatchObject({ ok: true, value: 1 })
  })

  test("the wall clock moving back doesn't hide an overrun or make the saved time negative", async () => {
    const now = Date.now
    // The clock is set back a second after its first reading.
    let readings = 0
    Date.now = () => now() - (readings++ > 0 ? 1000 : 0)
    try {
      expect(await runtime.execute("return block(40)")).toMatchObject(timedOut)
      readings = 0
      const called = Promise.withResolvers<void>()
      const program = Runtime.make({
        globals: () => ({
          hang: Host.fn(() => (called.resolve(), new Promise(() => {})), { type: "async", idempotent: true }),
        }),
      }).program("await hang()")
      void program.run()
      await called.promise
      const suspended = await program.suspend()
      if (!("state" in suspended)) throw new Error("expected a suspended run")
      expect(suspended.state.header.budget.activeMs).toBeGreaterThanOrEqual(0)
    } finally {
      Date.now = now
    }
  })

  test("an abort during a long synchronous step still interrupts the run", async () => {
    const controller = new AbortController()
    const aborting = Runtime.make({
      limits: { timeoutMs: 1000 },
      globals: () => ({ stop: Host.fn(() => (controller.abort("stop"), busy(20), 1)) }),
    })
    await expect(aborting.execute("return stop()", { signal: controller.signal })).rejects.toMatchObject({
      name: "AbortError",
    })
  })
})
