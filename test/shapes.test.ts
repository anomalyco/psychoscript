import { describe, expect, test } from "bun:test"
import { Host, Runtime } from "../src/index.js"
import { reuseRule, type Result } from "../src/runtime/execute.js"
import { hostGlobals } from "../src/runtime/extensions.js"
import { createBuiltins } from "../src/runtime/intrinsics.js"
import { Interpreter } from "../src/runtime/interpreter.js"
import { MAX_SHAPES, Obj } from "../src/runtime/objects.js"
import { parseVmSource } from "./run.js"

// Objects with the same keys added the same way share a shape, and property sites keep where they found a key (see
// `Shape` and `PropCache`). None of it may show: every program here answers as the host's own JavaScript does, with
// each site run often enough to be cached first and then to meet what the program changed.

const runtime = Runtime.make()

/** The program's answer in psychoscript and in the host's JavaScript (strict, as psychoscript is). */
const both = async (code: string) => {
  const result = await runtime.execute(code)
  if (!result.ok) throw new Error(`expected success, got ${result.error.kind}: ${result.error.message}`)
  return { ours: result.value, host: JSON.parse(JSON.stringify(new Function(`"use strict";\n${code}`)())) }
}

const same = async (code: string) => {
  const { ours, host } = await both(code)
  expect(ours).toEqual(host)
}

describe("objects answer as JavaScript does", () => {
  test("key order through adds, deletes, re-adds and integer keys", () =>
    same(`
      const out = []
      for (let i = 0; i < 6; i++) {
        const o = { b: 1, a: 2 }
        o.c = 3
        if (i % 2) delete o.a
        o.a = i
        o[2] = "two"
        o["1"] = "one"
        if (i > 3) delete o.b
        out.push(Object.keys(o).join(), JSON.stringify(o), Object.entries(o).length)
      }
      return out`))

  test("one site reading objects of many shapes", () =>
    same(`
      const read = (o) => o.v
      const shapes = [
        () => ({ v: 1 }), () => ({ w: 0, v: 2 }), () => ({ v: 3, w: 0 }), () => ({ a: 1, b: 2, v: 4 }),
        () => Object.create({ v: 5 }), () => Object.create(Object.create({ v: 6 })), () => ({}), () => ({ w: 1 }),
      ]
      let sum = 0
      const seen = []
      for (let i = 0; i < 64; i++) {
        const v = read(shapes[i % shapes.length]())
        sum += v ?? 100
        if (i < 8) seen.push(v ?? null)
      }
      return [sum, seen]`))

  test("a method that changes on the prototype, is shadowed, and is deleted", () =>
    same(`
      class A { m() { return 1 } }
      const a = new A()
      const out = []
      for (let i = 0; i < 12; i++) {
        out.push(typeof a.m === "function" ? a.m() : "none")
        if (i === 2) A.prototype.m = function () { return 2 }
        if (i === 4) a.m = () => 3
        if (i === 6) delete a.m
        if (i === 8) delete A.prototype.m
        if (i === 10) Object.prototype.m = () => 4
      }
      delete Object.prototype.m
      return out`))

  test("a key appearing on a prototype, then on the object", () =>
    same(`
      const base = {}
      const mid = Object.create(base)
      const o = Object.create(mid)
      const out = []
      for (let i = 0; i < 10; i++) {
        out.push(o.x ?? null, "x" in o)
        if (i === 2) base.x = "base"
        if (i === 4) mid.x = "mid"
        if (i === 6) o.x = "own"
        if (i === 8) { delete o.x; delete mid.x }
      }
      return out`))

  test("built-ins read through a cache see the program's changes", () =>
    same(`
      const o = {}
      const out = []
      const abs = Math.abs
      for (let i = 0; i < 8; i++) {
        out.push(o.extra ?? null, Math.abs(-2), [].first ?? null)
        if (i === 2) Object.prototype.extra = "p"
        if (i === 4) Math.abs = () => 42
        if (i === 6) Array.prototype.first = "f"
      }
      delete Object.prototype.extra
      delete Array.prototype.first
      Math.abs = abs
      out.push(o.extra ?? null)
      return out`))

  test("writes that add a key stop when a prototype gains a setter or a read-only key", () =>
    same(`
      const proto = {}
      const log = []
      const make = (i) => {
        const o = Object.create(proto)
        try { o.x = i } catch (e) { log.push(e.constructor.name) }
        return o
      }
      const out = []
      for (let i = 0; i < 12; i++) {
        const o = make(i)
        out.push(Object.keys(o).join(), o.x ?? null)
        if (i === 3) Object.defineProperty(proto, "x", { set(v) { log.push("set " + v) }, get() { return "got" }, configurable: true })
        if (i === 6) Object.defineProperty(proto, "x", { value: "ro", writable: false, configurable: true })
        if (i === 9) delete proto.x
      }
      return [out, log]`))

  test("writes to own keys stop at read-only and frozen objects", () =>
    same(`
      const out = []
      const objects = []
      for (let i = 0; i < 6; i++) objects.push({ a: 1, b: 2 })
      Object.defineProperty(objects[2], "a", { writable: false })
      Object.freeze(objects[3])
      Object.seal(objects[4])
      Object.preventExtensions(objects[5])
      for (let round = 0; round < 3; round++) {
        for (const o of objects) {
          for (const key of ["a", "c"]) {
            try { o[key] = round; out.push(key + "=" + o[key]) } catch (e) { out.push(e.constructor.name) }
          }
          try { o.b = round; out.push("b=" + o.b) } catch (e) { out.push(e.constructor.name) }
        }
      }
      return [out, objects.map((o) => [Object.isFrozen(o), Object.isSealed(o), Object.isExtensible(o), Object.keys(o).join()])]`))

  test("attribute changes and accessors on shaped objects", () =>
    same(`
      const out = []
      for (let i = 0; i < 5; i++) {
        const o = { a: 1, b: 2, c: 3 }
        Object.defineProperty(o, "b", { enumerable: false })
        if (i > 1) Object.defineProperty(o, "c", { get() { return "c" + i }, enumerable: true, configurable: true })
        if (i > 3) Object.defineProperty(o, "c", { value: "data", writable: true, enumerable: true, configurable: true })
        out.push(Object.keys(o).join(), JSON.stringify(o), o.b, o.c, JSON.stringify(Object.getOwnPropertyDescriptor(o, "c")))
      }
      return out`))

  test("getters and setters through a cached site, replaced while it runs", () =>
    same(`
      class P {
        constructor() { this._v = 0 }
        get v() { return this._v }
        set v(x) { this._v = x * 2 }
      }
      const p = new P()
      const q = Object.create(p)
      const out = []
      for (let i = 0; i < 10; i++) {
        p.v = i
        q.v = i + 1
        out.push(p.v, q.v, Object.keys(q).join())
        if (i === 4) Object.defineProperty(P.prototype, "v", { get() { return "g" + this._v }, set(x) { this._v = -x }, configurable: true })
        if (i === 7) Object.defineProperty(P.prototype, "v", { value: "plain", writable: true, configurable: true })
      }
      return out`))

  test("object literals with repeated keys and accessors", () =>
    same(`
      const out = []
      for (let i = 0; i < 4; i++) {
        const a = { x: 1, y: 2, x: i }
        const b = { x: 1, get x() { return "g" + i } }
        const c = { get x() { return "g" }, x: i }
        const d = { [i % 2 ? "p" : "q"]: i, r: 1 }
        out.push(JSON.stringify(a), Object.keys(a).join(), b.x, c.x, JSON.stringify(Object.getOwnPropertyDescriptor(c, "x")), Object.keys(d).join())
      }
      return out`))

  test("classes, fields, inheritance and super", () =>
    same(`
      class A { a = 1; constructor(x) { this.x = x } get2() { return this.x + this.a } }
      class B extends A { b = 2; get2() { return super.get2() * 10 + this.b } }
      class C extends B { constructor(x) { super(x); this.c = 3 } }
      let sum = 0
      const keys = []
      for (let i = 0; i < 20; i++) {
        const o = i % 3 === 0 ? new A(i) : i % 3 === 1 ? new B(i) : new C(i)
        sum += o.get2()
        if (i < 3) keys.push(Object.keys(o).join())
      }
      return [sum, keys]`))

  test("destructuring, spread and rest over shaped objects and arrays", () =>
    same(`
      const out = []
      const arr = [10, 20, 30]
      const fromArray = Object.create(arr)
      for (let i = 0; i < 6; i++) {
        const o = i % 2 ? { a: i, b: 2, 1: "one" } : { b: 3, a: i }
        const { a, b, c = "dflt", ...rest } = o
        const { 0: first, 1: second, length } = i % 3 ? arr : fromArray
        const copy = { ...o, z: i, ...rest }
        out.push(a, b, c, JSON.stringify(rest), first, second, length, Object.keys(copy).join())
      }
      return out`))

  test("arrays with named keys", () =>
    same(`
      const out = []
      for (let i = 0; i < 5; i++) {
        const a = [1, 2]
        a.tag = i
        if (i > 2) a.other = "o"
        out.push(Object.keys(a).join(), a.tag, a.length, JSON.stringify(a))
      }
      return out`))

  test("objects past the key limit become dictionaries and keep their order", () =>
    same(`
      const o = {}
      for (let i = 0; i < 100; i++) o["k" + (99 - i)] = i
      delete o.k50
      o.k50 = "back"
      let sum = 0
      for (let i = 0; i < 100; i++) sum += typeof o["k" + i] === "number" ? o["k" + i] : 0
      return [Object.keys(o).slice(45, 55).join(), sum, o.k50, o.k99]`))

  test("one destructuring site over objects of two shapes with an empty-string key", () =>
    same(`
      const out = []
      const objects = [{ "": 1 }, { a: 0, "": 2 }, { "": 3, b: 0 }, Object.create({ "": 4 })]
      for (let i = 0; i < 40; i++) {
        const { "": v } = objects[i % objects.length]
        out.push(v)
      }
      return out`))

  test("JSON round trips keep values and order", () =>
    same(`
      const rows = Array.from({ length: 50 }, (_, i) => (i % 2 ? { id: i, name: "n" + i, tags: ["a"] } : { name: "m" + i, id: i }))
      const back = JSON.parse(JSON.stringify(rows))
      let sum = 0
      for (const r of back) sum += r.id
      return [sum, Object.keys(back[0]).join(), Object.keys(back[1]).join(), JSON.stringify(back.slice(0, 3))]`))
})

describe("no instruction does work in proportion to a run's shapes", () => {
  // Accessors and other non-default attributes make transitions apart from plain data keys; a run that fills its shape
  // budget with them must still find (or miss) one in constant time, since defining an accessor costs no fuel.
  const accessors = `for (let i = 0; i < ${MAX_SHAPES - 2}; i++) ({ get ["k" + i]() {} })`

  test("a full tree of accessor transitions misses quickly", async () => {
    const started = performance.now()
    const result = await Runtime.make().execute(`${accessors}
let n = 0
for (let i = 0; i < 5000; i++) n += Object.keys({ get miss() { return 1 } }).length
return n`)
    expect(result).toMatchObject({ ok: true, value: 5000 })
    expect(performance.now() - started).toBeLessThan(1500)
  })

  test("a run looping over accessor misses still times out on time", async () => {
    const started = performance.now()
    const result = await Runtime.make({ limits: { timeoutMs: 200 } }).execute(`${accessors}
for (;;) { ({ get miss() {} }); ({ get miss() {} }); ({ get miss() {} }); ({ get miss() {} }); ({ get miss() {} }) }`)
    expect(result.ok).toBe(false)
    expect(performance.now() - started).toBeLessThan(1500)
  })
})

describe("shapes and caches belong to one run", () => {
  const vm = () => new Interpreter<unknown>({ builtins: createBuiltins() }).vm
  const run = (target: ReturnType<typeof vm>, code: string) => {
    const parsed = parseVmSource(code)
    if (!parsed.ok) throw new Error(parsed.error.message)
    target.start(parsed.source)
    for (;;) {
      const stop = target.run()
      if (stop.kind === "done") return stop.completion
      expect(stop.kind).toBe("slice")
    }
  }

  test("a run never adds to another run's shapes", () => {
    const a = vm()
    const b = vm()
    const code = `const out = []; for (let i = 0; i < 50; i++) out.push({ ["k" + i]: i, x: 1 }); return out.length`
    run(a, code)
    const made = a.shapes.count
    expect(made).toBeGreaterThan(50)
    run(b, code)
    expect(a.shapes.count).toBe(made)
    expect(b.shapes.count).toBe(made)
  })

  test("objects made outside a run are dictionaries", () => {
    const ctx = new Interpreter<unknown>({ builtins: createBuiltins() })
    expect(ctx.builtins.Object.shape).toBeUndefined()
    expect(new Obj(ctx.builtins.Object).shape).toBeUndefined()
  })

  test("a program making a shape per object stops at the budget and still reads right", () => {
    const a = vm()
    const completion = run(
      a,
      `let sum = 0
      for (let i = 0; i < ${MAX_SHAPES * 2}; i++) {
        const o = {}
        o["k" + i] = i
        o.v = 1
        sum += o["k" + i] + o.v
      }
      return sum`,
    )
    expect(completion).toMatchObject({ ok: true })
    expect(a.shapes.count).toBe(MAX_SHAPES)
  })
})

describe("host code that runs another program", () => {
  const run = (vm: Interpreter<unknown>["vm"], code: string) => {
    const parsed = parseVmSource(code)
    if (!parsed.ok) throw new Error(parsed.error.message)
    vm.start(parsed.source)
    for (;;) {
      const stop = vm.run()
      if (stop.kind === "done") return stop.completion
      expect(stop.kind).toBe("slice")
    }
  }

  // A host function called in the middle of a run starts a run of another runtime, with host globals and bindings.
  // Neither the other runtime's built-ins, made fresh or reused, nor its globals may take shapes from the calling run.
  test("adds nothing to the calling run's shapes, and its built-ins stay dictionaries", async () => {
    const shared = reuseRule.shared
    reuseRule.shared = undefined
    const released: Array<Interpreter<unknown>> = []
    reuseRule.released = (ctx) => void released.push(ctx)
    try {
      const inner = Runtime.make({
        globals: () => ({ echo: Host.fn(([value]) => value), api: { name: "api", tags: ["a"] } }),
      })
      const code = `const o = { a: 1 }; const n = nested(); return [o.a, n]`
      const outer = (nest: boolean) => {
        const runs: Array<Promise<Result>> = []
        const ctx = new Interpreter<unknown>({
          builtins: createBuiltins(),
          globals: (ctx) =>
            hostGlobals(ctx, {
              nested: Host.fn(() => {
                if (nest) {
                  runs.push(
                    inner.execute(`return [echo({ a: n.deep }), api.name, Object.keys({ b: 1, c: 2 }).join()]`, {
                      bindings: { n: { deep: [1, { x: 2 }] } },
                    }),
                  )
                }
                return 2
              }),
            }),
        })
        expect(run(ctx.vm, code)).toEqual({ ok: true, value: [1, 2] })
        return { count: ctx.vm.shapes.count, runs }
      }
      const plain = outer(false).count
      for (const round of ["fresh", "reused"]) {
        const nested = outer(true)
        expect([round, nested.count]).toEqual([round, plain])
        expect(await Promise.all(nested.runs)).toMatchObject([{ ok: true, value: [{ a: [1, { x: 2 }] }, "api", "b,c"] }])
      }
      expect(released.length).toBeGreaterThan(0)
      for (const ctx of released) {
        const builtins = Object.values(ctx.builtins).filter((value) => value instanceof Obj)
        expect(builtins.filter((value) => value.shape !== undefined)).toEqual([])
      }
    } finally {
      reuseRule.shared = shared
      reuseRule.released = undefined
    }
  })
})

describe("snapshots hold no shapes", () => {
  const parse = (code: string) => {
    const parsed = parseVmSource(code)
    if (!parsed.ok) throw new Error(parsed.error.message)
    return parsed.source
  }
  const restoreOptions = {
    parse,
    interruption: () => {
      throw new Error("no interruption")
    },
  }
  const code = `const o = { a: 1, b: 2 }
const rows = []
let n = 0
for (let i = 0; i < 10; i++) { rows.push({ id: i, v: o.a }); n += o.b }
return [Object.keys(o).join(), o.a, n, rows.map((r) => r.id + r.v).join()]`
  const vm = () => new Interpreter<unknown>({ builtins: createBuiltins() }).vm
  type Saved = { records: Array<{ t: string; o?: Array<unknown> }> }
  const sliced = () => {
    const first = vm()
    first.start(parse(code))
    first.tripEvery = 7
    expect(first.run().kind).toBe("slice")
    const { snapshot } = first.capture({ strict: true })
    return JSON.parse(JSON.stringify(snapshot)) as Saved
  }
  const finish = (saved: Saved) => {
    const restored = vm()
    restored.restore(saved, restoreOptions)
    expect(restored.shapes.count).toBeGreaterThan(0)
    for (;;) {
      const stop = restored.run()
      if (stop.kind === "done") return stop.completion
      expect(stop.kind).toBe("slice")
    }
  }

  test("a restored run makes its objects' shapes again and reads the same", () => {
    expect(finish(sliced())).toEqual({ ok: true, value: ["a,b", 1, 20, "1,2,3,4,5,6,7,8,9,10"] })
  })

  test("a repeated key in a saved object reads as the last one, in the first one's place", () => {
    const saved = sliced()
    const record = saved.records.find((r) => r.o !== undefined && r.o[0] === "a" && r.o[3] === "b")!
    record.o!.push("a", 99, 7)
    const completion = finish(saved)
    expect(completion.ok && (completion.value as Array<unknown>).slice(0, 3)).toEqual(["a,b", 99, 20])
  })
})
