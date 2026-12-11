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
})
