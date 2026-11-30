import { describe, expect, test } from "bun:test";
import { Runtime } from "../src/index.js";
import { createBuiltins } from "../src/runtime/intrinsics.js";
import { Interpreter } from "../src/runtime/interpreter.js";
import { parseVmSource, value } from "./run.js";

// Slices a program takes with fuel ticked every 1000 instructions: how much fuel it spends, built-in copies included.
const slices = (code: string) => {
  const vm = new Interpreter<never>({ builtins: createBuiltins() }).vm;
  const parsed = parseVmSource(code);
  if (!parsed.ok) throw new Error(parsed.error.message);
  vm.start(parsed.source);
  vm.tripEvery = 1000;
  let count = 0;
  for (let stop = vm.run(); stop.kind !== "done"; stop = vm.run()) count++;
  return count;
};

describe("array fast paths", () => {
  test("Array.from copies a plain array densely and still honors iterator overrides", async () => {
    expect(
      await value(`
        const source = [1, , 3]
        const copy = Array.from(source)
        copy[0] = 9
        const own = [4]
        own[Symbol.iterator] = function* () { yield 5; yield 6 }
        const fromOwn = Array.from(own)
        Array.prototype[Symbol.iterator] = function* () { yield 7 }
        const fromPrototype = Array.from([8])
        return [copy, 0 in copy, 1 in copy, copy[1] === undefined, source[0], fromOwn, fromPrototype]
      `),
    ).toEqual([[9, null, 3], true, true, true, 1, [5, 6], [7]]);
  });

  test("array cursors stay live in loops, destructuring and spread", async () => {
    expect(
      await value(`
        const source = [1, 2]
        const seen = []
        for (const item of source) {
          seen.push(item)
          if (item === 1) source.push(3)
        }
        const [first, second, ...rest] = source
        const copy = [...source]
        function f(...items) { arguments[0] = 9; return [items[0], arguments[0]] }
        return [seen, first, second, rest, copy, f(...source), source]
      `),
    ).toEqual([[1, 2, 3], 1, 2, [3], [1, 2, 3], [1, 9], [1, 2, 3]]);
  });

  test("Array.from of an array costs fuel by its length, and a long one copies in steps", async () => {
    expect(slices("const a = new Array(4096).fill(1); let n = 0; for (let i = 0; i < 100; i++) n += Array.from(a).length; return n")).toBeGreaterThan(40);
    expect(slices("return Array.from(new Array(100_000).fill(1)).length")).toBeGreaterThan(50);
    expect(await value("const a = new Array(5000); a[4999] = 1; const copy = Array.from(a); return [copy.length, 0 in copy, copy[4999]]")).toEqual([5000, true, 1]);
  });

  // Round-trip mode saves the 10M-element array at every slice, which takes longer than the timeout measures.
  test.skipIf(process.env.PSYCHOSCRIPT_ROUNDTRIP === "1")("Array.from of a huge array stops at the timeout", async () => {
    const timed = await Runtime.make({ limits: { timeoutMs: 20 } }).execute("return Array.from(new Array(10_000_000)).length");
    expect(timed).toMatchObject({ ok: false, error: { kind: "TimeoutExceeded" } });
  });

  test("spreading an iterator past the length cap leaves it past the value it read", async () => {
    expect(
      await value(`
        const it = [10, 20, 30].values()
        try { [...new Array(10_000_000), ...it] } catch (e) { return [e.name, it.next().value] }
      `),
    ).toEqual(["RangeError", 20]);
  }, 30_000);
});
