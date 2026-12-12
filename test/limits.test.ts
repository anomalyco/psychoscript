import { describe, expect, test } from "bun:test"
import { Cause, Deferred, Effect, Exit, Fiber } from "effect"
import { Host, Runtime } from "../src/effect/index.js"
import { DEFAULT_VALUE_DEPTH, MAX_ARRAY_LENGTH, MAX_PENDING_PROMISES, MAX_STRING_LENGTH } from "../src/runtime/limits.js"
import { createBuiltins } from "../src/runtime/intrinsics.js"
import { Arr, Bytes, PromiseObj, type Value } from "../src/runtime/objects.js"
import { tryFastBoundaryOrJson } from "../src/prelude/internal.js"

const runtime = Runtime.make()

const value = async (code: string) => {
  const result = await Effect.runPromise(runtime.execute(code))
  if (!result.ok) throw new Error(`expected success, got ${result.error.kind}: ${result.error.message}`)
  return result.value
}

const failure = async (code: string) => {
  const result = await Effect.runPromise(runtime.execute(code))
  if (result.ok) throw new Error(`expected failure, got value ${JSON.stringify(result.value)}`)
  return result.error.message
}

const S = MAX_STRING_LENGTH
const A = MAX_ARRAY_LENGTH

describe("one built-in cannot build an unbounded value", () => {
  test("strings: repeat, pad, concat, join, +, template, JSON.stringify", async () => {
    expect(await value(`return "x".repeat(${S}).length`)).toBe(S)
    for (const code of [
      `"x".repeat(${S + 1})`,
      `"x".padStart(${S + 1})`,
      `"x".padEnd(${S + 1}, "y")`,
      `"x".repeat(${S}).concat("y")`,
      `["x".repeat(${S}), "y"].join("")`,
      `"x".repeat(${S}) + "y"`,
      `\`\${"x".repeat(${S})}y\``,
      `JSON.stringify("x".repeat(${S}))`,
    ]) {
      expect(await failure(`try { ${code} } catch (e) { throw Error(e.name + ": " + e.message) }`)).toContain(
        "RangeError: Invalid string length",
      )
    }
  })

  // split and matchAll share the same result check but must build ten million items first to reach it,
  // which is too slow for CI; flat() over MAX_ARRAY_LENGTH (10M) elements still needs a 15s budget on Windows.
  test("arrays: constructor, length, Array.from, concat, flat", async () => {
    expect(await value(`return Array(${A}).length`)).toBe(A)
    for (const code of [
      `Array(${A + 1})`,
      `const a = []; a.length = ${A + 1}`,
      `Array.from({ length: ${A + 1} })`,
      `Array(${A}).concat([1])`,
      `[Array(${A}).fill(0), [1]].flat()`,
    ]) {
      expect(await failure(`try { ${code} } catch (e) { throw Error(e.name + ": " + e.message) }`)).toContain(
        "RangeError: Invalid array length",
      )
    }
  }, 15_000)

  // A long sparse array (holes past the cap) can't be copied, filled or spliced out whole, though the parts of it that
  // fit can; bytes as JSON or text that can only be over the string cap are refused.
  test("a sparse array's copies, bytes as JSON or text, joining and splitting past the caps", async () => {
    const sparse = `const a = [1]; a[${A + 500_000}] = 2;`
    const refused = async (code: string, message: string) =>
      expect(await failure(`${sparse} try { ${code} } catch (e) { throw Error(e.name + ": " + e.message) }`)).toContain(message)
    for (const code of [
      "a.slice()",
      "a.slice(-10_000_001)",
      "a.fill(0)",
      "a.toReversed()",
      "a.toSorted()",
      "a.sort()",
      "a.with(0, 1)",
      "a.toSpliced(0, 0)",
      "a.toSpliced(0, 1, 9, 9)",
      "a.splice(0)",
      "a.concat(a)",
      "[1].concat(a)",
      `"x".repeat(${A + 1}).split("")`,
    ]) {
      await refused(code, "RangeError: Invalid array length")
    }
    for (const code of [
      "JSON.stringify(new Uint8Array(1_490_694))",
      "JSON.stringify({ data: [new Uint8Array(2_000_000)] }, null, 2)",
      `new Uint8Array(${S / 2 + 1}).join()`,
      `new Uint8Array(${S / 2 + 1}).toString()`,
      "new Uint8Array(5_000_000).fill(255).toString()",
    ]) {
      await refused(code, "RangeError: Invalid string length")
    }
    // Within the caps the same calls work, and only what is kept of a long sparse array is copied.
    expect(
      await value(
        `${sparse} return [a.slice(-3).length, a.slice(500_000, 600_000).length, a.fill(0, ${A}).length, a.toSpliced(0, 600_000).length, a.splice(-2).length, "xyz".split("", 2), new Uint8Array(${S / 2}).join().length]`,
      ),
    ).toEqual([3, 100_000, A + 500_001, A - 99_999, 2, ["x", "y"], S - 1])
    expect(
      await value("const b = [1, , 3]; b[100_000_000] = 4; return [b.toSpliced(0), b.toSpliced(1, 100_000_000, 'x'), [0, , 2].toSpliced(1, 0, 9)]"),
    ).toEqual([[], [1, "x"], [0, 9, null, 2]])
    // What makes a JSON text other than the bytes' own keys is honored.
    expect(
      await value(
        `const b = new Uint8Array(2_000_000); b.toJSON = () => "own"; Uint8Array.prototype.toJSON = () => "proto"; const c = new Uint8Array(2_000_000); return [JSON.stringify(b), JSON.stringify(c), JSON.stringify(Buffer.alloc(3))]`,
      ),
    ).toEqual(['"own"', '"proto"', '{"type":"Buffer","data":[0,0,0]}'])
  }, 15_000)

  // Deterministic: the copy throws for these bytes itself, before making their keys or any text.
  test("JSON.stringify's copy refuses bytes whose text can only be too long, before making their keys", () => {
    const builtins = createBuiltins()
    const bytes = (length: number) => new Bytes(builtins.Uint8Array, new Uint8Array(length))
    const copy = (value: Value, maxDepth = DEFAULT_VALUE_DEPTH) => tryFastBoundaryOrJson(builtins, value, false, 2048, maxDepth)
    // {"0":0,...} for 1,490,693 bytes is 16,777,207 characters, the most under 2^24; one more byte passes it.
    expect(() => copy(bytes(1_490_694))).toThrow("Invalid string length")
    expect(() => copy(new Arr(builtins.Array, [1, bytes(2_000_000)]))).toThrow("Invalid string length")
    expect(copy(bytes(3))).toEqual({ ok: true, json: { 0: 0, 1: 0, 2: 0 } })
    // A promise after the bytes sends the copy to the prelude walk instead, which fails on the promise first.
    const pending = new PromiseObj(builtins.Promise, 1)
    expect(copy(new Arr(builtins.Array, [bytes(2_000_000), pending]))).toEqual({ ok: false })
    // Bytes at the depth limit fail on their first element's depth, as before.
    expect(() => copy(new Arr(builtins.Array, [bytes(2_000_000)]), 1)).toThrow("maximum depth of 1")
    // The walk never sees the boundary's bytes: they're refused there for another reason.
    expect(() => tryFastBoundaryOrJson(builtins, bytes(2_000_000), true)).toThrow("Uint8Array")
  })

  test("buffers: alloc, allocUnsafe, concat, from array-likes, sparse arrays and strings", async () => {
    expect(await value(`return Buffer.alloc(${A}).length`)).toBe(A)
    for (const code of [
      `Buffer.alloc(${A + 1}, 1)`,
      `Buffer.allocUnsafe(${A + 1})`,
      `Buffer.allocUnsafeSlow(${A + 1})`,
      `Buffer.concat([], ${A + 1})`,
    ]) {
      expect(await failure(`try { ${code} } catch (e) { throw Error(e.name + ": " + e.message) }`)).toContain(
        `RangeError: The argument 'size' is invalid. Received ${A + 1}`,
      )
    }
    for (const code of [
      `const b = Buffer.alloc(${A / 2}); Buffer.concat([b, b, Buffer.of(1)])`,
      `Buffer.concat(Array(1000).fill(Buffer.alloc(${A})))`,
      `Buffer.from({ length: ${A + 1} })`,
      `const a = []; a[50_000_000] = 1; Buffer.from(a)`,
      `const a = []; a[50_000_000] = 1; Buffer.from({ type: "Buffer", data: a })`,
      `const a = []; a[${A}] = Buffer.of(1); Buffer.concat(a)`,
      `Buffer.from("a".repeat(${A + 1}))`,
      `Buffer.from("€".repeat(5_000_000))`,
      `Buffer.from("a".repeat(6_000_000), "utf16le")`,
      `Buffer.from("A".repeat(14_000_000), "base64")`,
    ]) {
      expect(await failure(`try { ${code} } catch (e) { throw Error(e.name + ": " + e.message) }`)).toContain(
        "RangeError: Invalid array length",
      )
    }
  })

  test("promises: too many pending at once, while settled ones do not count", async () => {
    const n = MAX_PENDING_PROMISES
    expect(await value(`for (let i = 0; i < ${n * 2}; i++) Promise.resolve(i); return 1`)).toBe(1)
    expect(
      await failure(
        `try { for (let i = 0; i <= ${n}; i++) new Promise(() => {}) } catch (e) { throw Error(e.name + ": " + e.message) }`,
      ),
    ).toContain("RangeError: Too many pending promises")
    expect(await failure(`await Promise.all(Array(${n + 1}).fill(0).map(() => new Promise(() => {})))`)).toContain(
      "Too many pending promises",
    )
  }, 10_000)

  // Thirty doublings make a text 2^30 times longer than the thirty arrays holding it, built in one native step.
  describe("values that share parts", () => {
    const shared = `let a = [1]; for (let i = 0; i < 30; i++) a = [a, a];`
    const refused = async (code: string) =>
      expect(await failure(`${shared} try { ${code} } catch (e) { throw Error(e.name + ": " + e.message) }`)).toContain(
        "RangeError: Invalid string length",
      )

    test("an array's text", async () => {
      await refused("encodeURIComponent(a)")
      expect(await value(`return encodeURIComponent([[1, [2, 3]], null, undefined, [], [[]], "x"])`)).toBe(
        "1%2C2%2C3%2C%2C%2C%2C%2Cx",
      )
    })

    test("console.log and an uncaught value", async () => {
      await refused("console.log(a)")
      expect(await failure(`${shared} throw a`)).toContain("RangeError: Invalid string length")
    }, 10_000)

    test("console.table with a cell per row and column", async () => {
      await refused(`const rows = []; for (let i = 0; i < 5000; i++) rows.push({ ["k" + i]: i }); console.table(rows)`)
      await refused(
        `const columns = Array.from({ length: 5000 }, (_, i) => "k" + i); console.table(Array(5000).fill({}), columns)`,
      )
    })
  })
})

describe("the host stays in control", () => {
  test("other host work keeps running while one long job runs", async () => {
    // Once the loop starts, the runner yields to the host every millisecond, so the host takes its 20 turns within
    // about 20 slices: at most about a million iterations on a fast machine, far short of the job's 30 million. A job
    // that kept the thread would finish first. Counting turns instead of timing them keeps this independent of how
    // fast the loop runs, and waiting for the start keeps a cold engine's setup out of the count.
    const exit = await Effect.runPromise(
      Effect.gen(function* () {
        const started = yield* Deferred.make<void>()
        const job = yield* Effect.forkChild(
          Runtime.make({
            globals: () => ({ host: { started: Host.fn(() => Deferred.succeed(started, undefined)) } }),
          }).execute(
            `await host.started({}); let t = 0; for (let i = 0; i < 30_000_000; i++) t += i % 3; return t`,
          ),
        )
        yield* Deferred.await(started)
        for (let turn = 0; turn < 20; turn++) yield* Effect.yieldNow
        yield* Fiber.interrupt(job)
        return yield* Fiber.await(job)
      }),
    )
    expect(Exit.isFailure(exit) && Cause.hasInterruptsOnly(exit.cause)).toBe(true)
  })

  // Each case would run for seconds or forever; the timeout must still stop it promptly.
  test.each([
    ["a loop of only built-in calls", `return Iterator.from({ next: Object }).drop(Infinity).next()`],
    [
      "serializing shared references",
      `let a = [0]; for (let i = 0; i < 24; i++) a = [a, a]; return JSON.stringify(a).length`,
    ],
    ["copying out shared references", `let a = [0]; for (let i = 0; i < 24; i++) a = [a, a]; return a`],
    [
      "reporting many unhandled rejections",
      `const a = Array(10_000).fill(0); for (let i = 0; i < 20_000; i++) Promise.reject(a); return 1`,
    ],
    [
      "constructors that only construct",
      `class B { constructor(n) { if (n) { new B(n - 1); new B(n - 1) } } }; new B(40)`,
    ],
    [
      "constructors that only construct with spread",
      `class B { constructor(n) { if (n) { new B(...[n - 1]); new B(...[n - 1]) } } }; new B(40)`,
    ],
    [
      "derived constructors that only construct",
      `class A { constructor(n) { if (n) { new C(n - 1); new C(n - 1) } } }; class C extends A { constructor(n) { super(n) } }; new C(40)`,
    ],
  ])("%s still times out", async (_, code) => {
    const result = await Effect.runPromise(Runtime.make({ limits: { timeoutMs: 100 } }).execute(code))
    expect(result).toMatchObject({ ok: false, error: { kind: "TimeoutExceeded" } })
  })

  test("nesting deeper than the host stack fails cleanly, and the next run is unaffected", async () => {
    expect(await failure(`const f = () => f; f${"()".repeat(100_000)}; return 1`)).toBe(
      "Execution exceeded the maximum nesting depth.",
    )
    expect(await value(`const f = () => f; f${"()".repeat(500)}; return 1`)).toBe(1)
  })
})
