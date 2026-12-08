import { describe, expect, test } from "bun:test"
import { Effect } from "effect"
import {
  type ClockService,
  FixedClock,
  fromBytes,
  Host,
  LiveClock,
  type RandomService,
  Runtime,
  type Snapshot,
  TestClock,
  toBytes,
} from "../src/index.js"
import {
  FixedClock as EffectFixedClock,
  Host as EffectHost,
  LiveClock as EffectLiveClock,
  Runtime as EffectRuntime,
  TestClock as EffectTestClock,
} from "../src/effect/index.js"

// 2024-03-01T12:34:56.789Z
const T = 1_709_296_496_789

const SAMPLES = "const xs = []; for (let i = 0; i < 64; i++) xs.push(Math.random()); return xs;"

const expectOk = (result: Awaited<ReturnType<Runtime["execute"]>>) => {
  expect(result.ok).toBe(true)
  if (!result.ok) throw new Error(`expected ok, got ${result.error.kind}: ${result.error.message}`)
  return result
}

describe("ClockService", () => {
  test("FixedClock controls Date.now(), new Date(), and Date()", async () => {
    const rt = Runtime.make()
    const result = expectOk(
      await rt.execute(
        `
        const d = new Date()
        return [Date.now(), d.getTime(), d.toISOString(), Date(), new Date(Date.now()).getUTCFullYear()]
        `,
        { clock: new FixedClock(T) },
      ),
    )
    expect(result.value).toEqual([
      T,
      T,
      "2024-03-01T12:34:56.789Z",
      "2024-03-01T12:34:56.789Z",
      2024,
    ])
  })

  test("clock values outside the ECMAScript Date range read as Invalid Date", async () => {
    const rt = Runtime.make()
    for (const ms of [Number.MAX_SAFE_INTEGER, Number.POSITIVE_INFINITY, Number.NaN]) {
      const result = expectOk(
        await rt.execute("return [String(Date.now()), String(new Date().getTime()), Date(), String(new Date())]", {
          clock: new FixedClock(ms),
        }),
      )
      expect(result.value).toEqual(["NaN", "NaN", "Invalid Date", "Invalid Date"])
    }
  })

  test("TestClock advances and rewinds only when the host calls set or adjust", async () => {
    const clock = new TestClock(T)
    expect(clock.nowMs()).toBe(T)
    const rt = Runtime.make({
      globals: () => ({
        set: Host.fn(([ms]) => {
          clock.set(Number(ms))
          return null
        }),
        sleep: Host.fn(
          async ([ms]) => {
            await Promise.resolve()
            clock.adjust(Number(ms))
            return null
          },
          { type: "async" },
        ),
      }),
    })
    const result = expectOk(
      await rt.execute(
        `
        const seen = [Date.now(), Date.now()]
        await sleep(250)
        seen.push(Date.now(), new Date().getTime())
        await sleep(1000)
        seen.push(Date.now())
        await sleep(-500)
        seen.push(Date.now())
        set(0)
        seen.push(new Date().toISOString())
        return seen
        `,
        { clock },
      ),
    )
    expect(result.value).toEqual([
      T,
      T,
      T + 250,
      T + 250,
      T + 1250,
      T + 750,
      "1970-01-01T00:00:00.000Z",
    ])
    expect(clock.nowMs()).toBe(0)
  })

  test("console.time, console.timeLog, and console.timeEnd read the run's clock", async () => {
    const clock = new TestClock(T)
    const rt = Runtime.make({
      globals: () => ({
        tick: Host.fn(([ms]) => {
          clock.adjust(Number(ms))
          return null
        }),
      }),
    })
    const result = expectOk(
      await rt.execute(
        `
        console.time("t")
        tick(500)
        console.timeLog("t", "half")
        tick(1000)
        console.timeEnd("t")
        return null
        `,
        { clock },
      ),
    )
    expect(result.logs).toEqual(["t: 500.000ms half", "t: 1.500s"])
  })

  test("custom ClockService object is consulted on every call", async () => {
    let ticks = 0
    const custom: ClockService = {
      nowMs() {
        const current = ticks
        ticks += 10
        return current
      },
    }
    const result = expectOk(
      await Runtime.make().execute("return [Date.now(), Date.now(), new Date().getTime()]", {
        clock: custom,
      }),
    )
    expect(result.value).toEqual([0, 10, 20])
  })

  test("Runtime.make({ clock }) sets the default and per-run clock overrides it", async () => {
    const rt = Runtime.make({ clock: new FixedClock(T) })
    expect(expectOk(await rt.execute("return Date.now()")).value).toBe(T)
    expect(expectOk(await rt.execute("return Date.now()", { clock: new FixedClock(0) })).value).toBe(0)
    // Back to runtime default on the next run (even with built-in reuse).
    expect(expectOk(await rt.execute("return Date.now()")).value).toBe(T)

    const prog = rt.program("return Date.now()", { clock: new FixedClock(12345) })
    const outcome = await prog.run()
    expect(outcome).toMatchObject({ ok: true, value: 12345 })
  })

  test("LiveClock is the default and matches system time", async () => {
    const live = new LiveClock()
    const before = live.nowMs()
    const result = expectOk(await Runtime.make().execute("return Date.now()"))
    const after = live.nowMs()
    const now = result.value as number
    expect(now).toBeGreaterThanOrEqual(before)
    expect(now).toBeLessThanOrEqual(after)

    const explicit = expectOk(await Runtime.make().execute("return Date.now()", { clock: live }))
    expect(explicit.value as number).toBeGreaterThanOrEqual(after)
  })
})

describe("RandomService and randomSeed", () => {
  test("same randomSeed produces identical sequences and different seeds diverge", async () => {
    const rt = Runtime.make()
    const a = expectOk(await rt.execute(SAMPLES, { randomSeed: 42 })).value as Array<number>
    const b = expectOk(await rt.execute(SAMPLES, { randomSeed: 42 })).value as Array<number>
    const bBig = expectOk(await rt.execute(SAMPLES, { randomSeed: 42n })).value as Array<number>
    const c = expectOk(await rt.execute(SAMPLES, { randomSeed: 43 })).value as Array<number>
    const zero = expectOk(await rt.execute(SAMPLES, { randomSeed: 0 })).value as Array<number>

    expect(a).toEqual(b)
    expect(a).toEqual(bBig)
    expect(a).not.toEqual(c)
    expect(a).not.toEqual(zero)

    for (const x of [...a, ...c, ...zero]) {
      expect(x).toBeGreaterThanOrEqual(0)
      expect(x).toBeLessThan(1)
    }
    expect(new Set(a).size).toBe(a.length)
  })

  test("seeded Math.random() matches Rust SplitMix64 + xorshift64 parity vectors", async () => {
    const rt = Runtime.make()
    const code = "return [Math.random(), Math.random(), Math.random(), Math.random(), Math.random()]"
    const vectors: ReadonlyArray<readonly [number | bigint, ReadonlyArray<number>]> = [
      [0, [0.3999198709032238, 0.1829781539519325, 0.07621847789698732, 0.9430844684680401, 0.748451890091627]],
      [7, [0.09337981892588931, 0.6823244541324066, 0.5373776832411233, 0.6670197250453439, 0.24854010759095868]],
      [42, [0.981647092745951, 0.37027144205567675, 0.4073570105249572, 0.5198414669357745, 0.344258200375982]],
      [43, [0.5420197987702966, 0.835578439105989, 0.13649889606987065, 0.8752793780192254, 0.20837312448511158]],
      [
        0xffff_ffff_ffff_ffffn,
        [0.19185531281066937, 0.6958217922951765, 0.9197148938083777, 0.6433343334625886, 0.38388399565298914],
      ],
    ]
    for (const [seed, expected] of vectors) {
      const result = expectOk(await rt.execute(code, { randomSeed: seed }))
      expect(result.value).toEqual(expected)
    }
  })

  test("unseeded default runs diverge", async () => {
    const rt = Runtime.make()
    const a = expectOk(await rt.execute(SAMPLES)).value as Array<number>
    const b = expectOk(await rt.execute(SAMPLES)).value as Array<number>
    expect(a).not.toEqual(b)
  })

  test("custom RandomService works and per-run random / randomSeed override Runtime.make defaults", async () => {
    const steps = (start: number): RandomService => {
      let n = start
      return { next: () => n++ / 8 }
    }

    const perRun = expectOk(
      await Runtime.make().execute("return [Math.random(), Math.random(), Math.random()]", {
        random: steps(1),
      }),
    )
    expect(perRun.value).toEqual([0.125, 0.25, 0.375])

    const rt = Runtime.make({ random: steps(4) })
    expect(expectOk(await rt.execute("return Math.random()")).value).toBe(0.5)
    expect(expectOk(await rt.execute("return Math.random()", { random: steps(1) })).value).toBe(0.125)

    const overriddenWithSeed = expectOk(await rt.execute(SAMPLES, { randomSeed: 42 }))
    const plainSeed = expectOk(await Runtime.make().execute(SAMPLES, { randomSeed: 42 }))
    expect(overriddenWithSeed.value).toEqual(plainSeed.value)

    // Back to runtime default on the next run (verifies reuse does not leak rngState).
    expect(expectOk(await rt.execute("return Math.random()")).value).toBe(0.625)
  })

  test("invalid randomSeed or conflicting random + randomSeed rejects with RangeError", async () => {
    const rt = Runtime.make()
    for (const bad of [Number.NaN, Number.POSITIVE_INFINITY, 1.5]) {
      await expect(rt.execute("return Math.random()", { randomSeed: bad })).rejects.toThrow(RangeError)
    }
    await expect(
      rt.execute("return Math.random()", { random: { next: () => 0.5 }, randomSeed: 42 }),
    ).rejects.toThrow(RangeError)
  })
})

describe("suspend, snapshot, and resume", () => {
  test("suspend -> toBytes -> fromBytes -> resume preserves seeded PRNG sequence", async () => {
    const code = `
      const out = [Math.random(), Math.random(), Math.random()]
      await pause()
      out.push(Math.random(), Math.random(), Math.random(), Date.now())
      return out
    `
    const wholeRt = Runtime.make({
      clock: new FixedClock(T),
      globals: () => ({
        pause: Host.fn(() => null, { type: "async", idempotent: true }),
      }),
    })
    const expected = expectOk(await wholeRt.execute(code, { randomSeed: 7 })).value

    const waiting = Promise.withResolvers<void>()
    const suspendRt = Runtime.make({
      clock: new FixedClock(T),
      globals: () => ({
        pause: Host.fn(
          () => {
            waiting.resolve()
            return new Promise(() => {})
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const program = suspendRt.program(code, { randomSeed: 7 })
    const running = program.run()
    await waiting.promise
    const suspended = await program.suspend()
    await running
    expect(suspended.ok).toBe("suspended")
    if (suspended.ok !== "suspended") throw new Error("expected suspended")

    const bytes = toBytes(suspended.state)
    const resumed = await wholeRt.resume(fromBytes(bytes) as Snapshot).run()
    expect(resumed).toMatchObject({ ok: true, value: expected })
  })

  test("seeded session preserves PRNG sequence across save -> toBytes -> fromBytes -> restore", async () => {
    const rt = Runtime.make({ clock: new FixedClock(T) })
    const whole = rt.experimental.session({ randomSeed: 7 })
    const expected: Array<unknown> = []
    for (let i = 0; i < 6; i++) {
      expected.push(expectOk(await whole.eval("return [Math.random(), Date.now()]")).value)
    }

    const first = rt.experimental.session({ randomSeed: 7 })
    const seen: Array<unknown> = []
    for (let i = 0; i < 3; i++) {
      seen.push(expectOk(await first.eval("return [Math.random(), Date.now()]")).value)
    }
    const bytes = toBytes(first.save())
    const restored = rt.experimental.restore(fromBytes(bytes) as Snapshot)
    for (let i = 0; i < 3; i++) {
      seen.push(expectOk(await restored.eval("return [Math.random(), Date.now()]")).value)
    }
    expect(seen).toEqual(expected)
  })

  test("corrupted rngState in a snapshot rejects with SnapshotError", async () => {
    const waiting = Promise.withResolvers<void>()
    const rt = Runtime.make({
      globals: () => ({
        pause: Host.fn(
          () => {
            waiting.resolve()
            return new Promise(() => {})
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const program = rt.program("Math.random(); await pause(); return Math.random()", { randomSeed: 7 })
    const running = program.run()
    await waiting.promise
    const suspended = await program.suspend()
    await running
    if (suspended.ok !== "suspended") throw new Error("expected suspended")

    const mutated = JSON.parse(new TextDecoder().decode(toBytes(suspended.state))) as {
      records: Array<{ t?: string; f?: Array<unknown> }>
    }
    const vmRec = mutated.records.find((r) => r?.t === "Vm")
    expect(vmRec).toBeDefined()
    // Replace the encoded BigInt rngState with 0n (invalid for xorshift64).
    const idx = vmRec!.f!.findIndex((v) => Array.isArray(v) && v[0] === "b")
    expect(idx).toBeGreaterThanOrEqual(0)
    vmRec!.f![idx] = ["b", "0"]

    await expect(rt.resume(mutated as never).run()).rejects.toMatchObject({ name: "SnapshotError" })
  })

  test("resumed run reads restoring runtime's clock instead of original per-run clock", async () => {
    const T1 = T
    const T2 = T + 86_400_000
    const code = `
      const before = Date.now()
      await pause()
      return [before, Date.now()]
    `
    const waiting = Promise.withResolvers<void>()
    const suspendRt = Runtime.make({
      globals: () => ({
        pause: Host.fn(
          () => {
            waiting.resolve()
            return new Promise(() => {})
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const program = suspendRt.program(code, { clock: new FixedClock(T1) })
    const running = program.run()
    await waiting.promise
    const suspended = await program.suspend()
    await running
    expect(suspended.ok).toBe("suspended")
    if (suspended.ok !== "suspended") throw new Error("expected suspended")

    const restoreRt = Runtime.make({
      clock: new FixedClock(T2),
      globals: () => ({
        pause: Host.fn(() => null, { type: "async", idempotent: true }),
      }),
    })
    const resumed = await restoreRt.resume(fromBytes(toBytes(suspended.state)) as Snapshot).run()
    expect(resumed).toMatchObject({ ok: true, value: [T1, T2] })
  })

  test("resuming a seeded run on a runtime with custom random uses the restoring runtime's random", async () => {
    const code = `
      const before = Math.random()
      await pause()
      return [before, Math.random(), Math.random()]
    `
    const waiting = Promise.withResolvers<void>()
    const suspendRt = Runtime.make({
      globals: () => ({
        pause: Host.fn(
          () => {
            waiting.resolve()
            return new Promise(() => {})
          },
          { type: "async", idempotent: true },
        ),
      }),
    })
    const program = suspendRt.program(code, { randomSeed: 7 })
    const running = program.run()
    await waiting.promise
    const suspended = await program.suspend()
    await running
    expect(suspended.ok).toBe("suspended")
    if (suspended.ok !== "suspended") throw new Error("expected suspended")

    let calls = 0
    const restoreRt = Runtime.make({
      random: { next: () => ++calls / 8 },
      globals: () => ({
        pause: Host.fn(() => null, { type: "async", idempotent: true }),
      }),
    })
    const resumed = await restoreRt.resume(fromBytes(toBytes(suspended.state)) as Snapshot).run()
    expect(resumed).toMatchObject({
      ok: true,
      value: [0.09337981892588931, 0.125, 0.25],
    })
  })
})

describe("Effect API parity", () => {
  test("psychoscript/effect exports clocks and supports clock, random, and randomSeed", async () => {
    expect(EffectLiveClock).toBe(LiveClock)
    expect(EffectFixedClock).toBe(FixedClock)
    expect(EffectTestClock).toBe(TestClock)

    const clock = new EffectTestClock(T)
    const rt = EffectRuntime.make({
      clock: new EffectFixedClock(0),
      globals: () => ({
        step: EffectHost.fn(([ms]) =>
          Effect.sync(() => {
            clock.adjust(Number(ms))
            return null
          }),
        ),
      }),
    })

    const res = await Effect.runPromise(
      rt.execute(
        "const a = Date.now(); step(500); return [a, Date.now(), Math.random(), Math.random()]",
        { clock, randomSeed: 42 },
      ),
    )
    expect(res).toMatchObject({
      ok: true,
      value: [T, T + 500, 0.981647092745951, 0.37027144205567675],
    })

    const progOutcome = await Effect.runPromise(
      rt.program("return [Date.now(), Math.random()]", { random: { next: () => 0.25 } }).run(),
    )
    expect(progOutcome).toMatchObject({ ok: true, value: [0, 0.25] })
  })

  test("session cell APIs only accept cell options (clock/random/randomSeed belong on session creation)", async () => {
    const rt = Runtime.make()
    const session = rt.experimental.session({ clock: new FixedClock(T), randomSeed: 7 })
    expect(expectOk(await session.eval("return [Date.now(), Math.random()]")).value).toEqual([T, 0.09337981892588931])

    // Compile-time check: per-cell eval/program reject clock, random, and randomSeed.
    const _typecheck = (
      s: Runtime.Session,
      es: EffectRuntime.Session,
    ) => {
      // @ts-expect-error clock is configured on session creation, not per cell
      void s.eval("return Date.now()", { clock: new FixedClock(T) })
      // @ts-expect-error random is configured on session creation, not per cell
      void s.eval("return Math.random()", { random: { next: () => 0.5 } })
      // @ts-expect-error randomSeed is configured on session creation, not per cell
      void s.program("return Math.random()", { randomSeed: 42 })
      // @ts-expect-error clock is configured on session creation, not per cell
      void es.eval("return Date.now()", { clock: new EffectFixedClock(T) })
      // @ts-expect-error randomSeed is configured on session creation, not per cell
      void es.program("return Math.random()", { randomSeed: 42 })
    }
    expect(typeof _typecheck).toBe("function")
  })
})
