import { describe, expect, test } from "bun:test"
import { execute, runProgram } from "./run.js"

// Round trips use fresh runtimes, so overrides made before a resume are observed only through the restored heap.
const resumable = (code: string) => {
  const plain = runProgram(code)
  expect(runProgram(code, { roundTrip: { every: 1, max: 100_000 } })).toEqual(plain)
  expect(runProgram(code, { roundTrip: { every: 7, max: 100_000 } })).toEqual(plain)
  return plain
}

const probe = `
  const d = new Date(0)
  const o = { a: 1 }
  const arr = [1, [2, 3], "x"]
  const e = new TypeError("boom")
  const out = []
  const take = () => out.push([\`\${d}\`, "" + o, arr + "", String(arr), String(o), \`\${e}\`, d < new Date(1), +d, d - 0,
    o == "[object Object]", ({ [o]: 1 })[o], [o, o].join("|"), \`\${/a+/g}\`])
`

const untouched = [
  "1970-01-01T00:00:00.000Z",
  "[object Object]",
  "1,2,3,x",
  "1,2,3,x",
  "[object Object]",
  "TypeError: boom",
  true,
  0,
  0,
  true,
  1,
  "[object Object]|[object Object]",
  "/a+/g",
]

// The probe's row after each override, as the positions that differ from the untouched row, or the error it throws.
const overrides: Record<string, [string, Record<number, unknown> | string]> = {
  objectToString: [
    "Object.prototype.toString = function () { return 'OPT' }",
    { 1: "OPT", 4: "OPT", 9: false, 11: "OPT|OPT" },
  ],
  objectValueOf: ["Object.prototype.valueOf = function () { return 42 }", { 1: "42", 2: "42", 9: false }],
  arrayJoin: ["Array.prototype.join = function (s) { return 'J' + this.length }", { 2: "J3", 3: "J3", 11: "J2" }],
  arrayToString: ["Array.prototype.toString = function () { return 'AT' }", { 2: "AT", 3: "AT" }],
  dateValueOf: ["Date.prototype.valueOf = function () { return 7 }", { 6: false, 7: 7, 8: 7 }],
  dateToString: ["Date.prototype.toString = function () { return 'DT' }", { 0: "DT" }],
  toPrimitiveOnObject: [
    "Object.prototype[Symbol.toPrimitive] = function (h) { return 'TP:' + h }",
    {
      0: "TP:string",
      1: "TP:default",
      2: "TP:default",
      3: "TP:string",
      4: "TP:string",
      5: "TP:string",
      6: false,
      7: null,
      8: null,
      9: false,
      11: "TP:string|TP:string",
      12: "TP:string",
    },
  ],
  toPrimitiveOnDate: [
    "Date.prototype[Symbol.toPrimitive] = function (h) { return 'DTP:' + h }",
    { 0: "DTP:string", 6: false, 7: null, 8: null },
  ],
  errorToString: ["Error.prototype.toString = function () { return 'ET' }", { 5: "ET" }],
  toStringTagGetter: [
    "Object.defineProperty(Object.prototype, Symbol.toStringTag, { get() { return 'Tag' }, configurable: true })",
    { 1: "[object Tag]", 4: "[object Tag]", 9: false, 11: "[object Tag]|[object Tag]" },
  ],
  toStringTagValue: [
    "o[Symbol.toStringTag] = 'Custom'",
    { 1: "[object Custom]", 4: "[object Custom]", 9: false, 11: "[object Custom]|[object Custom]" },
  ],
  messageGetter: [
    "Object.defineProperty(e, 'message', { get() { return 'gm' }, configurable: true })",
    { 5: "TypeError: gm" },
  ],
  toStringGetter: [
    "Object.defineProperty(Object.prototype, 'toString', { get() { return () => 'getter' }, configurable: true })",
    { 1: "getter", 4: "getter", 9: false, 11: "getter|getter" },
  ],
  deleteObjectToString: ["delete Object.prototype.toString", "TypeError:E"],
  deleteBoth: [
    "delete Object.prototype.toString; delete Object.prototype.valueOf; delete Array.prototype.toString",
    "TypeError:E",
  ],
  borrowed: ["Object.prototype.toString = Date.prototype.valueOf", "TypeError:E"],
  borrowedError: [
    "Object.prototype.toString = Error.prototype.toString",
    { 1: "Error", 4: "Error", 9: false, 11: "Error|Error" },
  ],
  swapped: ["Object.prototype.valueOf = Array.prototype.join", "TypeError:E"],
  regexpToString: ["RegExp.prototype.toString = function () { return 'RE' }", { 12: "RE" }],
}

describe("fast ToPrimitive keeps JS semantics", () => {
  test("built-ins untouched", () => {
    expect(resumable(`${probe} take(); return out`)).toMatchObject({ ok: true, value: [untouched] })
  })

  for (const [name, [override, after]] of Object.entries(overrides)) {
    test(`overridden mid-run: ${name}`, () => {
      const result = resumable(`${probe}
        const safe = () => { try { take() } catch (err) { out.push(String(err && err.name) + ":" + (err instanceof Error ? "E" : typeof err)) } }
        safe()
        let n = 0; for (let i = 0; i < 20; i++) n += i
        ${override}
        safe()
        return out`)
      const row =
        typeof after === "string" ? after : untouched.map((value, index) => (index in after ? after[index] : value))
      expect(result).toMatchObject({ ok: true, value: [untouched, row] })
    })
  }

  test("own and class-level methods run as program code", () => {
    const code = `
      class P { toString() { return "P!" } valueOf() { return 5 } }
      const p = new P()
      const o = { toString() { return "own" } }
      const d = new Date(0); d.valueOf = () => 99
      const a = [1, 2]; a.join = () => "aj"
      return [\`\${p}\`, p + 1, "" + o, String(o), d - 0, +d, \`\${a}\`, String(a)]`
    expect(resumable(code)).toMatchObject({ ok: true, value: ["P!", 6, "own", "own", 99, 99, "aj", "aj"] })
  })

  test("built-in conversion methods borrowed by plain objects behave as they do on the prelude path", () => {
    const fails = (expression: string) =>
      `(() => { try { return ${expression} } catch (e) { return e.name + ": " + e.message } })()`
    const code = `return [
      String({ toString: Error.prototype.toString, name: "MyErr", message: "hi" }),
      ${fails("String({ toString: Date.prototype.toString })")},
      ${fails("+{ valueOf: Date.prototype.valueOf }")},
      ${fails("\`\${{ toString: RegExp.prototype.toString }}\`")},
      ${fails('"" + { toString: URL.prototype.toString }')},
      ${fails("String({ toString: URLSearchParams.prototype.toString })")},
    ]`
    expect(resumable(code)).toMatchObject({
      ok: true,
      value: [
        "MyErr: hi",
        "TypeError: Date.prototype.toString called on incompatible receiver a data object.",
        "TypeError: Date.prototype.valueOf called on incompatible receiver a data object.",
        "TypeError: RegExp.prototype.toString called on incompatible receiver a data object.",
        "TypeError: URL.prototype.toString called on incompatible receiver a data object.",
        "TypeError: URLSearchParams.prototype.toString called on incompatible receiver a data object.",
      ],
    })
    expect(
      resumable(`Object.prototype.toString = Error.prototype.toString; const o = {}; return [String(o), ({ [o]: 1 })[o]]`),
    ).toMatchObject({ ok: true, value: ["Error", 1] })
    expect(
      resumable(`const d = new Date(5); d.toString = () => "custom"; return [d - 0, +d, d * 2, \`\${d}\`]`),
    ).toMatchObject({ ok: true, value: [5, 5, 10, "custom"] })
  })

  test("a program toString that never returns is still sliced and stopped", () => {
    expect(runProgram(`const loop = { toString() { for (;;) {} } }; return "" + loop`, { maxSlices: 20 }).ok).toBe(false)
    expect(
      runProgram(`Object.prototype.toString = function () { for (;;) {} }; return \`\${{}}\``, { maxSlices: 20 }).ok,
    ).toBe(false)
  })

  test("built-ins converting a few objects still finish natively", () => {
    expect(
      resumable(
        `return [[{}, [1, [2]]].join("|"), String.raw({ raw: [{}, "b"] }, [1, 2]), [new Date(0), [3]].sort().length]`,
      ),
    ).toMatchObject({ ok: true, value: ["[object Object]|1,2", "[object Object]1,2b", 2] })
  })

  test.each([
    ["join", `return new Array(200000).fill({}).join("").length`],
    ["sort", `return new Array(100000).fill(new Date(1700000000000)).sort().length`],
    [
      "String.raw",
      `const subs = new Array(200000).fill({}); return String.raw({ raw: new Array(200001).fill("") }, ...subs).length`,
    ],
  ])("%s over many objects converts them where the run can be sliced", (_, code) => {
    expect(runProgram(code, { maxSlices: 2 })).toMatchObject({ ok: false, error: { kind: "TimeoutExceeded" } })
  })

  test.each([
    ["a template", "`${a}`"],
    ["concatenation", '"" + a'],
    ["a computed key", "({ [a]: 1 })"],
    ["a comparison", 'a < "z"'],
    ["unary plus", "+a"],
    ["an increment", "(t = a, t++)"],
    ["in", "a in o"],
    ["new", "new Error(a)"],
    ["new with spread", "new Error(...[a])"],
    ["super", "new E(a)"],
  ])("straight-line code converting with %s is still sliced", (_, expression) => {
    const code = `const a = new Array(10000).fill(1)
      const o = {}
      class E extends Error { constructor(m) { super(m) } }
      let t
      ${`${expression};`.repeat(2000)}
      return 1`
    expect(runProgram(code, { maxSlices: 2 })).toMatchObject({ ok: false, error: { kind: "TimeoutExceeded" } })
  })

  test("joining many nested arrays stops at the timeout", async () => {
    const code = `const inner = Array.from({ length: 1000 }, () => "x")
      const outer = Array.from({ length: 20000 }, () => inner)
      return outer.join("").length`
    expect(await execute(code, undefined, { limits: { timeoutMs: 30 } })).toMatchObject({
      ok: false,
      error: { kind: "TimeoutExceeded" },
    })
  })
})
