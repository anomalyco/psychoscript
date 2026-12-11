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
})
