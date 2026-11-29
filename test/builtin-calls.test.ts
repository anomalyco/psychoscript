import { describe, expect, test } from "bun:test"
import { runProgram, value } from "./run.js"

// A VM keeps the built-in methods it read from unchanged intrinsics, and calls common string and Math built-ins with
// their arguments in place. Both must answer as the plain lookup and call do, whatever the program changed.

describe("built-in method reads", () => {
  test("a string method redefined, made an accessor or deleted after calls to it", async () => {
    expect(
      await value(`
        const out = []
        for (let i = 0; i < 3; i++) out.push("abc".startsWith("a"))
        String.prototype.startsWith = function (s) { return "patched " + this.length + s }
        out.push("abc".startsWith("a"))
        Object.defineProperty(String.prototype, "startsWith", { get() { return () => "getter" }, configurable: true })
        out.push("abc".startsWith("a"))
        delete String.prototype.startsWith
        try { "abc".startsWith("a") } catch (error) { out.push(error instanceof TypeError) }
        return out`),
    ).toEqual([true, true, true, "patched 3a", "getter", true])
  })

  test("an own property, a new prototype or a closer prototype shadows what was read before", async () => {
    expect(
      await value(`
        const out = []
        const a = [1]
        for (let i = 0; i < 3; i++) out.push(a.includes(1))
        a.includes = () => "own"
        out.push(a.includes(1), [1].includes(1))
        const b = Object.create({ includes: () => "proto" })
        out.push(b.includes(1))
        Object.prototype.trim = () => "object"
        out.push(" x ".trim())
        Object.prototype.shout = function () { return this + "!" }
        out.push("hi".shout())
        String.prototype.shout = function () { return "string" }
        out.push("hi".shout())
        Array.prototype.includes = () => "patched"
        out.push([1].includes(1), a.includes(1))
        return out`),
    ).toEqual([true, true, true, "own", true, "proto", "x", "hi!", "string", "patched", "own"])
  })

  test("Math, JSON and Number methods replaced after calls to them", async () => {
    expect(
      await value(`
        const out = []
        for (let i = 0; i < 3; i++) out.push(Math.max(i, 1), JSON.stringify([i]), (i + 0.25).toFixed(1))
        Math.max = () => "max"
        JSON.stringify = () => "json"
        Number.prototype.toFixed = function () { return "fixed " + this }
        Number.prototype.extra = 5
        out.push(Math.max(1, 2), JSON.stringify([1]), (1.25).toFixed(1), (1).extra)
        return out`),
    ).toEqual([1, "[0]", "0.3", 1, "[1]", "1.3", 2, "[2]", "2.3", "max", "json", "fixed 1.25", 5])
  })

  test("computed keys on primitives read the key they name", async () => {
    expect(
      await value(`
        const out = []
        const keys = ["toFixed", "toString", "slice", "at"]
        for (let i = 0; i < 3; i++) out.push((1.5).toFixed(1), "abc".slice(1))
        for (const k of keys) out.push(typeof (1.5)[k], typeof "abc"[k])
        out.push((1.5)["toString"](), "abc"["at"](-1))
        return out`),
    ).toEqual(["1.5", "bc", "1.5", "bc", "1.5", "bc", "function", "undefined", "function", "function", "undefined", "function", "undefined", "function", "1.5", "c"])
  })

  test("a method taken off its built-in or called with another receiver", async () => {
    expect(
      await value(`
        const out = []
        const slice = "".slice
        try { slice(1) } catch (error) { out.push(error instanceof TypeError) }
        const o = { slice: String.prototype.slice, toString() { return "object" } }
        out.push(o.slice(1, 3), String.prototype.slice.call(12345, 1, 3), ({ max: Math.max }).max(1, 2))
        out.push(Math.max.call(null, 3, 4), Math.max() === -Infinity, Math.min(5), "abc".at(), "abc".slice())
        return out`),
    ).toEqual([true, "bj", "23", 2, 4, true, 5, "a", "abc"])
  })
})

describe("built-in calls with arguments in place", () => {
  // The same program in the host's JavaScript: arguments convert in order, each with its hint, and only those a method
  // reads.
  const conversions = `
    const log = []
    const v = (name, x) => ({ valueOf() { log.push(name); return x }, toString() { log.push(name + "s"); return String(x) } })
    const hinted = (x) => ({ [Symbol.toPrimitive](hint) { log.push(hint); return x } })
    const out = [
      "abcdef".slice(v("a", 1), v("b", 3)),
      "abcdef".indexOf(v("c", "c")),
      Math.max(v("d", 1), v("e", 2)),
      Math.min(1, v("f", 0), 3),
      Math.abs(v("g", -2)),
      "abc".startsWith(hinted("a")),
      "abc".padStart(5, hinted("-")),
      "abcdef".slice(1, 3, v("unread", 0)),
      "abc".charAt(hinted(1), v("unread", 0)),
      Math.pow(v("h", 2), hinted(3)),
    ]
    return [out, log]`

  test("objects convert in order with their hints; primitives and extra arguments as they are", async () => {
    expect(await value(conversions)).toEqual(new Function(conversions)())
  })

  test("a failing conversion or receiver fails the call as before", async () => {
    expect(
      await value(`
        const out = []
        for (const f of [() => "abc".slice({ valueOf() { throw new RangeError("x") } }), () => Math.abs(1n), () => "abc".startsWith(/a/), () => String.prototype.trim.call(null)]) {
          try { f() } catch (error) { out.push(error.name) }
        }
        return out`),
    ).toEqual(["RangeError", "TypeError", "TypeError", "TypeError"])
  })
})

describe("saved and restored", () => {
  // Round-trip mode saves the run every few fuel ticks and continues it in a fresh runtime, whose VM has read nothing.
  test("what a VM read before a save is not trusted after the restore", () => {
    const code = `
      const out = []
      let hits = 0
      for (let i = 0; i < 500; i++) if ("abc".startsWith("a") && Math.abs(-1) === 1 && [2, 1].sort()[0] === 1) hits++
      out.push(hits)
      String.prototype.startsWith = function () { return false }
      for (let i = 0; i < 500; i++) if ("abc".startsWith("a")) hits++
      out.push(hits)
      for (let i = 0; i < 500; i++) if (Math.abs(-1) === 1) hits++
      Math.abs = () => 0
      for (let i = 0; i < 500; i++) if (Math.abs(-1) === 1) hits++
      out.push(hits)
      return out`
    let trips = 0
    const tripped = runProgram(code, { roundTrip: { every: 97, max: 100_000 }, onTrip: () => trips++ })
    expect(trips).toBeGreaterThan(10)
    expect(tripped).toEqual(runProgram(code))
    expect(tripped).toMatchObject({ ok: true, value: [500, 500, 1000] })
  })
})
