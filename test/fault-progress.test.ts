import { describe, expect, test } from "bun:test"

// A run that can't make progress must end. These run in a child process with a kill timer: a synchronous spin would
// hold the test runner's own thread, where no test timeout can stop it.
const inChild = async (code: string) => {
  const child = Bun.spawn(["bun", "-e", code], { stdout: "pipe", stderr: "pipe" })
  let killed = false
  const timer = setTimeout(() => {
    killed = true
    child.kill()
  }, 5_000)
  const [stdout, stderr, exit] = await Promise.all([
    new Response(child.stdout).text(),
    new Response(child.stderr).text(),
    child.exited,
  ])
  clearTimeout(timer)
  expect({ killed, exit, stderr }).toEqual({ killed: false, exit: 0, stderr: "" })
  return JSON.parse(stdout) as unknown
}

const src = (path: string) => JSON.stringify(new URL(`../src/${path}`, import.meta.url).href)

describe("fault progress", () => {
  test("a binding still unloaded right after loading it fails the cell instead of loading it forever", async () => {
    const result = await inChild(`
      import { CellSession } from ${src("runtime/session.ts")}
      import { makeSetup } from ${src("runtime/options.ts")}
      const blobs = new Map()
      let gets = 0
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, bytes); return key },
        get: (key) => { gets++; return blobs.get(key) },
      }
      const session = CellSession.create(makeSetup({}), { store })
      await session.runCell("let x = { a: 1 }; const read = () => x.a")
      await session.unload(["x"])
      // Break the invariant a load relies on: the closure's cell holds the group, but no binding does any more.
      const entry = session.bindingsMap.get("x")
      entry.cell = new entry.cell.constructor(2)
      const message = await session.runCell("read()").then((r) => r.ok ? "completed" : r.error.message, (e) => String(e))
      console.log(JSON.stringify({ message, gets }))
    `)
    expect(result).toEqual({
      message: "SnapshotError: Loading the session binding 'x' from the store left it unloaded, so the cell can't continue.",
      gets: 1,
    })
  })

  test("loads a store answers at once still let timeouts fire", async () => {
    const result = await inChild(`
      import { CANCELLED, Driver } from ${src("runtime/driver.ts")}
      import { UnloadedCell } from ${src("opcodes.ts")}
      // A VM that faults on a new group every time, and a store that answers at once without loading anything.
      let faults = 0
      const vm = { activeTag: undefined, run: () => ({ kind: "fault", unloaded: new UnloadedCell("k" + faults++, ["x"]) }) }
      const driver = new Driver(vm, undefined, false, () => {})
      setTimeout(() => driver.cancel(), 20)
      console.log(JSON.stringify({ cancelled: (await driver.run()) === CANCELLED, faulted: faults > 1 }))
    `)
    expect(result).toEqual({ cancelled: true, faulted: true })
  })

  test("timeoutMs stops a cell loading many bindings from an async wrapper over a synchronous store", async () => {
    // Loading all 3,000 takes several times the 30 ms timeout; `get` is `async`, so each load settles in microtasks.
    const result = await inChild(`
      import { Runtime } from ${src("index.ts")}
      const blobs = new Map()
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
        get: async (key) => blobs.get(key),
      }
      const n = 3000
      const session = Runtime.make({ limits: { timeoutMs: 30 } }).experimental.session({ store })
      for (let c = 0; c < n; c += 250) {
        const r = await session.eval(Array.from({ length: 250 }, (_, j) => "const b" + (c + j) + " = [" + (c + j) + ", {}]").join("\\n"))
        if (!r.ok) throw new Error(r.error.message)
      }
      await session.unload()
      const sum = Array.from({ length: n }, (_, i) => "total += b" + i + "[0]").join("\\n")
      const r = await session.eval("let total = 0\\n" + sum + "\\ntotal")
      console.log(JSON.stringify(r.ok ? { value: r.value } : { kind: r.error.kind }))
    `)
    expect(result).toEqual({ kind: "TimeoutExceeded" })
  })

  test("a cell redeclaring unloaded bindings loads them all at once, and prepares once more after", async () => {
    const result = await inChild(`
      import { Runtime } from ${src("index.ts")}
      const blobs = new Map()
      let gets = 0
      const issued = []
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
        get: async (key) => { gets++; await null; issued.push(gets); return blobs.get(key) },
      }
      const session = Runtime.make().experimental.session({ store })
      for (let i = 0; i < 50; i++) await session.eval("const b" + i + " = { v: " + i + " }")
      await session.unload()
      const r = await session.eval(Array.from({ length: 50 }, (_, i) => "const b" + i + " = " + i).join("\\n") + "\\nb49")
      console.log(JSON.stringify({ value: r.ok ? r.value : r.error.message, gets, firstSettledAfter: issued[0] }))
    `)
    // One at a time, the first load would settle before the second started, and the cell would be prepared 51 times.
    expect(result).toEqual({ value: 49, gets: 50, firstSettledAfter: 50 })
  })

  for (const stop of ["timeoutMs", "abort"] as const) {
    test(`${stop} stops a cell waiting on a store read that never settles to redeclare a binding`, async () => {
      const result = await inChild(`
        import { Runtime } from ${src("index.ts")}
        const blobs = new Map()
        const store = {
          put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
          get: () => new Promise(() => {}),
        }
        const session = Runtime.make(${stop === "timeoutMs" ? "{ limits: { timeoutMs: 30 } }" : "{}"}).experimental.session({ store })
        await session.eval("const a = { v: 1 }")
        await session.unload()
        const controller = new AbortController()
        setTimeout(() => controller.abort(), 10)
        const r = await session.eval("const a = 2; a", ${stop === "abort" ? "{ signal: controller.signal }" : "{}"}).then(
          (r) => (r.ok ? r.value : r.error.kind),
          (e) => e.name,
        )
        const next = await session.eval("1 + 1")
        console.log(JSON.stringify({ r, next: next.ok ? next.value : next.error.message }))
      `)
      expect(result).toEqual({ r: stop === "timeoutMs" ? "TimeoutExceeded" : "AbortError", next: 2 })
    })
  }

  test("a cell after one that timed out on a store read that never settles reads the store again", async () => {
    const result = await inChild(`
      import { Runtime } from ${src("index.ts")}
      const blobs = new Map()
      let gets = 0
      const store = {
        put: (bytes) => { const key = "k" + blobs.size; blobs.set(key, new Uint8Array(bytes)); return key },
        get: (key) => (++gets === 1 ? new Promise(() => {}) : Promise.resolve(blobs.get(key))),
      }
      const session = Runtime.make({ globalObject: { name: "globalThis" }, limits: { timeoutMs: 50 } }).experimental.session({ store })
      await session.eval("globalThis.x = 1")
      await session.unload(["globalThis"])
      const first = await session.eval("x")
      const second = await session.eval("x")
      console.log(JSON.stringify({ first: first.ok ? first.value : first.error.kind, second: second.ok ? second.value : second.error.kind, gets }))
    `)
    expect(result).toEqual({ first: "TimeoutExceeded", second: 1, gets: 2 })
  })

})
