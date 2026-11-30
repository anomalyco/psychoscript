import { describe, expect, test } from "bun:test";
import { value } from "./run.js";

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
});
