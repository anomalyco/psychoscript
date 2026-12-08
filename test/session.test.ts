import { expect, test } from "bun:test"
import path from "node:path"
import { pathToFileURL } from "node:url"
import { Cause, Effect, Exit } from "effect"
import { Host as EffectHost, Runtime as EffectRuntime } from "../src/effect/index.js"
import { fromBytes, Host, Runtime, SnapshotError, StreamingResponse, toBytes } from "../src/index.js"

const evalOk = async (session: Runtime.Session, code: string, options?: Runtime.ExecuteOptions) => {
  const result = await session.eval(code, options)
  if (!result.ok) throw new Error(result.error.message)
  return result.value
}

test("top-level declarations persist across calls, including destructuring and block var", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(
    session,
    `
    let [a] = [1]
    const { b } = { b: 2 }
    if (true) { var c = 3; let hidden = 9 }
    function f() { return a + b + c }
    class C { get n() { return f() } }
  `,
  )
  expect(await evalOk(session, "return [a, b, c, f(), new C().n, typeof hidden]")).toEqual([
    1,
    2,
    3,
    6,
    6,
    "undefined",
  ])
  expect(await evalOk(session, "var c; c")).toBe(3)
  expect(session.bindings().map(({ name, kind }) => [name, kind])).toEqual([
    ["a", "let"],
    ["b", "const"],
    ["C", "class"],
    ["f", "function"],
    ["c", "var"],
  ])
})

test("redeclarations isolate let/const/class in fresh cells, share var/function cells, and keep same-cell duplicates strict", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(
    session,
    `
    let n = 1; const k = 2; var v = 3
    function f() { return 4 }
    class C { value() { return 5 } }
    const instance = new C()
    const read = () => () => [n, k, v, f(), new C().value(), instance.value()]
  `,
  )
  // Bare reassignment still mutates the shared cell seen by earlier closures.
  await evalOk(session, "n = 7; v = 9")
  expect(await evalOk(session, "read()()")).toEqual([7, 2, 9, 4, 5, 5])
  // Self-referencing lexical redeclaration hits TDZ on the fresh cell and rolls back to the prior binding.
  expect(await session.eval("let n = n + 1")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot access 'n' before initialization") },
  })
  expect(await evalOk(session, "n")).toBe(7)
  // var and function reuse the existing live cell; let, const, and class allocate fresh cells.
  expect(
    await evalOk(
      session,
      `
    let n = 8; const k = 10; var v = 11
    function f() { return 12 }
    class C { value() { return 13 } }
    [read()(), [n, k, v, f(), new C().value()]]
  `,
    ),
  ).toEqual([
    [7, 2, 11, 12, 5, 5],
    [8, 10, 11, 12, 13],
  ])
  expect(await session.eval("k = 99")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'k'") },
  })
  // Same-cell duplicate declarations remain strict ParseErrors.
  expect(await session.eval("let n; let n")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  expect(await session.eval("let z = 1; const z = 2")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  expect(await session.eval("const w = 1; var w = 2")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  expect(await session.eval("   ")).toMatchObject({ ok: false, error: { kind: "ParseError" } })
  // Failed cross-cell redeclaration rolls back to the previous const binding.
  expect(await session.eval("var k = (() => { throw 'boom' })()")).toMatchObject({ ok: false })
  expect(await evalOk(session, "k")).toBe(10)
  expect(await session.eval("k = 50")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'k'") },
  })
  // Cross-kind const -> var allocates a fresh cell (earlier const closure keeps 2); var <-> function shares its cell.
  expect(await evalOk(session, "var k = 99; k = 100; [k, read()()[1]]")).toEqual([100, 2])
  expect(await evalOk(session, "const k = 10; k")).toBe(10)
  expect(await session.eval("k = 11")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'k'") },
  })
  expect(await evalOk(session, "var k; const readVarK = () => k; k = 12; [k, read()()[1], readVarK()]")).toEqual([12, 2, 12])
  expect(await evalOk(session, "function k() { return 77 }; [k(), typeof read()()[1], typeof readVarK(), readVarK()()]")).toEqual([
    77,
    "number",
    "function",
    77,
  ])
  expect(await evalOk(session, "let k = 88; const v = 22; [k, v]")).toEqual([88, 22])
  expect(await session.eval("v = 23")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'v'") },
  })
  expect(await evalOk(session, "let C = 123; C")).toBe(123)
  expect(await evalOk(session, "class C { value() { return 456 } }; new C().value()")).toBe(456)
})

test("top-level session declarations cannot shadow host globals; local shadowing stays allowed", async () => {
  const rt = Runtime.make({
    globals: () => ({
      tools: Host.namespace({ keys: () => ["ping"], resolve: () => Host.fn(() => "pong") }),
      fetch: Host.fn(() => "fetched"),
    }),
  })
  const session = rt.experimental.session()
  await evalOk(session, "const keep = 1")
  for (const code of ["const tools = 1", "let fetch = 2", "var tools = 3", "function fetch() {}", "class tools {}"]) {
    expect(await session.eval(code)).toMatchObject({
      ok: false,
      error: { kind: "ParseError", message: expect.stringContaining("host global") },
    })
  }
  // Rejected cell must not partially rekind earlier declarations in the same script.
  expect(await session.eval("var keep = 2; const tools = 1")).toMatchObject({
    ok: false,
    error: { kind: "ParseError" },
  })
  expect(await session.eval("keep = 9")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'keep'") },
  })
  // Host globals remain intact and local shadowing inside functions/blocks still works.
  expect(await evalOk(session, "function f(tools) { return tools } { const fetch = 5; return [f(4), fetch, tools.ping()] }")).toEqual([
    4,
    5,
    "pong",
  ])
  expect(await evalOk(session, "[tools.ping(), fetch()]")).toEqual(["pong", "fetched"])
})

test("save and restore preserves values, closures, shadowing, shared identity, and outer compilation", async () => {
  const runtime = Runtime.make()
  const session = runtime.experimental.session()
  await evalOk(session, "let tax = 0.1; const shared = { count: 1 }; const alias = shared")
  await evalOk(
    session,
    `
    const makeMap = () => new Map([["a", 1]])
    function total(price) { return Math.round(price * (1 + tax)) }
    const readLater = () => later
    const writeLater = () => { later = 9 }
  `,
  )
  await evalOk(session, "tax = 0.2; shared.count = 42; let Map = class Fake {}; const later = 7")

  const bytes = toBytes(await session.save())
  const restored = await runtime.experimental.restore(bytes)

  expect(
    await evalOk(
      restored,
      "[total(100), shared === alias, alias.count, readLater(), makeMap() instanceof Map, new Map() instanceof Map]",
    ),
  ).toEqual([120, true, 42, 7, false, true])
  expect(await restored.eval("writeLater()")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("ReferenceError") },
  })

  // Continuing after restore creates new unique cell ids and survives a second round-trip.
  await evalOk(restored, "tax = 0.5; const fn2 = () => total(10)")
  const restored2 = await runtime.experimental.restore(await restored.save())
  expect(await evalOk(restored2, "fn2()")).toBe(15)
  await evalOk(restored2, "const tax = 1; const fConst = () => tax")
  await evalOk(restored2, "let tax = 2; tax = 3")
  const restored3 = await runtime.experimental.restore(toBytes(await restored2.save()))
  expect(await evalOk(restored3, "[fConst(), tax, (tax = 4, fConst()), tax]")).toEqual([1, 3, 1, 4])
})

test("save prunes cell sources not referenced by live functions or error stacks", async () => {
  const runtime = Runtime.make()
  const session = runtime.experimental.session()
  await evalOk(session, "let x = 1; function getX() { return x }")
  await evalOk(session, "x = 2")
  await evalOk(session, "const data = [1, 2, 3]")
  await evalOk(session, "const err = new Error('boom')")

  const snap1 = await session.save()
  // Only cell-1 is retained; Error stacks are materialized strings so cell-4 doesn't need its source.
  expect(snap1.header.sources.map((s) => s.id)).toEqual(["cell-1"])

  // Overwriting the only function drops cell-1 and keeps only the new defining cell.
  await evalOk(session, "function getX() { return 0 }")
  const snap2 = await session.save()
  expect(snap2.header.sources.map((s) => s.id)).toEqual(["cell-5"])

  const restored = await runtime.experimental.restore(toBytes(snap2))
  expect(await evalOk(restored, "[x, data.length, getX(), err.message]")).toEqual([2, 3, 0, "boom"])
  // New cell id never collides with a previously saved cell id (cell-6 was the read above).
  await evalOk(restored, "const after = () => x + 1")
  const snap3 = await restored.save()
  expect(snap3.header.sources.map((s) => s.id)).toEqual(["cell-5", "cell-7"])
})

test("a throw keeps partial mutations and rolls back uninitialized declarations, across save/restore", async () => {
  const runtime = Runtime.make()
  const session = runtime.experimental.session()
  await evalOk(session, "let n = 1, escaped; const o = {}; const old = 8")
  expect(
    await session.eval(`
    n = 2
    o.n = 3
    escaped = () => missing
    let ready = 4, missing = (() => { throw "failed" })()
    const skipped = 5
    var hoisted = 6
    function f() { return ready }
  `),
  ).toMatchObject({ ok: false, error: { message: expect.stringContaining("failed") } })

  // Both hot and restored sessions keep partial mutations and adopt the orphan TDZ cell later.
  const restored = await runtime.experimental.restore(toBytes(await session.save()))
  for (const s of [session, restored]) {
    expect(await evalOk(s, "[n, o.n, f(), hoisted, typeof missing, typeof skipped]")).toEqual([
      2,
      3,
      4,
      null,
      "undefined",
      "undefined",
    ])
    expect(await s.eval("const old = (() => { throw 'failed' })()")).toMatchObject({ ok: false })
    expect(await evalOk(s, "old")).toBe(8)
    expect(await s.eval("escaped()")).toMatchObject({
      ok: false,
      error: { message: expect.stringContaining("ReferenceError") },
    })
    expect(await evalOk(s, "let missing = 9; escaped()")).toBe(9)
  }
  // Cross-kind orphan recovery: failed const cell is adopted by a later var declaration and stays linked to earlier closures.
  const cross = runtime.experimental.session()
  expect(await cross.eval("function getLater() { return later }; const later = (() => { throw 'failed' })()")).toMatchObject({
    ok: false,
  })
  expect(await evalOk(cross, "var later; [later, getLater()]")).toEqual([null, null])
  expect(await evalOk(cross, "later = 42; getLater()")).toBe(42)
})

test("existing internal cycle ban is preserved inside sessions", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(session, "const o = {}")
  expect(await session.eval("o.self = o")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("circular") },
  })
})

test("host globals are built once per session; saved refs, per-cell bindings, and runId work", async () => {
  let builds = 0
  const seenRunIds: Array<string> = []
  const runtime = Runtime.make({
    globals: (run) => {
      builds++
      return {
        tag: "host-tag",
        who: Host.fn(() => {
          seenRunIds.push(run.id)
          return run.id
        }),
      }
    },
  })
  const session = runtime.experimental.session({ runId: "r0", bindings: { base: "session-base" } })
  expect(builds).toBe(1)

  // Save a reference to the host function; it stays wired to the live run context without rebuilding globals.
  expect(
    await evalOk(session, "const savedWho = who; [savedWho(), base, input, tag]", {
      runId: "r1",
      bindings: { input: "one", tag: "blocked-by-host" },
    }),
  ).toEqual(["r1", "session-base", "one", "host-tag"])
  expect(builds).toBe(1)

  // Per-cell bindings do not leak into the next call; session bindings persist across calls and restore.
  expect(await evalOk(session, "[savedWho(), base, typeof input]", { runId: "r2" })).toEqual([
    "r2",
    "session-base",
    "undefined",
  ])
  expect(builds).toBe(1)
  expect(seenRunIds).toEqual(["r1", "r2"])

  const restored = await runtime.experimental.restore(toBytes(await session.save()))
  expect(builds).toBe(2)
  expect(await evalOk(restored, "[savedWho(), base, typeof input]", { runId: "r3" })).toEqual([
    "r3",
    "session-base",
    "undefined",
  ])
})

test("per-cell bindings temporarily shadow session bindings without overwriting them", async () => {
  const runtime = Runtime.make()
  const session = runtime.experimental.session({ bindings: { x: "session" } })
  expect(await evalOk(session, "x", { bindings: { x: "call" } })).toBe("call")
  expect(await evalOk(session, "x")).toBe("session")

  // Also temporarily shadows prior top-level declarations without breaking lexical closures or save/restore.
  await evalOk(session, "const inputs = [1, 2]; const readDeclared = () => inputs")
  expect(await evalOk(session, "const readBound = () => inputs.cmd; [inputs.cmd, readDeclared()]", { bindings: { inputs: { cmd: "ls" } } })).toEqual([
    "ls",
    [1, 2],
  ])
  expect(await session.eval("const inputs = 9", { bindings: { inputs: { cmd: "ls" } } })).toMatchObject({
    ok: false,
    error: { kind: "ParseError", message: expect.stringContaining("cell binding") },
  })
  expect(await evalOk(session, "inputs")).toEqual([1, 2])
  const restored = await runtime.experimental.restore(toBytes(await session.save()))
  expect(await evalOk(restored, "inputs")).toEqual([1, 2])
  expect(await evalOk(restored, "readBound()", { bindings: { inputs: { cmd: "pwd" } } })).toBe("pwd")
})

test("await, microtask drain, abort, interrupt of pending host work, and concurrency guard", async () => {
  const started = Promise.withResolvers<void>()
  const gate = Promise.withResolvers<number>()
  let leakedAborted = false
  let danglingAborted = false
  const runtime = Runtime.make({
    globals: () => ({
      double: Host.fn(async ([n]) => Number(n) * 2, { type: "async" }),
      wait: Host.fn(
        (_args, call) => {
          started.resolve()
          call.signal.addEventListener("abort", () => {
            leakedAborted = true
          })
          return gate.promise
        },
        { type: "async" },
      ),
      hang: Host.fn(
        (_args, call) => {
          call.signal.addEventListener("abort", () => {
            danglingAborted = true
          })
          return new Promise(() => {})
        },
        { type: "async" },
      ),
    }),
  })
  const session = runtime.experimental.session()
  expect(await evalOk(session, "let n = await double(6); n")).toBe(12)
  await evalOk(session, "Promise.resolve(3).then((v) => { n += v }); null")
  expect(await evalOk(session, "n")).toBe(15)

  // Save and unload while running are rejected; aborting a running cell keeps prior state and cancels its wait.
  const controller = new AbortController()
  const pending = session.eval("n++; let never = await wait()", { signal: controller.signal })
  await started.promise
  await expect(session.save()).rejects.toThrow(Runtime.SuspendError)

  controller.abort("stop")
  await expect(pending).rejects.toMatchObject({ name: "AbortError", cause: "stop" })
  expect(leakedAborted).toBe(true)
  gate.resolve(10)
  expect(await evalOk(session, "[n, typeof never]")).toEqual([16, "undefined"])

  // Unawaited host call is interrupted when a cell finishes; awaiting it later rejects with a catchable Error.
  await evalOk(session, "const dangling = hang(); 1")
  expect(danglingAborted).toBe(true)
  const restored = await runtime.experimental.restore(toBytes(await session.save()))
  for (const s of [session, restored]) {
    expect(await s.eval("await dangling")).toMatchObject({
      ok: false,
      error: { message: expect.stringContaining("cancelled when the previous cell ended") },
    })
    expect(await evalOk(s, "try { await dangling } catch (e) { return e.message }")).toContain(
      "cancelled when the previous cell ended",
    )
  }
})

test("unsaveable host values like StreamingResponse degrade cleanly across save/restore", async () => {
  const runtime = Runtime.make({
    globals: () => ({
      stream: Host.fn(() => new StreamingResponse(new Response("hello"))),
    }),
  })
  const session = runtime.experimental.session()
  await evalOk(session, "const res = stream(); const status = res.status; null")
  const restored = await runtime.experimental.restore(toBytes(await session.save()))
  expect(await evalOk(restored, "status")).toBe(200)
  expect(await restored.eval("await res.text()")).toMatchObject({ ok: false })
})

test("snapshot validation enforces strict build, maxBytes, and rejects cross-API snapshots", async () => {
  const r1 = Runtime.make({ globals: () => ({ a: Host.fn(() => 1) }) })
  const session = r1.experimental.session()
  await evalOk(session, "const x = 42")
  const snap = await session.save()

  await expect(session.save({ maxBytes: 10 })).rejects.toThrow(Runtime.SuspendError)

  const tampered = fromBytes(toBytes(snap)) as { header: { build: string } }
  tampered.header.build = "other-build"
  await expect(r1.experimental.restore(tampered as unknown as typeof snap)).rejects.toThrow(SnapshotError)

  // Session snapshot cannot be passed to Runtime.resume().
  await expect(r1.resume(snap).run()).rejects.toThrow(SnapshotError)

  // Mid-run snapshot cannot be passed to runtime.experimental.restore().
  const started = Promise.withResolvers<void>()
  const rPark = Runtime.make({
    globals: () => ({
      park: Host.fn(
        () => {
          started.resolve()
          return new Promise(() => {})
        },
        { type: "async", idempotent: true },
      ),
    }),
  })
  const prog = rPark.program("await park()")
  const running = prog.run()
  await started.promise
  const suspended = await prog.suspend()
  await running
  expect(suspended.ok).toBe("suspended")
  if (suspended.ok === "suspended") {
    await expect(rPark.experimental.restore(suspended.state)).rejects.toThrow(SnapshotError)
  }
})

test("bindings() is shallow, bounded, and never invokes getters", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(
    session,
    `
    let label = "hello"
    const items = [1, 2]
    const o = { get fail() { throw "getter ran" } }
    const buf = new Uint8Array(12)
    const large = "x".repeat(200)
  `,
  )
  expect(session.bindings()).toEqual([
    { name: "label", kind: "let", type: "string", sizeHint: 5, preview: '"hello"', cellId: "cell-1", lastCell: 1, loaded: true },
    { name: "items", kind: "const", type: "object", sizeHint: 2, preview: "[Array]", cellId: "cell-1", lastCell: 1, loaded: true },
    { name: "o", kind: "const", type: "object", sizeHint: 1, preview: "[Object]", cellId: "cell-1", lastCell: 1, loaded: true },
    { name: "buf", kind: "const", type: "object", sizeHint: 12, preview: "[Uint8Array]", cellId: "cell-1", lastCell: 1, loaded: true },
    { name: "large", kind: "const", type: "string", sizeHint: 200, preview: `"${"x".repeat(80)}"…`, cellId: "cell-1", lastCell: 1, loaded: true },
  ])
})

test("psychoscript/effect supports experimental.session and experimental.restore", async () => {
  const runtime = EffectRuntime.make({
    globals: () => ({ getNumber: EffectHost.fn(() => Effect.succeed(3), { type: "async" }) }),
  })
  const session = runtime.experimental.session()
  expect(await Effect.runPromise(session.eval("const n = await getNumber(); n"))).toMatchObject({ ok: true, value: 3 })
  const bytes = toBytes(await Effect.runPromise(session.save()))
  const restored = await Effect.runPromise(runtime.experimental.restore(bytes))
  expect(await Effect.runPromise(restored.eval("n * 4"))).toMatchObject({ ok: true, value: 12 })
  expect(restored.bindings()).toHaveLength(1)
})
const makeMemoryStore = (delayMs = 0) => {
  const blobs = new Map<string, Uint8Array>()
  const gets: Array<string> = []
  let seq = 0
  const store: Runtime.SessionStore = {
    put(bytes) {
      const key = `blob_${++seq}`
      const copy = new Uint8Array(bytes)
      if (delayMs === 0) {
        blobs.set(key, copy)
        return key
      }
      return new Promise((resolve) =>
        setTimeout(() => {
          blobs.set(key, copy)
          resolve(key)
        }, delayMs),
      )
    },
    get(key) {
      gets.push(key)
      const data = blobs.get(key)
      if (data === undefined) throw new Error(`missing blob ${key}`)
      if (delayMs === 0) return data
      return new Promise((resolve) => setTimeout(() => resolve(data), delayMs))
    },
  }
  return { store, blobs, gets }
}

test("sync store unloads cold bindings, preserves summaries, and faults lazily on demand", async () => {
  const { store, gets } = makeMemoryStore(0)
  const runtime = Runtime.make()
  const session = runtime.experimental.session({ store })

  await evalOk(session, "const huge = 'ERR\\n'.repeat(5000); const countErr = () => huge.split('ERR').length - 1")
  await evalOk(session, "const untouched = { value: 99 }")
  await evalOk(session, "let overwriteMe = 'old-big-value'")
  await evalOk(session, "const keepMe = 7")

  // Unload huge, untouched, and overwriteMe while keeping countErr and keepMe hot.
  const res = await session.unload(["huge", "untouched", "overwriteMe"])
  expect([...res.unloaded].sort()).toEqual(["huge", "overwriteMe", "untouched"])
  expect(res.skipped).toEqual([])
  expect(gets).toEqual([])

  // bindings() keeps cached summaries without reading the store.
  const hugeInfo = session.bindings().find((b) => b.name === "huge")!
  expect(hugeInfo).toMatchObject({ loaded: false, type: "string", sizeHint: 20000, storeKey: expect.any(String) })
  expect(gets).toEqual([])

  // Untaken conditional branch never faults `untouched`.
  expect(await evalOk(session, "if (false) untouched.value; keepMe")).toBe(7)
  expect(gets).toEqual([])

  // Assigning to a solo unloaded binding overwrites without reading disk.
  expect(await evalOk(session, "overwriteMe = 'fresh'; overwriteMe")).toBe("fresh")
  expect(gets).toEqual([])

  // Assigning to an unloaded const rejects without reading disk.
  expect(await session.eval("untouched = 1")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'untouched'") },
  })
  expect(gets).toEqual([])

  // Hot closure over unloaded `huge` faults `huge` back in seamlessly.
  expect(await evalOk(session, "countErr()")).toBe(5000)
  expect(gets).toHaveLength(1)
  expect(session.bindings().find((b) => b.name === "huge")?.loaded).toBe(true)
  expect(session.bindings().find((b) => b.name === "untouched")?.loaded).toBe(false)
})

test("async store faults without blocking the event loop and supports cold lazy restore", async () => {
  const { store, gets } = makeMemoryStore(25)
  const runtime = Runtime.make()
  const session = runtime.experimental.session({ store })

  await evalOk(session, "const a = { items: [1, 2, 3] }; const helper = (x) => a.items.length + x")
  await evalOk(session, "const cold = 'never-read'.repeat(1000)")
  await session.unload()

  // Root snapshot stays near empty-session baseline (~5.4 KB) instead of holding the 10 KB unloaded string.
  const rootBytes = toBytes(await session.save())
  expect(rootBytes.byteLength).toBeLessThan(8000)

  // Restoring without a store fails loudly.
  await expect(runtime.experimental.restore(rootBytes)).rejects.toThrow(SnapshotError)

  const restored = await runtime.experimental.restore(rootBytes, { store })
  expect(gets).toEqual([])

  // While async store.get is pending (25ms x 2 blobs: `helper` then `a`), event-loop timers keep firing.
  let ticks = 0
  const interval = setInterval(() => {
    ticks++
  }, 5)
  try {
    expect(await evalOk(restored, "helper(10)")).toBe(13)
  } finally {
    clearInterval(interval)
  }
  expect(ticks).toBeGreaterThanOrEqual(2)
  // `cold` was never touched, so only `helper` and `a` were read.
  expect(gets).toHaveLength(2)
  expect(restored.bindings().find((b) => b.name === "cold")?.loaded).toBe(false)
})

test("shared objects, ArrayBuffers, and private closure state unload as one island and respect pinned roots", async () => {
  const { store, gets } = makeMemoryStore(0)
  const runtime = Runtime.make()
  const session = runtime.experimental.session({ store })

  await evalOk(
    session,
    `
    const shared = { n: 1 }; const alias = shared
    const ab = new ArrayBuffer(8); const view1 = new Uint8Array(ab); const view2 = new DataView(ab)
    view1[0] = 42
    const pair = (() => { let s = 10; return [() => s, (v) => { s = v }] })()
    const getS = pair[0]; const setS = pair[1]
    const hotObj = { id: 1 }; const linkedToHot = { ref: hotObj }
    const protoObj = { tag: "p" }; Object.prototype.sharedTag = protoObj
    const linkedToProto = { p: protoObj }
    const standalone = { ok: true }
  `,
  )

  // Asking to unload `shared` without `alias` skips `shared` because `alias` stays hot.
  const partial = await session.unload(["shared", "linkedToHot", "linkedToProto", "standalone"])
  expect(partial.unloaded).toEqual(["standalone"])
  expect([...partial.skipped].sort()).toEqual(["linkedToHot", "linkedToProto", "shared"])

  // Unloading both members of each shared group writes one blob per island.
  const both = await session.unload(["shared", "alias", "view1", "view2", "ab", "pair", "getS", "setS"])
  expect(both.skipped).toEqual([])
  expect(both.keys).toHaveLength(3)

  const restored = await runtime.experimental.restore(toBytes(await session.save()), { store })
  expect(await evalOk(restored, "shared === alias && (shared.n = 9, alias.n === 9)")).toBe(true)
  expect(await evalOk(restored, "view2.getUint8(0) === 42 && (view1[1] = 7, view2.getUint8(1) === 7)")).toBe(true)
  expect(await evalOk(restored, "setS(55); getS()")).toBe(55)
  // Overwriting one member of an unloaded shared island faults its sibling safely (even switching const -> let).
  await restored.unload(["shared", "alias"])
  await evalOk(restored, "let alias = 0")
  expect(await evalOk(restored, "shared.n")).toBe(9)
  expect(gets.length).toBeGreaterThanOrEqual(4)
})

test("late-declared global reads fault unloaded variables cleanly", async () => {
  const { store } = makeMemoryStore(5)
  const session = Runtime.make().experimental.session({ store })
  await evalOk(session, "const readLate = () => lateVal; const typeLate = () => typeof lateVal")
  await evalOk(session, "const lateVal = 'hello-late'")
  await session.unload(["lateVal"])
  expect(await evalOk(session, "typeLate()")).toBe("string")
  await session.unload(["lateVal"])
  expect(await evalOk(session, "readLate()")).toBe("hello-late")
})

test("aborting during an async fault leaves the unloaded cell intact for the next call", async () => {
  const started = Promise.withResolvers<void>()
  const release = Promise.withResolvers<void>()
  const blobs = new Map<string, Uint8Array>()
  let count = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `k_${++count}`
      blobs.set(k, new Uint8Array(bytes))
      return k
    },
    get: async (key) => {
      started.resolve()
      await release.promise
      return blobs.get(key)!
    },
  }
  const session = Runtime.make().experimental.session({ store })
  await evalOk(session, "const x = 123")
  await session.unload(["x"])

  const controller = new AbortController()
  const p = session.eval("x + 1", { signal: controller.signal })
  await started.promise
  controller.abort("cancelled")
  await expect(p).rejects.toMatchObject({ name: "AbortError", cause: "cancelled" })
  release.resolve()
  await new Promise((r) => setTimeout(r, 10))

  // Cell is still cleanly unloaded and loads properly on the next call.
  expect(session.bindings().find((b) => b.name === "x")?.loaded).toBe(false)
  expect(await evalOk(session, "x + 1")).toBe(124)
})

test("fork/revert snapshots safely share immutable store blobs across independent mutations", async () => {
  const { store } = makeMemoryStore(0)
  const runtime = Runtime.make()
  const s = runtime.experimental.session({ store })
  await evalOk(s, "const arr = [1, 2, 3]")
  await s.unload(["arr"])
  const checkpoint = toBytes(await s.save())

  // Fork A mutates `arr`; Fork B still sees the original `[1, 2, 3]`.
  const forkA = await runtime.experimental.restore(checkpoint, { store })
  const forkB = await runtime.experimental.restore(checkpoint, { store })
  await evalOk(forkA, "arr.push(99)")
  await forkA.unload(["arr"])
  expect(await evalOk(forkA, "arr")).toEqual([1, 2, 3, 99])
  expect(await evalOk(forkB, "arr")).toEqual([1, 2, 3])
})

test("psychoscript/effect supports unload and async store restore", async () => {
  const { store } = makeMemoryStore(5)
  const runtime = EffectRuntime.make()
  const session = runtime.experimental.session({ store })
  await Effect.runPromise(session.eval("const data = [10, 20, 30]"))
  const unloaded = await Effect.runPromise(session.unload())
  expect(unloaded.unloaded).toEqual(["data"])
  const bytes = toBytes(await Effect.runPromise(session.save()))
  const restored = await Effect.runPromise(runtime.experimental.restore(bytes, { store }))
  expect(await Effect.runPromise(restored.eval("data[1]"))).toMatchObject({ ok: true, value: 20 })
})

test("unload throws SuspendError when no store is configured", async () => {
  const session = Runtime.make().experimental.session()
  await evalOk(session, "const x = 1")
  await expect(session.unload()).rejects.toThrow(Runtime.SuspendError)
})
test("sync abort inside host call does not livelock a synchronous store fault", async () => {
  const { store, gets } = makeMemoryStore(0)
  const controller = new AbortController()
  const runtime = Runtime.make({
    globals: () => ({
      triggerAbort: Host.fn(() => {
        controller.abort("sync-stop")
        return 1
      }),
    }),
  })
  const session = runtime.experimental.session({ store })
  await evalOk(session, "const x = 42")
  await session.unload(["x"])
  await expect(session.eval("triggerAbort(); x", { signal: controller.signal })).rejects.toMatchObject({
    name: "AbortError",
    cause: "sync-stop",
  })
  expect(gets).toEqual([])
  expect(session.bindings().find((b) => b.name === "x")?.loaded).toBe(false)
})

test("concurrent host completion does not trigger duplicate async store.get calls", async () => {
  const gate = Promise.withResolvers<void>()
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  let getCalls = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `k${++seq}`
      blobs.set(k, new Uint8Array(bytes))
      return k
    },
    get: async (key) => {
      getCalls++
      await gate.promise
      return blobs.get(key)!
    },
  }
  const hostDone = Promise.withResolvers<number>()
  const runtime = Runtime.make({
    globals: () => ({
      fast: Host.fn(() => hostDone.promise, { type: "async" }),
    }),
  })
  const session = runtime.experimental.session({ store })
  await evalOk(session, "const x = { n: 10 }")
  await session.unload(["x"])

  const p = session.eval("const h = fast(); const v = x.n; v + (await h)")
  await new Promise((r) => setTimeout(r, 10))
  // Settle concurrent host call while store.get is still blocked.
  hostDone.resolve(5)
  await new Promise((r) => setTimeout(r, 10))
  gate.resolve()
  expect(await p).toMatchObject({ ok: true, value: 15 })
  expect(getCalls).toBe(1)
})

test("late store.get after timeoutMs does not mutate idle session state", async () => {
  const gate = Promise.withResolvers<void>()
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `k${++seq}`
      blobs.set(k, new Uint8Array(bytes))
      return k
    },
    get: async (key) => {
      await gate.promise
      return blobs.get(key)!
    },
  }
  const runtime = Runtime.make({ limits: { timeoutMs: 25 } })
  const session = runtime.experimental.session({ store })
  await evalOk(session, "const x = 99")
  await session.unload(["x"])

  expect(await session.eval("x")).toMatchObject({ ok: false, error: { kind: "TimeoutExceeded" } })
  gate.resolve()
  await new Promise((r) => setTimeout(r, 10))
  expect(session.bindings().find((b) => b.name === "x")?.loaded).toBe(false)
  expect(await evalOk(session, "x")).toBe(99)
})

test("unload skips Promise resolvers and live unsaveable host handles cleanly", async () => {
  const { store } = makeMemoryStore(0)
  const runtime = Runtime.make({
    globals: () => ({
      stream: Host.fn(() => new StreamingResponse(new Response("ok"))),
    }),
  })
  const session = runtime.experimental.session({ store })
  await evalOk(session, "let resolveP; const p = new Promise((r) => { resolveP = r }); const res = stream(); const ok = 'yes'; null")
  const out = await session.unload(["resolveP", "res", "ok"])
  expect(out.unloaded).toEqual(["ok"])
  expect([...out.skipped].sort()).toEqual(["res", "resolveP"])
  // Live stream handle was not degraded to LostNative while staying resident.
  expect(await evalOk(session, "await res.text()")).toBe("ok")
  // Resolver still works in memory.
  expect(await evalOk(session, "resolveP(7); await p")).toBe(7)
})

test("unloaded closure over an orphan TDZ cell still works after the cell is later initialized", async () => {
  const { store } = makeMemoryStore(0)
  const session = Runtime.make().experimental.session({ store })
  await evalOk(session, "let escaped")
  await session.eval("escaped = () => laterInit; let laterInit = (() => { throw 'boom' })()")
  const out = await session.unload(["escaped"])
  expect(out.unloaded).toEqual(["escaped"])
  // Promote orphan to live binding while `escaped` is unloaded.
  await evalOk(session, "let laterInit = 777")
  expect(await evalOk(session, "escaped()")).toBe(777)
})
test("zero-capture functions unload as separate islands without pinning each other via EMPTY_CELLS", async () => {
  const { store } = makeMemoryStore(0)
  const session = Runtime.make().experimental.session({ store })
  await evalOk(session, "const f1 = () => 1; const f2 = () => 2; const hot = () => 3")
  const out = await session.unload(["f1", "f2"])
  expect(out.skipped).toEqual([])
  expect([...out.unloaded].sort()).toEqual(["f1", "f2"])
  expect(out.keys).toHaveLength(2)
  expect(await evalOk(session, "f1() + f2() + hot()")).toBe(6)
})

test("corrupted store blob rejects with SnapshotError instead of leaking into guest try/catch", async () => {
  const store: Runtime.SessionStore = {
    put: () => "bad-key",
    get: () => new TextEncoder().encode("not-valid-json{"),
  }
  const session = Runtime.make().experimental.session({ store })
  await evalOk(session, "const secret = 123")
  await session.unload(["secret"])
  await expect(session.eval("try { return secret } catch (e) { return e.message }")).rejects.toThrow(SnapshotError)
})

test("session.program supports mid-cell suspend and resume across durable host calls and chained restarts", async () => {
  const started = Promise.withResolvers<string>()
  const gate1 = Promise.withResolvers<number>()
  const started2 = Promise.withResolvers<void>()
  const gate2 = Promise.withResolvers<number>()
  const makeRt = () =>
    Runtime.make({
      globals: (run) => ({
        step1: Host.durableFn<{ ticket: string }>({
          start: (args) => {
            const label = String(args[0])
            run.metadata = { seen: label }
            started.resolve(label)
            return { ticket: label }
          },
          wait: async (data) => {
            const v = await gate1.promise
            return `${data.ticket}:${v}`
          },
          cancel: () => {},
        }),
        step2: Host.fn(
          async (args) => {
            started2.resolve()
            return (args[0] as number) + (await gate2.promise)
          },
          { type: "async", idempotent: true },
        ),
      }),
    })

  const rt1 = makeRt()
  const s1 = rt1.experimental.session()
  await evalOk(s1, "const base = 10")

  const cell = s1.program(
    `
      console.log("before-1")
      let early = base + 5
      const a = await step1(inputs.tag)
      console.log("between")
      const b = await step2(early)
      return { a, b, tag: inputs.tag }
    `,
    { bindings: { inputs: { tag: "job" } } },
  )
  const run1 = cell.run()
  expect(await started.promise).toBe("job")
  const susp1 = await cell.suspend()
  expect(susp1.ok).toBe("suspended")
  expect(await run1).toEqual(susp1)
  if (susp1.ok !== "suspended") throw new Error("expected suspended")
  expect(susp1.state.header.session?.suspended).toBe(true)

  // Detached pre-handoff session refuses further operations.
  await expect(s1.save()).rejects.toThrow(Runtime.SuspendError)
  await expect(s1.eval("1")).rejects.toThrow("suspended")

  // Idle restore rejects suspended snapshots; resume rejects idle snapshots.
  const rt2 = makeRt()
  await expect(rt2.experimental.restore(toBytes(susp1.state))).rejects.toThrow(SnapshotError)
  const idleSnap = await rt2.experimental.session().save()
  await expect(rt2.experimental.resume(toBytes(idleSnap))).rejects.toThrow(SnapshotError)

  // Resume #1 -> finish step1 -> hit step2 -> suspend a second time.
  const r2 = await rt2.experimental.resume(toBytes(susp1.state))
  await expect(r2.session.save()).rejects.toThrow(Runtime.SuspendError)
  const run2 = r2.program.run()
  gate1.resolve(7)
  await started2.promise
  const susp2 = await r2.program.suspend()
  expect(susp2.ok).toBe("suspended")
  expect(await run2).toEqual(susp2)
  if (susp2.ok !== "suspended") throw new Error("expected second suspend")

  // Resume #2 -> complete cell -> verify logs, metadata, inputs cleanup, and subsequent eval + save.
  const rt3 = makeRt()
  const r3 = await rt3.experimental.resume(toBytes(susp2.state))
  gate2.resolve(27)
  const done = await r3.program.run()
  expect(done.ok).toBe(true)
  if (done.ok !== true) throw new Error("expected ok")
  expect(done.value).toEqual({ a: "job:7", b: 42, tag: "job" })
  expect(done.logs).toEqual(["before-1", "between"])
  expect(done.metadata).toEqual({ seen: "job" })

  // Per-cell `inputs` were cleaned up on finish, and all bindings from before & during the cell persist.
  expect(await evalOk(r3.session, "[typeof inputs, base, early, a, b]")).toEqual(["undefined", 10, 15, "job:7", 42])
  const savedIdle = await r3.session.save()
  expect(savedIdle.header.session?.suspended).toBeUndefined()
  const restoredIdle = await rt3.experimental.restore(toBytes(savedIdle))
  expect(await evalOk(restoredIdle, "[base, early, a, b]")).toEqual([10, 15, "job:7", 42])
})

test("mid-cell suspend preserves orphan TDZ adoption and const/let redeclaration rollback on throw", async () => {
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `b${++seq}`
      blobs.set(k, bytes)
      return k
    },
    get: (key) => blobs.get(key)!,
  }
  let entered = Promise.withResolvers<void>()
  let gate = Promise.withResolvers<number>()
  const makeRt = () =>
    Runtime.make({
      globals: () => ({
        wait: Host.fn(
          async () => {
            entered.resolve()
            return await gate.promise
          },
          { type: "async", idempotent: true },
        ),
      }),
    })

  const rt1 = makeRt()
  const s1 = rt1.experimental.session({ store })
  // Create an orphan TDZ cell captured by readLate, plus a const binding unloaded to store.
  const first = await s1.eval(`
    function readLate() { return late }
    throw new Error("boom")
    let late = 99
  `)
  expect(first.ok).toBe(false)
  await evalOk(s1, "const cold = { n: 1 }")
  await evalOk(s1, "const hot = 5")
  await s1.unload(["cold"])

  // Suspend mid-await while adopting `late` (orphan), rekind-ing unloaded `cold` and loaded `hot`.
  const p = s1.program(`
    let partial = 1
    let late = await wait()
    let cold = { n: 2 }
    let hot = 6
  `)
  const runP = p.run()
  await entered.promise
  const susp = await p.suspend()
  expect(susp.ok).toBe("suspended")
  await runP
  if (susp.ok !== "suspended") throw new Error("expected suspended")

  // Branch A: resume and throw -> `late` returns to orphans, `cold` & `hot` roll back to const, `partial` persists.
  entered = Promise.withResolvers<void>()
  gate = Promise.withResolvers<number>()
  const rtA = makeRt()
  const resA = await rtA.experimental.resume(toBytes(susp.state), { store })
  gate.reject(new Error("fail-after-resume"))
  const outA = await resA.program.run()
  expect(outA.ok).toBe(false)
  expect(await evalOk(resA.session, "partial")).toBe(1)
  expect((await resA.session.eval("readLate()")).ok).toBe(false)
  expect((await resA.session.eval("cold = 0")).ok).toBe(false)
  expect((await resA.session.eval("hot = 0")).ok).toBe(false)
  expect(await evalOk(resA.session, "cold.n")).toBe(1)

  // Branch B: resume same snapshot and succeed -> `readLate()` reads the adopted cell value!
  entered = Promise.withResolvers<void>()
  gate = Promise.withResolvers<number>()
  const rtB = makeRt()
  const resB = await rtB.experimental.resume(toBytes(susp.state), { store })
  gate.resolve(77)
  const outB = await resB.program.run()
  expect(outB.ok).toBe(true)
  expect(await evalOk(resB.session, "[readLate(), cold.n, hot]")).toEqual([77, 2, 6])
})

test("mid-cell suspend works while awaiting an async SessionStore.get fault", async () => {
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  let faultStarted = Promise.withResolvers<void>()
  let faultGate = Promise.withResolvers<void>()
  let holdFault = true
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `k${++seq}`
      blobs.set(k, bytes)
      return k
    },
    get: async (key) => {
      if (holdFault) {
        faultStarted.resolve()
        await faultGate.promise
      }
      return blobs.get(key)!
    },
  }
  const rt = Runtime.make()
  const s = rt.experimental.session({ store })
  await evalOk(s, 'const big = "hello-world"')
  await s.unload(["big"])

  const p = s.program("const len = big.length; return len")
  const runP = p.run()
  await faultStarted.promise
  const susp = await p.suspend()
  expect(susp.ok).toBe("suspended")
  await runP
  // Release stale fault on the detached session — must not throw or corrupt anything.
  faultGate.resolve()
  if (susp.ok !== "suspended") throw new Error("expected suspended")

  holdFault = false
  const resumed = await rt.experimental.resume(toBytes(susp.state), { store })
  const out = await resumed.program.run()
  expect(out).toMatchObject({ ok: true, value: 11 })
  expect(await evalOk(resumed.session, "len")).toBe(11)
})

test("session.program rejects suspend during a non-idempotent call and lets it finish", async () => {
  const started = Promise.withResolvers<void>()
  const gate = Promise.withResolvers<string>()
  const rt = Runtime.make({
    globals: () => ({
      sideEffect: Host.fn(
        async () => {
          started.resolve()
          return await gate.promise
        },
        { type: "async" },
      ),
    }),
  })
  const s = rt.experimental.session()
  const p = s.program("const r = await sideEffect(); return r")
  const runP = p.run()
  await started.promise
  await expect(p.suspend()).rejects.toThrow(Runtime.SuspendError)
  gate.resolve("done")
  expect(await runP).toMatchObject({ ok: true, value: "done" })
  expect(await evalOk(s, "r")).toBe("done")
})

test("psychoscript/effect supports session.program suspend and experimental.resume", async () => {
  const started = Promise.withResolvers<void>()
  const gate = Promise.withResolvers<number>()
  const makeRt = () =>
    EffectRuntime.make({
      globals: () => ({
        fetchNum: EffectHost.fn(
          () =>
            Effect.promise(async () => {
              started.resolve()
              return await gate.promise
            }),
          { type: "async", idempotent: true },
        ),
      }),
    })

  const rt1 = makeRt()
  const s1 = rt1.experimental.session()
  await Effect.runPromise(s1.eval("const k = 3"))
  const prog = s1.program("const v = k * (await fetchNum()); return v")
  const running = Effect.runPromise(prog.run())
  await started.promise
  const suspended = await Effect.runPromise(prog.suspend())
  expect(suspended.ok).toBe("suspended")
  await running
  if (suspended.ok !== "suspended") throw new Error("expected suspended")

  const rt2 = makeRt()
  const resumed = await Effect.runPromise(rt2.experimental.resume(toBytes(suspended.state)))
  gate.resolve(14)
  const ended = await Effect.runPromise(resumed.program.run())
  expect(ended).toMatchObject({ ok: true, value: 42 })
  const check = await Effect.runPromise(resumed.session.eval("v"))
  expect(check).toMatchObject({ ok: true, value: 42 })
})

test("idle session restore allows added, updated, and unused removed host globals", async () => {
  const r1 = Runtime.make({
    globals: () => ({
      keep: Host.fn(() => "v1"),
      oldFn: Host.fn(() => 99),
      oldObj: { nested: Host.fn(() => "gone") },
      oldPrim: "v1",
      oldNs: Host.namespace({ keys: () => ["ping"], resolve: () => Host.fn(() => "pong") }),
      Math: { custom: true },
      ver: "1.0",
    }),
  })
  const s1 = r1.experimental.session({ bindings: { keptBinding: "ok", becomesHost: "from-binding" } })
  expect(await evalOk(s1, "const count = 5; [keep(), oldFn(), oldPrim, oldNs.ping(), Math.custom, ver, becomesHost]")).toEqual([
    "v1",
    99,
    "v1",
    "pong",
    true,
    "1.0",
    "from-binding",
  ])
  const snap1 = toBytes(await s1.save())

  // Original session keeps its own host globals intact after save().
  expect(await evalOk(s1, "[oldFn(), Math.custom]")).toEqual([99, true])

  const r2 = Runtime.make({
    globals: () => ({
      keep: Host.fn(() => "v2"),
      added: Host.fn(([n]) => Number(n) * 3),
      addedNs: Host.namespace({ keys: () => ["hi"], resolve: () => Host.fn(() => "hello") }),
      ver: "2.0",
      becomesHost: "from-host",
    }),
  })
  const s2 = await r2.experimental.restore(snap1)
  expect(
    await evalOk(
      s2,
      `[count, keep(), added(7), addedNs.hi(), ver, keptBinding, becomesHost, Math.max(2, 9), typeof oldFn, typeof oldObj, typeof oldPrim, typeof oldNs]`,
    ),
  ).toEqual([5, "v2", 21, "hello", "2.0", "ok", "from-host", 9, "undefined", "undefined", "undefined", "undefined"])

  // Re-saving under r2 and restoring into r3 with 'added' removed also succeeds.
  const r3 = Runtime.make({ globals: () => ({ keep: Host.fn(() => "v3") }) })
  const s3 = await r3.experimental.restore(toBytes(await s2.save()))
  expect(await evalOk(s3, "[count, keep(), keptBinding, typeof added, typeof addedNs]")).toEqual([
    5,
    "v3",
    "ok",
    "undefined",
    "undefined",
  ])
})

test("idle session restore rejects missing referenced, mutated, or snapshot-hooked host globals", async () => {
  // Direct reference to removed host function.
  const rWithFn = Runtime.make({ globals: () => ({ oldFn: Host.fn(() => 1) }) })
  const rEmpty = Runtime.make()
  const sRef = rWithFn.experimental.session()
  await evalOk(sRef, "const saved = oldFn; const count = 5")
  await expect(rEmpty.experimental.restore(toBytes(await sRef.save()))).rejects.toThrow(SnapshotError)

  // Closure mentioning removed host global by name restores; throws ReferenceError only if called.
  const sClosure = rWithFn.experimental.session()
  await evalOk(sClosure, "const ask = () => oldFn(); const count = 5")
  const rClosure = await rEmpty.experimental.restore(toBytes(await sClosure.save()))
  expect(await evalOk(rClosure, "count")).toBe(5)
  expect(await rClosure.eval("ask()")).toMatchObject({
    ok: false,
    error: { kind: "ExecutionFailure", message: expect.stringContaining("ReferenceError") },
  })

  // Direct HostNamespace reference restores and throws TypeError when called after removal.
  const rWithNs = Runtime.make({
    globals: () => ({ tools: Host.namespace({ keys: () => ["a"], resolve: () => Host.fn(() => 1) }) }),
  })
  const sNs = rWithNs.experimental.session()
  await evalOk(sNs, "const savedTools = tools")
  const rNs = await rEmpty.experimental.restore(toBytes(await sNs.save()))
  expect(await rNs.eval("savedTools.a()")).toMatchObject({
    ok: false,
    error: { kind: "ExecutionFailure", message: expect.stringContaining("TypeError") },
  })

  // Mutated host object removed in restoring runtime rejects with SnapshotError.
  const rWithObj = Runtime.make({ globals: () => ({ cfg: { a: 1 } }) })
  const sMut = rWithObj.experimental.session()
  await evalOk(sMut, "cfg.a = 2")
  await expect(rEmpty.experimental.restore(toBytes(await sMut.save()))).rejects.toThrow(SnapshotError)

  // HostValue whose owner lost snapshot hooks rejects with SnapshotError.
  const makeHandle = (value: number) => ({ read: () => value })
  const rWithHooks = Runtime.make({
    globals: () => ({
      open: Host.fn(([n]) => makeHandle(Number(n)), {
        snapshot: {
          encode: (h) => ({ value: (h as { read: () => number }).read() }),
          decode: (d) => makeHandle((d as { value: number }).value),
        },
      }),
    }),
  })
  const rNoHooks = Runtime.make({
    globals: () => ({ open: Host.fn(([n]) => makeHandle(Number(n))) }),
  })
  const sHook = rWithHooks.experimental.session()
  await evalOk(sHook, "const h = open(7)")
  await expect(rNoHooks.experimental.restore(toBytes(await sHook.save()))).rejects.toThrow(SnapshotError)
})

test("unloaded islands fault in across host changes and reject missing referenced host globals", async () => {
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const key = `b${++seq}`
      blobs.set(key, bytes)
      return key
    },
    get: (key) => blobs.get(key)!,
  }

  const r1 = Runtime.make({ globals: () => ({ oldFn: Host.fn(() => 123) }) })
  const s1 = r1.experimental.session({ store })
  await evalOk(s1, "const healthy = { v: 10 }; const ref = oldFn")
  const unloaded = await s1.unload(["healthy", "ref"])
  expect([...unloaded.unloaded].sort()).toEqual(["healthy", "ref"])
  const saved = toBytes(await s1.save())

  const r2 = Runtime.make({ globals: () => ({ newFn: Host.fn(() => 456) }) })
  const s2 = await r2.experimental.restore(saved, { store })
  expect(await evalOk(s2, "[healthy.v, newFn()]")).toEqual([10, 456])

  // Faulting in the island referencing removed oldFn throws SnapshotError, bypassing guest try/catch.
  await expect(s2.eval("try { return ref() } catch (e) { return e.message }")).rejects.toThrow(SnapshotError)

  // Non-string raw.hosts in island blob is still rejected.
  const healthyKey = s1.bindings().find((b) => b.name === "healthy")!.storeKey!
  const tampered = JSON.parse(new TextDecoder().decode(blobs.get(healthyKey)!)) as { hosts: unknown }
  tampered.hosts = 42
  blobs.set(healthyKey, new TextEncoder().encode(JSON.stringify(tampered)))
  const s3 = await r2.experimental.restore(saved, { store })
  await expect(s3.eval("healthy.v")).rejects.toThrow(SnapshotError)
})

test("mid-cell experimental.resume stays strict on host globals", async () => {
  const started = Promise.withResolvers<void>()
  const makePark = () =>
    Host.fn(
      () => {
        started.resolve()
        return new Promise(() => {})
      },
      { type: "async", idempotent: true },
    )
  const r1 = Runtime.make({ globals: () => ({ park: makePark() }) })
  const r2 = Runtime.make({ globals: () => ({ park: makePark(), extra: Host.fn(() => 1) }) })
  const s1 = r1.experimental.session()
  const prog = s1.program("return await park()")
  const running = prog.run()
  await started.promise
  const suspended = await prog.suspend()
  await running
  expect(suspended.ok).toBe("suspended")
  if (suspended.ok !== "suspended") throw new Error("expected suspended")
  await expect(r2.experimental.resume(toBytes(suspended.state))).rejects.toThrow(SnapshotError)
})

test("concurrent cells interleave across await, share bindings, and isolate logs, runId, keys, and per-cell bindings", async () => {
  const gateA = Promise.withResolvers<string>()
  const gateB = Promise.withResolvers<string>()
  const seen: Array<{ readonly key: string; readonly runId: string; readonly label: string }> = []
  const rt = Runtime.make({
    globals: (run) => ({
      who: Host.fn(() => run.id),
      waitFor: Host.fn(
        async ([label], call) => {
          seen.push({ key: call.key, runId: run.id, label: String(label) })
          return label === "A" ? await gateA.promise : await gateB.promise
        },
        { type: "async" },
      ),
    }),
  })
  const session = rt.experimental.session({ runId: "base", bindings: { shared: "from-session" } })
  await evalOk(session, "function readInput() { return inputs.name }")

  const cellA = session.eval(
    `
    console.log("A:start:" + inputs.name + ":" + who());
    const a = await waitFor("A");
    console.log("A:end:" + readInput() + ":" + who());
    return { a, input: inputs.name, shared, who: who() };
  `,
    { runId: "run-A", bindings: { inputs: { name: "alpha" } } },
  )
  const cellB = session.eval(
    `
    console.log("B:start:" + inputs.name + ":" + who());
    const b = await waitFor("B");
    console.log("B:end:" + readInput() + ":" + who());
    return { b, input: inputs.name, shared, who: who() };
  `,
    { runId: "run-B", bindings: { inputs: { name: "beta" }, shared: "from-B" } },
  )

  // Let B finish before A.
  gateB.resolve("done-B")
  const resB = await cellB
  expect(resB).toMatchObject({
    ok: true,
    value: { b: "done-B", input: "beta", shared: "from-B", who: "run-B" },
    logs: ["B:start:beta:run-B", "B:end:beta:run-B"],
  })
  // Session is still busy while A is running.
  await expect(session.save()).rejects.toThrow(Runtime.SuspendError)

  gateA.resolve("done-A")
  const resA = await cellA
  expect(resA).toMatchObject({
    ok: true,
    value: { a: "done-A", input: "alpha", shared: "from-session", who: "run-A" },
    logs: ["A:start:alpha:run-A", "A:end:alpha:run-A"],
  })

  expect(seen).toEqual([
    { key: "run-A:1", runId: "run-A", label: "A" },
    { key: "run-B:1", runId: "run-B", label: "B" },
  ])
  // Both cells' declarations persist and temporary bindings are cleaned up.
  expect(await evalOk(session, "[a, b, shared, typeof inputs, who()]")).toEqual([
    "done-A",
    "done-B",
    "from-session",
    "undefined",
    "base",
  ])
  const restored = await rt.experimental.restore(toBytes(await session.save()))
  expect(await evalOk(restored, "[a, b]")).toEqual(["done-A", "done-B"])
})

test("concurrent cell abort and timeout affect only the targeted cell", async () => {
  const startedA = Promise.withResolvers<void>()
  const startedB = Promise.withResolvers<void>()
  const gateA = Promise.withResolvers<string>()
  let abortedA = false
  let abortedB = false
  const rt = Runtime.make({
    globals: () => ({
      park: Host.fn(
        ([which], call) => {
          if (which === "A") {
            startedA.resolve()
            call.signal.addEventListener("abort", () => {
              abortedA = true
            })
            return gateA.promise
          }
          startedB.resolve()
          call.signal.addEventListener("abort", () => {
            abortedB = true
          })
          return new Promise(() => {})
        },
        { type: "async" },
      ),
    }),
  })
  const s = rt.experimental.session()
  const ctrlB = new AbortController()
  const runA = s.eval('const a = await park("A"); return a')
  const runB = s.eval('const b = await park("B"); return b', { signal: ctrlB.signal })
  await Promise.all([startedA.promise, startedB.promise])

  ctrlB.abort("cancel-b")
  await expect(runB).rejects.toMatchObject({ name: "AbortError", cause: "cancel-b" })
  expect(abortedB).toBe(true)
  expect(abortedA).toBe(false)

  gateA.resolve("still-alive")
  expect(await runA).toMatchObject({ ok: true, value: "still-alive" })
  expect(await evalOk(s, "[a, typeof b]")).toEqual(["still-alive", "undefined"])

  // Per-cell timeout: slow cell times out while fast sibling finishes cleanly.
  const startedSlow = Promise.withResolvers<void>()
  const rtTimeout = Runtime.make({
    limits: { timeoutMs: 60 },
    globals: () => ({
      slow: Host.fn(
        () => {
          startedSlow.resolve()
          return new Promise(() => {})
        },
        { type: "async" },
      ),
    }),
  })
  const st = rtTimeout.experimental.session()
  const slowCell = st.eval("const s = await slow(); return s")
  await startedSlow.promise
  expect(await evalOk(st, "const fast = 7; fast")).toBe(7)
  expect(await slowCell).toMatchObject({ ok: false, error: { kind: "TimeoutExceeded" } })
  expect(await evalOk(st, "[fast, typeof s]")).toEqual([7, "undefined"])
})

test("concurrent cell TDZ gives a clear error when reading or writing another running cell's uninitialized binding", async () => {
  const started = Promise.withResolvers<void>()
  const gate = Promise.withResolvers<number>()
  const gateOther = Promise.withResolvers<void>()
  const rt = Runtime.make({
    globals: () => ({
      slow: Host.fn(
        () => {
          started.resolve()
          return gate.promise
        },
        { type: "async" },
      ),
      other: Host.fn(() => gateOther.promise, { type: "async" }),
    }),
  })
  const s = rt.experimental.session()
  await evalOk(s, "const lateRead = () => x")

  const cellA = s.eval("const x = await slow(); var z = 99; return x")
  await started.promise

  // Direct read, assignment, and late-bound closure all report the running-cell TDZ error.
  expect(await s.eval("x")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("another running cell declared it") },
  })
  expect(await s.eval("x = 1")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("another running cell declared it") },
  })
  expect(await s.eval("lateRead()")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("another running cell declared it") },
  })
  // Defining a closure capturing x without calling it succeeds (runtime TDZ, no false positive).
  await evalOk(s, "const readLater = () => x")
  // var is hoisted to undefined per normal JS semantics.
  expect(await evalOk(s, "typeof z")).toBe("undefined")

  // A sibling that awaits until after Cell A finishes reads the initialized x.
  const waiter = s.eval("await other(); return x")
  gate.resolve(42)
  expect(await cellA).toMatchObject({ ok: true, value: 42 })
  gateOther.resolve()
  expect(await waiter).toMatchObject({ ok: true, value: 42 })
  expect(await evalOk(s, "[readLater(), lateRead(), z]")).toEqual([42, 42, 99])
})

test("cross-cell promise resolution preserves each cell's own logs and bindings", async () => {
  const rt = Runtime.make({
    globals: () => ({
      tick: Host.fn(async () => undefined, { type: "async" }),
    }),
  })
  const s = rt.experimental.session()
  await evalOk(s, "let wake; const ready = new Promise((r) => { wake = r })")

  const cellA = s.eval('await tick(); const v = await ready; console.log("A:" + tag + ":" + v); return v', {
    bindings: { tag: "alpha" },
  })
  const cellB = s.eval('await tick(); wake(123); console.log("B:" + tag); return "ok"', {
    bindings: { tag: "beta" },
  })
  const [resA, resB] = await Promise.all([cellA, cellB])
  expect(resA).toMatchObject({ ok: true, value: 123, logs: ["A:alpha:123"] })
  expect(resB).toMatchObject({ ok: true, value: "ok", logs: ["B:beta"] })
})

test("concurrent fault-in of the same unloaded island deduplicates store.get calls", async () => {
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  let gets = 0
  const gate = Promise.withResolvers<void>()
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `b${++seq}`
      blobs.set(k, bytes)
      return k
    },
    get: async (key) => {
      gets++
      await gate.promise
      return blobs.get(key)!
    },
  }
  const s = Runtime.make().experimental.session({ store })
  await evalOk(s, "const big = [1, 2, 3, 4]")
  await s.unload(["big"])

  const p1 = s.eval("big.length")
  const p2 = s.eval("big[3]")
  await Promise.resolve()
  gate.resolve()
  expect(await p1).toMatchObject({ ok: true, value: 4 })
  expect(await p2).toMatchObject({ ok: true, value: 4 })
  expect(gets).toBe(1)
})

test("multi-cell session.suspend and experimental.resume preserve logs, bindings, runIds, and per-fiber Effect services", async () => {
  const startedA = Promise.withResolvers<void>()
  const startedB = Promise.withResolvers<void>()
  const gateA = Promise.withResolvers<number>()
  const gateB = Promise.withResolvers<number>()
  let phase = 1
  const makeRt = () =>
    Runtime.make({
      globals: () => ({
        step: Host.fn(
          async ([which]) => {
            if (phase === 1) {
              if (which === "A") startedA.resolve()
              else startedB.resolve()
              return new Promise(() => {})
            }
            return which === "A" ? await gateA.promise : await gateB.promise
          },
          { type: "async", idempotent: true },
        ),
      }),
    })

  const rt1 = makeRt()
  const s1 = rt1.experimental.session()
  await expect(s1.suspend()).rejects.toThrow(Runtime.SuspendError)
  await evalOk(s1, "const base = 10")

  const progA = s1.program('console.log("a1:" + inputs.k); const a = base + (await step("A")); console.log("a2:" + inputs.k); return a', {
    runId: "cell-A",
    bindings: { inputs: { k: "ka" } },
  })
  const progB = s1.program('console.log("b1:" + inputs.k); const b = base + (await step("B")); console.log("b2:" + inputs.k); return b', {
    runId: "cell-B",
    bindings: { inputs: { k: "kb" } },
  })
  const runA = progA.run()
  const runB = progB.run()
  await Promise.all([startedA.promise, startedB.promise])

  const susp = await s1.suspend()
  expect(susp.ok).toBe("suspended")
  expect(await runA).toEqual(susp)
  expect(await runB).toEqual(susp)

  phase = 2
  const rt2 = makeRt()
  const resumed = await rt2.experimental.resume(toBytes(susp.state))
  expect(resumed.programs.map((p) => p.runId)).toEqual(["cell-A", "cell-B"])

  // Start cell B before cell A and finish out of order.
  const resBP = resumed.programs[1]!.program.run()
  gateB.resolve(5)
  expect(await resBP).toMatchObject({ ok: true, value: 15, logs: ["b1:kb", "b2:kb"] })

  const resAP = resumed.programs[0]!.program.run()
  gateA.resolve(32)
  expect(await resAP).toMatchObject({ ok: true, value: 42, logs: ["a1:ka", "a2:ka"] })

  expect(await evalOk(resumed.session, "[base, a, b, typeof inputs]")).toEqual([10, 42, 15, "undefined"])
})

test("psychoscript/effect isolates per-fiber services across concurrent cells and multi-cell resume", async () => {
  const { Context } = await import("effect")
  class Caller extends Context.Service<Caller, string>()("Caller") {}
  const startedA = Promise.withResolvers<void>()
  const startedB = Promise.withResolvers<void>()
  const gateA = Promise.withResolvers<void>()
  const gateB = Promise.withResolvers<void>()
  let phase = 1

  const makeRt = () =>
    EffectRuntime.make({
      globals: () => ({
        whoami: EffectHost.fn(
          ([which]) =>
            Effect.gen(function* () {
              const name = yield* Caller
              yield* Effect.promise(async () => {
                if (phase === 1) {
                  if (which === "A") startedA.resolve()
                  else startedB.resolve()
                  await new Promise(() => {})
                }
                if (which === "A") await gateA.promise
                else await gateB.promise
              })
              return name
            }),
          { type: "async", idempotent: true },
        ),
      }),
    })

  const s1 = makeRt().experimental.session()
  const pA = s1.program('const a = await whoami("A"); return a', { runId: "eff-A" })
  const pB = s1.program('const b = await whoami("B"); return b', { runId: "eff-B" })
  const rA = Effect.runPromise(Effect.provideService(pA.run(), Caller, "fiber-A"))
  const rB = Effect.runPromise(Effect.provideService(pB.run(), Caller, "fiber-B"))
  await Promise.all([startedA.promise, startedB.promise])

  const susp = await Effect.runPromise(s1.suspend())
  expect(susp.ok).toBe("suspended")
  expect(await rA).toEqual(susp)
  expect(await rB).toEqual(susp)

  phase = 2
  const resumed = await Effect.runPromise(makeRt().experimental.resume(toBytes(susp.state)))
  expect(resumed.programs.map((p) => p.runId)).toEqual(["eff-A", "eff-B"])
  const outA = Effect.runPromise(Effect.provideService(resumed.programs[0]!.program.run(), Caller, "resumed-A"))
  const outB = Effect.runPromise(Effect.provideService(resumed.programs[1]!.program.run(), Caller, "resumed-B"))
  gateB.resolve()
  gateA.resolve()
  expect(await outA).toMatchObject({ ok: true, value: "resumed-A" })
  expect(await outB).toMatchObject({ ok: true, value: "resumed-B" })
  expect(await Effect.runPromise(Effect.provideService(resumed.session.eval("[a, b]"), Caller, "check"))).toMatchObject({
    ok: true,
    value: ["resumed-A", "resumed-B"],
  })
})

const gatedRuntime = () => {
  const gates = new Map<string, PromiseWithResolvers<string | void>>()
  const started = new Map<string, PromiseWithResolvers<void>>()
  const get = <T,>(map: Map<string, PromiseWithResolvers<T>>, k: string) => {
    let p = map.get(k)
    if (p === undefined) map.set(k, (p = Promise.withResolvers<T>()))
    return p
  }
  const rt = Runtime.make({
    globals: () => ({
      wait: Host.fn(
        async ([k]: readonly string[]) => {
          get(started, k!).resolve()
          return await get(gates, k!).promise
        },
        { type: "async", idempotent: true },
      ),
    }),
  })
  return { rt, wait: (k: string) => get(gates, k), entered: (k: string) => get(started, k).promise }
}

test("concurrent redeclarations allocate fresh cells across await while bare let mutates in place", async () => {
  const { rt, wait, entered } = gatedRuntime()
  const s = rt.experimental.session()
  await evalOk(s, "let shared = 1")

  const c1 = s.eval(`
    const box = "worker-5"; let n = 1; class K { id() { return "k1" } }
    const fromCb = async () => { await wait("c1"); return [box, n, new K().id(), shared] }
    return await fromCb()
  `)
  await entered("c1")
  const c2 = await evalOk(
    s,
    `const box = "worker-12"; let n = 2; class K { id() { return "k2" } }; shared = 9; [box, n, new K().id(), shared]`,
  )
  // Cross-kind const -> var / function also allocates a fresh cell without mutating c1's const box.
  expect(await evalOk(s, `var box = "worker-99"; box`)).toBe("worker-99")
  wait("c1").resolve()

  expect(c2).toEqual(["worker-12", 2, "k2", 9])
  expect(await c1).toMatchObject({ ok: true, value: ["worker-5", 1, "k1", 9] })
  expect(await evalOk(s, `[box, n, new K().id(), shared]`)).toEqual(["worker-99", 2, "k2", 9])
})

test("failed concurrent redeclarations roll back cleanly (orphan, double-reject, and rekind races)", async () => {
  const { rt, wait, entered } = gatedRuntime()
  const s = rt.experimental.session()

  // Orphan race: c1 rejects before init while concurrent c2 succeeds with a fresh cell.
  const c1 = s.eval(`const x = await wait("o1"); return x`)
  await entered("o1")
  const c2 = s.eval(`const x = await wait("o2"); return x`)
  await entered("o2")
  wait("o1").reject(new Error("boom1"))
  expect(await c1).toMatchObject({ ok: false })
  wait("o2").resolve("ok")
  expect(await c2).toMatchObject({ ok: true, value: "ok" })
  expect(await evalOk(s, "x")).toBe("ok")

  // Double-reject chain splicing + in-flight rekind: old const x ("ok") is restored and never mutated.
  const d1 = s.eval(`let x = await wait("d1"); return x`)
  await entered("d1")
  const d2 = s.eval(`let x = await wait("d2"); return x`)
  await entered("d2")
  expect(await s.eval("x = 'bad'")).toMatchObject({ ok: false })
  wait("d1").reject(new Error("fail1"))
  expect(await d1).toMatchObject({ ok: false })
  wait("d2").reject(new Error("fail2"))
  expect(await d2).toMatchObject({ ok: false })
  expect(await evalOk(s, "x")).toBe("ok")
  expect(await s.eval("x = 'nope'")).toMatchObject({
    ok: false,
    error: { message: expect.stringContaining("Cannot assign to constant 'x'") },
  })
})

test("save/restore and concurrent suspend/resume keep distinct redeclared const cells", async () => {
  const { rt, entered } = gatedRuntime()
  const s = rt.experimental.session()
  await evalOk(s, `const box = "a"; const readOld = () => box`)
  await evalOk(s, `const box = "b"`)
  const restored = await rt.experimental.restore(toBytes(await s.save()))
  expect(await evalOk(restored, "[readOld(), box]")).toEqual(["a", "b"])

  const p1 = restored.program(`const box = "w5"; await wait("s1"); return box`, { runId: "r1" }).run()
  await entered("s1")
  const p2 = restored.program(`const box = "w12"; await wait("s2"); return box`, { runId: "r2" }).run()
  await entered("s2")
  const susp = await restored.suspend()
  expect(await p1).toEqual(susp)
  expect(await p2).toEqual(susp)

  const g2 = gatedRuntime()
  const resumed = await g2.rt.experimental.resume(toBytes(susp.state))
  const r1 = resumed.programs[0]!.program.run()
  const r2 = resumed.programs[1]!.program.run()
  g2.wait("s1").resolve()
  g2.wait("s2").resolve()
  expect(await r1).toMatchObject({ ok: true, value: "w5" })
  expect(await r2).toMatchObject({ ok: true, value: "w12" })
  expect(await evalOk(resumed.session, "box")).toBe("w12")
})

test("redeclaring an unloaded const faults it in safely for live closures and save/restore", async () => {
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  let gate: PromiseWithResolvers<void> | undefined
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `b${++seq}`
      blobs.set(k, bytes)
      return k
    },
    get: async (key) => {
      if (gate !== undefined) await gate.promise
      return blobs.get(key)!
    },
  }
  const rt = Runtime.make()
  const s = rt.experimental.session({ store })
  await evalOk(s, `const x = { v: 1 }; const getX = () => x.v`)
  await s.unload(["x"])

  // Abort during async pre-fault leaves the existing binding intact.
  gate = Promise.withResolvers<void>()
  const ac = new AbortController()
  const aborted = s.program(`const x = { v: 2 }`).run({ signal: ac.signal }).catch((e) => e)
  ac.abort()
  expect(await aborted).toMatchObject({ name: "AbortError" })
  gate.resolve()
  gate = undefined

  await evalOk(s, `const x = { v: 2 }`)
  expect(await evalOk(s, "[getX(), x.v]")).toEqual([1, 2])
  const restored = await rt.experimental.restore(toBytes(await s.save()), { store })
  expect(await evalOk(restored, "[getX(), x.v]")).toEqual([1, 2])
})

const withTimeout = async <T>(promise: Promise<T>, label: string, ms = 2000): Promise<T> => {
  let timer: ReturnType<typeof setTimeout> | undefined
  try {
    return await Promise.race([
      promise,
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(new Error(`Timed out after ${ms}ms: ${label}`)), ms)
      }),
    ])
  } finally {
    if (timer !== undefined) clearTimeout(timer)
  }
}

test("same-tick, next-microtask, and post-abort evals after cell completion do not hang on a finished driver", async () => {
  const rt = Runtime.make()
  const s = rt.experimental.session()

  const a = s.eval("1 + 1")
  const b = s.eval("2 + 2")
  expect(await withTimeout(Promise.all([a, b]), "same-tick sync evals")).toMatchObject([
    { ok: true, value: 2 },
    { ok: true, value: 4 },
  ])

  const c = s.eval("10 + 1")
  await Promise.resolve()
  const d = s.eval("20 + 2")
  expect(await withTimeout(Promise.all([c, d]), "next-microtask sync evals")).toMatchObject([
    { ok: true, value: 11 },
    { ok: true, value: 22 },
  ])
  await expect(s.save()).resolves.toBeDefined()

  const gated = gatedRuntime()
  const gs = gated.rt.experimental.session()
  const ac = new AbortController()
  const aborted = gs.eval(`await wait("hang")`, { signal: ac.signal }).catch((e) => e)
  await gated.entered("hang")
  ac.abort()
  const afterAbort = gs.eval("3 + 4")
  const [abortErr, afterRes] = await withTimeout(Promise.all([aborted, afterAbort]), "same-tick eval after abort")
  expect(abortErr).toMatchObject({ name: "AbortError" })
  expect(afterRes).toMatchObject({ ok: true, value: 7 })
  await expect(gs.save()).resolves.toBeDefined()

  const es = EffectRuntime.make().experimental.session()
  const effectResults = await withTimeout(
    Effect.runPromise(Effect.all([es.eval("1 + 1"), es.eval("2 + 2")], { concurrency: "unbounded" })),
    "Effect.all concurrent sync evals",
  )
  expect(effectResults).toMatchObject([
    { ok: true, value: 2 },
    { ok: true, value: 4 },
  ])
})

test("cancelling a cell with an unawaited host call neither leaks nor misattributes the rejection", async () => {
  // Active tag is undefined while sibling waits at await: cancellation rejection must not stay in scheduler.unhandled.
  const g1 = gatedRuntime()
  const s1 = g1.rt.experimental.session()
  const b1 = s1.program(`await wait("b1"); return "b1-ok"`).run()
  await g1.entered("b1")
  const ac1 = new AbortController()
  const a1 = s1.eval(`wait("a1-bg"); await wait("a1-wait")`, { signal: ac1.signal }).catch((e) => e)
  await g1.entered("a1-wait")
  ac1.abort()
  expect(await a1).toMatchObject({ name: "AbortError" })
  const susp1 = await s1.suspend()
  expect(new TextDecoder().decode(toBytes(susp1.state))).not.toContain(
    "Host call was cancelled when the previous cell ended.",
  )
  expect(await b1).toEqual(susp1)

  // Active tag belongs to sibling B (paused on an unloaded-binding fault) or to A itself (fault rejection with
  // clearFrameNow): A's cancelled host call must not leak into unhandled or show up in B's warnings.
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  let getGate: PromiseWithResolvers<void> | undefined
  let getEntered: PromiseWithResolvers<void> | undefined
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `b${++seq}`
      blobs.set(k, bytes)
      return k
    },
    get: async (key) => {
      getEntered?.resolve()
      if (getGate !== undefined) await getGate.promise
      return blobs.get(key)!
    },
  }
  const g2 = gatedRuntime()
  const s2 = g2.rt.experimental.session({ store })
  await evalOk(s2, "const cold = 42")
  await s2.unload(["cold"])

  const ac2 = new AbortController()
  const a2 = s2.eval(`wait("a2-bg"); await wait("a2-wait")`, { signal: ac2.signal }).catch((e) => e)
  await g2.entered("a2-wait")
  getGate = Promise.withResolvers<void>()
  getEntered = Promise.withResolvers<void>()
  const b2 = s2.eval("return cold + 1")
  await getEntered.promise
  ac2.abort()
  expect(await a2).toMatchObject({ name: "AbortError" })
  getGate.resolve()
  getGate = undefined
  getEntered = undefined
  const b2Res = await b2
  expect(b2Res).toMatchObject({ ok: true, value: 43 })
  expect(b2Res.ok && b2Res.warnings).toBeUndefined()

  // Active tag is A itself when cancelCell clears A's faulting frame while sibling B stays alive.
  await s2.unload(["cold"])
  const b3 = s2.program(`await wait("b3"); return "b3-ok"`).run()
  await g2.entered("b3")
  getGate = Promise.withResolvers<void>()
  getEntered = Promise.withResolvers<void>()
  const a3 = s2.eval(`wait("a3-bg"); return cold`).catch((e) => e)
  await getEntered.promise
  getGate.reject(new SnapshotError("store failed"))
  getGate = undefined
  getEntered = undefined
  expect(await a3).toBeInstanceOf(SnapshotError)
  const susp2 = await s2.suspend()
  expect(new TextDecoder().decode(toBytes(susp2.state))).not.toContain(
    "Host call was cancelled when the previous cell ended.",
  )
  expect(await b3).toEqual(susp2)
})

test("session snapshots prune source.outer to referenced bindings and scale linearly across closures", async () => {
  const rt = Runtime.make()
  const measure = async (count: number) => {
    const s = rt.experimental.session()
    for (let i = 0; i < count; i++) {
      const prev = i > 0 ? `v${i - 1}` : "0"
      await evalOk(s, `const v${i} = ${i}; const f${i} = () => v${i} + ${prev}`)
    }
    const snap = await s.save()
    return { snap, bytes: toBytes(snap) }
  }
  const small = await measure(100)
  const large = await measure(220)
  for (const source of large.snap.header.sources) {
    expect(source.outer!.length).toBeLessThanOrEqual(1)
  }
  expect(large.bytes.byteLength / small.bytes.byteLength).toBeLessThan(2.5)

  const restored = await rt.experimental.restore(large.bytes)
  const checks = await evalOk(
    restored,
    `[${Array.from({ length: 220 }, (_, i) => `f${i}() === ${i + (i > 0 ? i - 1 : 0)}`).join(",")}]`,
  )
  expect((checks as Array<boolean>).every(Boolean)).toBe(true)
})

test("pruned source.outer preserves typeof, const errors, shadowing, destructuring, for..of, and classes", async () => {
  const rt = Runtime.make()
  const s = rt.experimental.session()
  await evalOk(s, "const locked = 10; let counter = 1; var shared = 2; const unusedA = 1; const unusedB = 2")
  await evalOk(s, "class Base { base() { return locked } }")
  await evalOk(s, "const keySym = 'computed_key_value'; const initVal = 7")
  await evalOk(
    s,
    `
    const unusedShadow = 99
    function readTypeof() { return [typeof locked, typeof missingGlobal] }
    function mutateConst() { try { locked = 20; return 'ok' } catch (e) { return e.name } }
    function updateAll(arr) {
      let unusedA = 500
      for (counter of arr) {}
      ;({ shared } = { shared: shared + 5 })
      return [unusedA, counter, shared]
    }
    const nested = () => () => locked + counter
    class Sub extends Base {
      field = initVal;
      [keySym]() { return this.base() + this.field }
    }
    const inst = new Sub()
  `,
  )
  const snap = await s.save()
  const last = snap.header.sources[snap.header.sources.length - 1]!
  const names = new Set(last.outer!.map(([name]) => name))
  expect(names.has("unusedA")).toBe(false)
  expect(names.has("unusedB")).toBe(false)
  expect(names.has("locked")).toBe(true)
  expect(names.has("counter")).toBe(true)
  expect(names.has("shared")).toBe(true)
  expect(names.has("Base")).toBe(true)
  expect(names.has("keySym")).toBe(true)
  expect(names.has("initVal")).toBe(true)

  const restored = await rt.experimental.restore(toBytes(snap))
  expect(await evalOk(restored, "readTypeof()")).toEqual(["number", "undefined"])
  expect(await evalOk(restored, "mutateConst()")).toBe("TypeError")
  expect(await evalOk(restored, "updateAll([3, 4])")).toEqual([500, 4, 7])
  expect(await evalOk(restored, "nested()()")).toBe(14)
  expect(await evalOk(restored, "inst[keySym]()")).toBe(17)
})

test("unloaded islands intern repeated strings and prune outer bindings across fault-in", async () => {
  const blobs = new Map<string, Uint8Array>()
  let seq = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      const k = `b${++seq}`
      blobs.set(k, bytes)
      return k
    },
    get: (key) => blobs.get(key)!,
  }
  const rt = Runtime.make()
  const s = rt.experimental.session({ store })
  await evalOk(s, "const unrelated1 = 1; const unrelated2 = 2; const factor = 3")
  await evalOk(
    s,
    `
    const longVal = "repeated_island_payload_segment_0123456789"
    const payload = {
      items: Array.from({ length: 20 }, (_, i) => ({ status_label: longVal, row_index: i })),
      fn: (x) => x * factor,
    }
  `,
  )
  const { keys } = await s.unload(["payload"])
  const blob = JSON.parse(new TextDecoder().decode(blobs.get(keys[0]!)!)) as {
    strings?: Array<string>
    sources: Array<{ outer: Array<[string, string]> }>
  }
  expect(blob.strings).toContain("status_label")
  expect(blob.strings).toContain("repeated_island_payload_segment_0123456789")
  expect(blob.sources.flatMap((src) => src.outer.map(([n]) => n))).not.toContain("unrelated1")

  const restored = await rt.experimental.restore(toBytes(await s.save()), { store })
  expect(await evalOk(restored, "[payload.items[0].status_label, payload.items[19].row_index, payload.fn(5)]")).toEqual([
    "repeated_island_payload_segment_0123456789",
    19,
    15,
  ])
})

const makeCasStore = (delayMs = 0) => {
  const blobs = new Map<string, Uint8Array>()
  const puts: Array<string> = []
  const gets: Array<string> = []
  const wait = <T>(value: T): T | Promise<T> =>
    delayMs === 0 ? value : new Promise((resolve) => setTimeout(() => resolve(value), delayMs))
  const store: Runtime.SessionStore = {
    put(bytes) {
      const key = new Bun.CryptoHasher("sha256").update(bytes).digest("hex")
      puts.push(key)
      const copy = new Uint8Array(bytes)
      if (delayMs === 0) {
        blobs.set(key, copy)
        return key
      }
      return new Promise((resolve) =>
        setTimeout(() => {
          blobs.set(key, copy)
          resolve(key)
        }, delayMs),
      )
    },
    get(key) {
      gets.push(key)
      const data = blobs.get(key)
      if (data === undefined) throw new Error(`missing blob ${key}`)
      return wait(data)
    },
  }
  return { store, blobs, puts, gets }
}

test("save/restore externalizes large nested strings via CAS store (sync and async)", async () => {
  for (const delayMs of [0, 10]) {
    const { store, blobs, puts, gets } = makeCasStore(delayMs)
    const rt = Runtime.make()
    const session = rt.experimental.session({ store })

    await evalOk(session, "const small = { a: 'x'.repeat(1000) }")
    const smallSnap = await session.save()
    expect(smallSnap.header.session?.blobs).toBeUndefined()
    expect(puts).toHaveLength(0)

    await evalOk(
      session,
      "const bigA = 'A'.repeat(140_000); const files = { a: bigA, dup: bigA, b: 'B'.repeat(140_000) }",
    )
    const snap1 = await session.save({ maxBytes: 16_000 })
    const raw1 = toBytes(snap1)
    expect(raw1.byteLength).toBeLessThan(16_000)
    expect(snap1.header.session?.blobs).toHaveLength(2)
    // Duplicate string `bigA` within the same snapshot calls store.put once.
    expect(puts).toHaveLength(2)

    // Mutating a tiny sibling key keeps root snapshot tiny and reuses the same CAS keys.
    await evalOk(session, "files.c = 'tiny'")
    const snap2 = await session.save({ maxBytes: 16_000 })
    expect(snap2.header.session?.blobs).toEqual(snap1.header.session?.blobs)
    expect(blobs.size).toBe(2)

    await expect(rt.experimental.restore(toBytes(snap2))).rejects.toThrow(SnapshotError)
    const restored = await rt.experimental.restore(toBytes(snap2), { store })
    expect(gets).toHaveLength(2)
    expect(await evalOk(restored, "[files.a.length, files.a === files.dup, files.b[0], files.c]")).toEqual([
      140_000,
      true,
      "B",
      "tiny",
    ])
  }
})

test("ArrayBuffer leaf blobs preserve shared views, isolate equal buffers, and share CAS keys with strings", async () => {
  const { store, blobs } = makeCasStore(0)
  const rt = Runtime.make()
  const session = rt.experimental.session({ store })
  await evalOk(
    session,
    `
    const ab1 = new ArrayBuffer(140_000)
    const u1 = new Uint8Array(ab1)
    u1.fill(0x41)
    const u1Slice = new Uint8Array(ab1, 10, 4)
    const dv1 = new DataView(ab1, 10, 4)
    const ab2 = new ArrayBuffer(140_000)
    const u2 = new Uint8Array(ab2)
    u2.fill(0x41)
    const sameText = "A".repeat(140_000)
    `,
  )
  const snap = await session.save({ maxBytes: 16_000 })
  // All three leaves have identical bytes -> one deduplicated CAS key in header.session.blobs.
  expect(snap.header.session?.blobs).toHaveLength(1)
  expect(blobs.size).toBe(1)

  const restored = await rt.experimental.restore(toBytes(snap), { store })
  // Mutating u1 changes shared views u1Slice/dv1, but not distinct equal-content buffer u2 or sameText.
  expect(
    await evalOk(
      restored,
      `
      u1[10] = 0x5a
      ;[u1Slice[0], dv1.getUint8(0), u2[10], sameText.charCodeAt(10), u1.buffer === u1Slice.buffer, u1.buffer === u2.buffer]
      `,
    ),
  ).toEqual([0x5a, 0x5a, 0x41, 0x41, true, false])
})

test("lone-surrogate large strings stay inline without UTF-8 corruption", async () => {
  const { store, puts } = makeCasStore(0)
  const rt = Runtime.make()
  const session = rt.experimental.session({ store })
  await evalOk(session, "const raw = '\\uD800'.repeat(140_000)")
  const snap = await session.save()
  expect(snap.header.session?.blobs).toBeUndefined()
  expect(puts).toHaveLength(0)
  const restored = await rt.experimental.restore(toBytes(snap), { store })
  expect(await evalOk(restored, "[raw.length, raw.charCodeAt(0), raw.charCodeAt(139_999)]")).toEqual([
    140_000,
    0xd800,
    0xd800,
  ])
})

test("suspend/resume spills leaf blobs with async store and rolls back cleanly on store.put failure", async () => {
  const { store } = makeCasStore(10)
  let failPut = true
  const flakyStore: Runtime.SessionStore = {
    put: (bytes) =>
      failPut ? new Promise((_, reject) => setTimeout(() => reject(new Error("disk full")), 5)) : store.put(bytes),
    get: (key) => store.get(key),
  }
  const started = Promise.withResolvers<void>()
  const wait = Promise.withResolvers<number>()
  const makeRt = () =>
    Runtime.make({
      globals: () => ({
        pause: Host.durableFn<{ ok: true }>({
          start: () => {
            started.resolve()
            return { ok: true }
          },
          wait: () => wait.promise,
          cancel: () => {},
        }),
      }),
    })
  const rt = makeRt()
  const session = rt.experimental.session({ store: flakyStore })
  const prog = session.program("const bag = { big: 'Z'.repeat(140_000) }; const n = await pause(); [bag.big.length, n]")
  const running = prog.run()
  await started.promise

  // Failed async store.put rejects suspend with SuspendError and leaves the cell alive.
  await expect(session.suspend({ maxBytes: 16_000 })).rejects.toThrow(Runtime.SuspendError)

  failPut = false
  const suspended = await session.suspend({ maxBytes: 16_000 })
  expect(suspended.ok).toBe("suspended")
  expect(suspended.state.header.session?.blobs).toHaveLength(1)
  expect(toBytes(suspended.state).byteLength).toBeLessThan(16_000)
  expect(await running).toMatchObject({ ok: "suspended" })

  await expect(makeRt().experimental.resume(toBytes(suspended.state))).rejects.toThrow(SnapshotError)
  const resumed = await makeRt().experimental.resume(toBytes(suspended.state), { store: flakyStore })
  wait.resolve(42)
  expect(await resumed.program.run()).toMatchObject({ ok: true, value: [140_000, 42] })
})

test("leaf blob validation rejects tampered headers/bytes and Effect API preserves Effect.runSync when sync", async () => {
  const { store, blobs } = makeCasStore(0)
  const rt = Runtime.make()
  const session = rt.experimental.session({ store })
  await evalOk(session, "const box = { s: 'Q'.repeat(140_000) }")
  const snap = await session.save()
  const key = snap.header.session!.blobs![0]!

  // Empty or duplicate header.session.blobs rejected.
  const emptyBlobs = { ...snap, header: { ...snap.header, session: { ...snap.header.session!, blobs: [] } } }
  await expect(rt.experimental.restore(emptyBlobs, { store })).rejects.toThrow(SnapshotError)
  const dupBlobs = { ...snap, header: { ...snap.header, session: { ...snap.header.session!, blobs: [key, key] } } }
  await expect(rt.experimental.restore(dupBlobs, { store })).rejects.toThrow(SnapshotError)

  // Unknown key in record rejected even when header has another valid key.
  blobs.set("other", new Uint8Array([0x41]))
  const wrongHeader = { ...snap, header: { ...snap.header, session: { ...snap.header.session!, blobs: ["other"] } } }
  await expect(rt.experimental.restore(wrongHeader, { store })).rejects.toThrow(SnapshotError)

  // Invalid UTF-8 bytes rejected.
  blobs.set(key, new Uint8Array([0xff, 0xfe]))
  await expect(rt.experimental.restore(snap, { store })).rejects.toThrow(SnapshotError)

  // Effect API stays synchronous for storeless sessions (Effect.runSync) and supports async stores.
  const ert = EffectRuntime.make()
  const es = ert.experimental.session()
  expect(Effect.runSync(es.save()).header.build).toBeTypeOf("string")
  const asyncCas = makeCasStore(5)
  const esAsync = ert.experimental.session({ store: asyncCas.store })
  await Effect.runPromise(esAsync.eval("const big = { text: 'E'.repeat(140_000) }"))
  const esSnap = await Effect.runPromise(esAsync.save())
  expect(esSnap.header.session?.blobs).toHaveLength(1)
  const esRestored = await Effect.runPromise(ert.experimental.restore(toBytes(esSnap), { store: asyncCas.store }))
  expect(await Effect.runPromise(esRestored.eval("big.text.length"))).toMatchObject({ ok: true, value: 140_000 })
})

test("Buffer-backed SessionStore results copy without aliasing or pooled slab shift", async () => {
  const { store: base, blobs } = makeCasStore(0)
  const rt = Runtime.make()
  const session = rt.experimental.session({ store: base })
  await evalOk(
    session,
    `
    const ab1 = new ArrayBuffer(140_000)
    const u1 = new Uint8Array(ab1)
    u1.fill(0x41)
    u1[0] = 0x11
    u1[139_999] = 0x22
    const ab2 = new ArrayBuffer(140_000)
    new Uint8Array(ab2).set(u1)
    `,
  )
  const snap = await session.save({ maxBytes: 16_000 })
  const raw = toBytes(snap)
  const key = snap.header.session!.blobs![0]!
  const source = blobs.get(key)!

  // 1. Direct Buffer.from(): two equal ArrayBuffers must not alias each other or the store's Buffer.
  const directBuf = Buffer.from(source)
  const restoredDirect = await rt.experimental.restore(raw, {
    store: { put: base.put, get: () => directBuf },
  })
  expect(
    await evalOk(
      restoredDirect,
      `
      const a = new Uint8Array(ab1), b = new Uint8Array(ab2)
      a[10] = 0x99
      ;[ab1.byteLength, ab2.byteLength, a[10], b[10], ab1 === ab2]
      `,
    ),
  ).toEqual([140_000, 140_000, 0x99, 0x41, false])
  expect(directBuf[10]).toBe(0x41)

  // 2. Pooled Buffer slice: restored ArrayBuffer must have exact slice length/bytes, not the 300 KB slab.
  const slab = Buffer.alloc(300_000, 0xee)
  Buffer.from(source).copy(slab, 50_000)
  const pooledSlice = slab.subarray(50_000, 50_000 + source.byteLength)
  const restoredPooled = await rt.experimental.restore(raw, {
    store: { put: base.put, get: () => pooledSlice },
  })
  expect(
    await evalOk(
      restoredPooled,
      `
      const a = new Uint8Array(ab1), b = new Uint8Array(ab2)
      a[0] = 0x77
      ;[ab1.byteLength, a[0], a[1], a[139_999], b[0], b[139_999]]
      `,
    ),
  ).toEqual([140_000, 0x77, 0x41, 0x22, 0x11, 0x22])
  expect(slab[50_000]).toBe(0x11)
})

test("externalized large strings preserve leading UTF-8 BOM", async () => {
  const { store } = makeCasStore(0)
  const rt = Runtime.make()
  const session = rt.experimental.session({ store })
  await evalOk(session, "const bom = '\\uFEFF' + 'A'.repeat(140_000)")
  const snap = await session.save({ maxBytes: 16_000 })
  expect(snap.header.session?.blobs).toHaveLength(1)
  const restored = await rt.experimental.restore(toBytes(snap), { store })
  expect(await evalOk(restored, "[bom.length, bom.codePointAt(0), bom.codePointAt(1)]")).toEqual([
    140_001,
    0xfeff,
    0x41,
  ])
})

test("suspend restores call status and activeTag before awaiting store.put and rolls back cleanly on failure", async () => {
  const started = Promise.withResolvers<void>()
  const callGate = Promise.withResolvers<string>()
  const putEntered = Promise.withResolvers<void>()
  const putGate = Promise.withResolvers<string>()
  let calls = 0
  const rt = Runtime.make({
    globals: () => ({
      fetchIdem: Host.fn(
        () => {
          calls++
          started.resolve()
          return callGate.promise
        },
        { type: "async", idempotent: true },
      ),
    }),
  })
  const store: Runtime.SessionStore = {
    put: () => {
      putEntered.resolve()
      return putGate.promise
    },
    get: () => {
      throw new Error("unused")
    },
  }
  const session = rt.experimental.session({ store })
  const run = session
    .program("const big = 'M'.repeat(140_000); const res = await fetchIdem(); [big.length, res]")
    .run()
  await started.promise

  const suspending = session.suspend()
  await putEntered.promise

  // Resolve the in-flight idempotent call while store.put() is still pending, then fail store.put().
  // Restoring call.status right after vm.capture() ensures rollback doesn't clobber "completed" back to "running".
  callGate.resolve("done")
  await Promise.resolve()
  putGate.reject(new Error("put failed"))

  await expect(suspending).rejects.toThrow(Runtime.SuspendError)
  expect(await run).toMatchObject({ ok: true, value: [140_000, "done"] })
  expect(calls).toBe(1)
  expect(await evalOk(session, "1 + 1")).toBe(2)
})

test("suspend preserves vm.activeTag across async store.put when an in-flight fault fails", async () => {
  const { store: base } = makeCasStore(0)
  const faultStarted = Promise.withResolvers<void>()
  const faultGate = Promise.withResolvers<void>()
  const putEntered = Promise.withResolvers<void>()
  const putGate = Promise.withResolvers<string>()
  let failPut = false
  let gateGet = false
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      if (!failPut) return base.put(bytes)
      putEntered.resolve()
      return putGate.promise
    },
    get: async (key) => {
      if (gateGet) {
        faultStarted.resolve()
        await faultGate.promise
      }
      return base.get(key)
    },
  }
  const { rt, wait, entered } = gatedRuntime()
  const session = rt.experimental.session({ store })
  await evalOk(session, "const cold = { n: 7 }; const big = 'F'.repeat(140_000)")
  await session.unload(["cold"])

  const sibling = session.program("await wait('sib'); return 'alive'").run()
  await entered("sib")

  gateGet = true
  failPut = true
  const runOutcome = session.program("cold.n + big.length").run().catch((e) => e)
  await faultStarted.promise

  // While parked on an unloaded binding fault, vm.activeTag must remain the faulting cell so the sibling survives.
  const suspending = session.suspend()
  await putEntered.promise
  faultGate.reject(new SnapshotError("corrupt island"))
  await new Promise((resolve) => setTimeout(resolve, 0))
  putGate.reject(new Error("store offline"))

  await expect(suspending).rejects.toThrow(Runtime.SuspendError)
  expect(await runOutcome).toBeInstanceOf(SnapshotError)
  wait("sib").resolve()
  expect(await sibling).toMatchObject({ ok: true, value: "alive" })
  expect(await evalOk(session, "big.length")).toBe(140_000)
})

test("resumed sibling program.run() throws while suspend() awaits store.put()", async () => {
  const { store: base } = makeCasStore(0)
  const g1 = gatedRuntime()
  const s1 = g1.rt.experimental.session({ store: base })
  // Use an ArrayBuffer so re-suspending after resume calls store.put() instead of hitting the string key cache.
  const p1 = s1.program("const buf = new Uint8Array(140_000); buf.fill(7); await wait('a'); return buf.byteLength", { runId: "c1" }).run()
  await g1.entered("a")
  const p2 = s1.program("await wait('b'); return 'b-done'", { runId: "c2" }).run()
  await g1.entered("b")
  const susp1 = await s1.suspend()
  expect(await p1).toEqual(susp1)
  expect(await p2).toEqual(susp1)

  const putEntered = Promise.withResolvers<void>()
  const putGate = Promise.withResolvers<string>()
  let bLaunched = 0
  const startedA = Promise.withResolvers<void>()
  const rt2 = Runtime.make({
    globals: () => ({
      wait: Host.fn(
        (args) => {
          if (args[0] === "a") startedA.resolve()
          if (args[0] === "b") bLaunched++
          return new Promise(() => {})
        },
        { type: "async", idempotent: true },
      ),
    }),
  })
  const gatedStore: Runtime.SessionStore = {
    put: async (bytes) => {
      putEntered.resolve()
      await putGate.promise
      return base.put(bytes)
    },
    get: (key) => base.get(key),
  }
  const resumed = await rt2.experimental.resume(toBytes(susp1.state), { store: gatedStore })
  const r1 = resumed.programs[0]!.program.run()
  await startedA.promise

  const susp2 = resumed.session.suspend()
  await putEntered.promise
  await expect(resumed.programs[1]!.program.run()).rejects.toThrow(Runtime.SuspendError)
  expect(bLaunched).toBe(0)

  putGate.resolve("go")
  const out = await susp2
  expect(out.ok).toBe("suspended")
  expect(await r1).toEqual(out)
  expect(bLaunched).toBe(0)
})

test("openSnapshot validates build and suspended state before loading blobs, and save blocks re-entrant sync put", async () => {
  const { store: base } = makeCasStore(0)
  const g = gatedRuntime()
  const s = g.rt.experimental.session({ store: base })
  const run = s.program("const big = 'X'.repeat(140_000); await wait('k'); return big.length").run()
  await g.entered("k")
  const susp = await s.suspend()
  expect(await run).toEqual(susp)

  let gets = 0
  const countingStore: Runtime.SessionStore = {
    put: base.put,
    get: (key) => {
      gets++
      return base.get(key)
    },
  }
  await expect(g.rt.experimental.restore(susp.state, { store: countingStore })).rejects.toThrow(/suspended cell/)
  expect(gets).toBe(0)

  const wrongBuild = { ...susp.state, header: { ...susp.state.header, build: "wrong-build" } }
  await expect(g.rt.experimental.resume(wrongBuild, { store: countingStore })).rejects.toThrow(/another psychoscript build/)
  expect(gets).toBe(0)

  // Re-entrant synchronous store.put() during save() cannot run eval/save/unload mid-save.
  const rt = Runtime.make()
  const errors: Array<unknown> = []
  let reenter = false
  let reentrantSession!: Runtime.Session
  const reentrantStore: Runtime.SessionStore = {
    put: (bytes) => {
      if (reenter) {
        reenter = false
        errors.push(
          reentrantSession.save().catch((e) => e),
          reentrantSession.eval("1").catch((e) => e),
          reentrantSession.unload().catch((e) => e),
        )
      }
      return base.put(bytes)
    },
    get: base.get,
  }
  reentrantSession = rt.experimental.session({ store: reentrantStore })
  await evalOk(reentrantSession, "const big = 'R'.repeat(140_000)")
  reenter = true
  const saved = await reentrantSession.save()
  expect(saved.header.session?.blobs).toHaveLength(1)
  const [saveErr, evalErr, unloadErr] = await Promise.all(errors)
  expect(saveErr).toBeInstanceOf(Runtime.SuspendError)
  expect(evalErr).toBeInstanceOf(Runtime.SuspendError)
  expect((evalErr as Error).message).toMatch(/while saving/)
  expect(unloadErr).toBeInstanceOf(Runtime.SuspendError)
  // Flag resets cleanly after sync save finishes.
  expect(await evalOk(reentrantSession, "2 + 2")).toBe(4)
})

test("cold process can restore() and resume() before any VM instantiation", async () => {
  const { store, blobs } = makeCasStore(0)
  const rt = Runtime.make()
  const idleSession = rt.experimental.session({ store })
  await evalOk(idleSession, "const big = 'C'.repeat(140_000); const n = 41")
  const idleBytes = Buffer.from(toBytes(await idleSession.save())).toString("base64")

  const g = gatedRuntime()
  const liveSession = g.rt.experimental.session({ store })
  const running = liveSession.program("const big = 'R'.repeat(140_000); await wait('k'); return big.length + 1").run()
  await g.entered("k")
  const susp = await liveSession.suspend()
  expect(await running).toEqual(susp)
  const suspBytes = Buffer.from(toBytes(susp.state)).toString("base64")

  const payload = new TextEncoder().encode(
    JSON.stringify({
      idleBytes,
      suspBytes,
      blobs: [...blobs.entries()].map(([k, v]) => [k, Buffer.from(v).toString("base64")]),
    }),
  )
  const indexUrl = JSON.stringify(pathToFileURL(path.resolve(import.meta.dir, "../src/index.ts")).href)
  const storePrelude = `
    const input = await Bun.stdin.json();
    const map = new Map(input.blobs.map(([k, v]) => [k, new Uint8Array(Buffer.from(v, "base64"))]));
    const store = { put: () => { throw new Error("unexpected put") }, get: (k) => map.get(k) };
  `

  const restoreChild = Bun.spawnSync(
    [
      process.execPath,
      "-e",
      `import { Runtime } from ${indexUrl};
       ${storePrelude}
       const rt = Runtime.make();
       const s = await rt.experimental.restore(new Uint8Array(Buffer.from(input.idleBytes, "base64")), { store });
       const out = await s.eval("return [big.length, n + 1]");
       console.log(JSON.stringify(out));`,
    ],
    { stdin: payload, stdout: "pipe", stderr: "pipe" },
  )
  expect({ code: restoreChild.exitCode, stderr: restoreChild.stderr.toString() }).toEqual({ code: 0, stderr: "" })
  expect(JSON.parse(restoreChild.stdout.toString())).toMatchObject({ ok: true, value: [140_000, 42] })

  const resumeChild = Bun.spawnSync(
    [
      process.execPath,
      "-e",
      `import { Host, Runtime } from ${indexUrl};
       ${storePrelude}
       const rt = Runtime.make({ globals: () => ({ wait: Host.fn(() => "ok", { type: "async", idempotent: true }) }) });
       const r = await rt.experimental.resume(new Uint8Array(Buffer.from(input.suspBytes, "base64")), { store });
       const out = await r.program.run();
       console.log(JSON.stringify(out));`,
    ],
    { stdin: payload, stdout: "pipe", stderr: "pipe" },
  )
  expect({ code: resumeChild.exitCode, stderr: resumeChild.stderr.toString() }).toEqual({ code: 0, stderr: "" })
  expect(JSON.parse(resumeChild.stdout.toString())).toMatchObject({ ok: true, value: 140_001 })
})

test("host call settling during async store.put() on suspend(): commit suppresses after, rollback flushes cleanly", async () => {
  for (const outcome of ["commit", "rollback"] as const) {
    const { store: base } = makeCasStore(0)
    const afterCalls: Array<{ readonly path: ReadonlyArray<string>; readonly suspending: boolean; readonly status: string }> = []
    const durableWaitEntered = Promise.withResolvers<void>()
    const durableWaitGate = Promise.withResolvers<string>()
    const idempEntered = Promise.withResolvers<void>()
    const idempGate = Promise.withResolvers<string>()
    const rawEntered = Promise.withResolvers<void>()
    const rawGate = Promise.withResolvers<string>()

    const makeRt = (mode: "gated" | "immediate") =>
      Runtime.make({
        globals: () => ({
          job: Host.observe(
            Host.durableFn({
              start: () => ({ id: "j1" }),
              wait: () => {
                if (mode === "immediate") return Promise.resolve("durable-resumed")
                durableWaitEntered.resolve()
                return durableWaitGate.promise
              },
              cancel: () => {},
            }),
            {
              after: (call, result) => {
                afterCalls.push({ path: ["job"], suspending: call.suspending(), status: result.status })
              },
            },
          ),
          ping: Host.observe(
            Host.fn(
              () => {
                if (mode === "immediate") return Promise.resolve("idemp-resumed")
                idempEntered.resolve()
                return idempGate.promise
              },
              { type: "async", idempotent: true },
            ),
            {
              after: (call, result) => {
                afterCalls.push({ path: ["ping"], suspending: call.suspending(), status: result.status })
              },
            },
          ),
          raw: Host.fn(
            () => {
              if (mode === "immediate") return Promise.resolve("raw-resumed")
              rawEntered.resolve()
              return rawGate.promise
            },
            { type: "async", idempotent: true },
          ),
        }),
      })

    const putEntered = Promise.withResolvers<void>()
    const putGate = Promise.withResolvers<void>()
    const gatedStore: Runtime.SessionStore = {
      put: async (bytes) => {
        putEntered.resolve()
        await putGate.promise
        return base.put(bytes)
      },
      get: (key) => base.get(key),
    }

    const session = makeRt("gated").experimental.session({ store: gatedStore })
    const running = session
      .program("const buf = new Uint8Array(140_000); return await Promise.all([job(), ping(), raw()])")
      .run()
    await Promise.all([durableWaitEntered.promise, idempEntered.promise, rawEntered.promise])

    const suspending = session.suspend()
    await putEntered.promise

    // Settle all three calls while store.put() is still pending.
    durableWaitGate.resolve("durable-live")
    idempGate.resolve("idemp-live")
    rawGate.resolve("raw-live")
    await new Promise((resolve) => setTimeout(resolve, 10))
    expect(afterCalls).toEqual([])

    if (outcome === "commit") {
      putGate.resolve()
      const suspended = await suspending
      expect(suspended.ok).toBe("suspended")
      expect(await running).toEqual(suspended)
      await new Promise((resolve) => setTimeout(resolve, 10))
      expect(afterCalls).toEqual([])

      // Resuming still re-runs/re-waits every call and fires `after` once each.
      const resumed = await makeRt("immediate").experimental.resume(toBytes(suspended.state), { store: base })
      expect(await resumed.program.run()).toMatchObject({
        ok: true,
        value: ["durable-resumed", "idemp-resumed", "raw-resumed"],
      })
      expect(afterCalls).toEqual([
        { path: ["job"], suspending: false, status: "success" },
        { path: ["ping"], suspending: false, status: "success" },
      ])
    } else {
      putGate.reject(new Error("store offline"))
      await expect(suspending).rejects.toThrow(Runtime.SuspendError)
      expect(await running).toMatchObject({
        ok: true,
        value: ["durable-live", "idemp-live", "raw-live"],
      })
      expect(afterCalls).toHaveLength(2)
      expect(afterCalls.every((entry) => entry.suspending === false && entry.status === "success")).toBe(true)
    }
  }
})

test("Effect Host.observe after hook is deferred during async store.put() on suspend()", async () => {
  for (const outcome of ["commit", "rollback"] as const) {
    const { store: base } = makeCasStore(0)
    const afterCalls: Array<{ readonly suspending: boolean; readonly status: string }> = []
    const waitEntered = Promise.withResolvers<void>()
    const waitGate = Promise.withResolvers<string>()
    const putEntered = Promise.withResolvers<void>()
    const putGate = Promise.withResolvers<void>()

    const rt = EffectRuntime.make({
      globals: () => ({
        job: EffectHost.observe(
          EffectHost.durableFn({
            start: () => Effect.succeed({ id: "ej1" }),
            wait: () =>
              Effect.promise(() => {
                waitEntered.resolve()
                return waitGate.promise
              }),
            cancel: () => Effect.void,
          }),
          {
            after: (call, result) =>
              Effect.sync(() => {
                afterCalls.push({ suspending: call.suspending(), status: result.status })
              }),
          },
        ),
      }),
    })
    const gatedStore: Runtime.SessionStore = {
      put: async (bytes) => {
        putEntered.resolve()
        await putGate.promise
        return base.put(bytes)
      },
      get: (key) => base.get(key),
    }

    const session = rt.experimental.session({ store: gatedStore })
    const runPromise = Effect.runPromise(
      session.program("const buf = new Uint8Array(140_000); return await job()").run(),
    )
    await waitEntered.promise

    const suspendPromise = Effect.runPromise(session.suspend())
    await putEntered.promise
    waitGate.resolve("effect-live")
    await new Promise((resolve) => setTimeout(resolve, 10))
    expect(afterCalls).toEqual([])

    if (outcome === "commit") {
      putGate.resolve()
      const suspended = await suspendPromise
      expect(suspended.ok).toBe("suspended")
      expect(await runPromise).toEqual(suspended)
      await new Promise((resolve) => setTimeout(resolve, 10))
      expect(afterCalls).toEqual([])
    } else {
      putGate.reject(new Error("store offline"))
      await expect(suspendPromise).rejects.toThrow(Runtime.SuspendError)
      expect(await runPromise).toMatchObject({ ok: true, value: "effect-live" })
      expect(afterCalls).toEqual([{ suspending: false, status: "success" }])
    }
  }
})

test("resumed sibling program.run() stays runnable after rejected suspend() rollback", async () => {
  const { store: base } = makeCasStore(0)
  const g1 = gatedRuntime()
  const s1 = g1.rt.experimental.session({ store: base })
  const p1 = s1
    .program("const buf = new Uint8Array(140_000); buf.fill(3); await wait('a'); return buf.byteLength", { runId: "c1" })
    .run()
  await g1.entered("a")
  const p2 = s1.program("await wait('b'); return 'b-done'", { runId: "c2" }).run()
  await g1.entered("b")
  const susp1 = await s1.suspend()
  expect(await p1).toEqual(susp1)
  expect(await p2).toEqual(susp1)

  const g2 = gatedRuntime()
  const putEntered = Promise.withResolvers<void>()
  const putGate = Promise.withResolvers<void>()
  let gatePut = true
  const gatedStore: Runtime.SessionStore = {
    put: async (bytes) => {
      if (gatePut) {
        gatePut = false
        putEntered.resolve()
        await putGate.promise
      }
      return base.put(bytes)
    },
    get: (key) => base.get(key),
  }

  const resumed = await g2.rt.experimental.resume(toBytes(susp1.state), { store: gatedStore })
  const r1 = resumed.programs[0]!.program.run()
  await g2.entered("a")

  const susp2 = resumed.session.suspend()
  await putEntered.promise
  await expect(resumed.programs[1]!.program.run()).rejects.toThrow(Runtime.SuspendError)

  putGate.reject(new Error("put failed"))
  await expect(susp2).rejects.toThrow(Runtime.SuspendError)

  // Sibling handle was NOT consumed by the rejected run attempt and can now run to completion.
  const r2 = resumed.programs[1]!.program.run()
  await g2.entered("b")
  g2.wait("a").resolve()
  g2.wait("b").resolve()
  expect(await r1).toMatchObject({ ok: true, value: 140_000 })
  expect(await r2).toMatchObject({ ok: true, value: "b-done" })
  // Session is idle and not wedged.
  const saved = await resumed.session.save()
  expect(saved.header.session?.suspended).toBeUndefined()
})

test("psychoscript/effect maps suspended and busy session eval failures to typed errors, not defects", async () => {
  const { store: base } = makeCasStore(0)
  const putEntered = Promise.withResolvers<void>()
  const putGate = Promise.withResolvers<void>()
  let gatePuts = false
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      if (!gatePuts) return base.put(bytes)
      putEntered.resolve()
      return putGate.promise.then(() => base.put(bytes))
    },
    get: (key) => base.get(key),
  }

  const rt = EffectRuntime.make({
    globals: () => ({
      park: EffectHost.fn(() => Effect.never, { type: "async", idempotent: true }),
    }),
  })
  const session = rt.experimental.session({ store })
  await Effect.runPromise(session.eval("const big = 'E'.repeat(140_000)"))

  // While saving: typed SuspendError (not Effect.die).
  gatePuts = true
  const saving = Effect.runPromise(session.save())
  await putEntered.promise
  const busyExit = await Effect.runPromise(Effect.exit(session.eval("1 + 1")))
  expect(Exit.isFailure(busyExit)).toBe(true)
  if (Exit.isFailure(busyExit)) {
    const fail = Cause.findErrorOption(busyExit.cause)
    expect(fail._tag).toBe("Some")
    if (fail._tag === "Some") expect(fail.value).toBeInstanceOf(Runtime.SuspendError)
  }
  putGate.resolve()
  await saving
  gatePuts = false

  // After suspend: typed SnapshotError (not Effect.die).
  const parked = Effect.runPromise(session.program("await park()").run())
  await new Promise((resolve) => setTimeout(resolve, 5))
  await Effect.runPromise(session.suspend())
  await parked
  const suspendedExit = await Effect.runPromise(Effect.exit(session.eval("1 + 1")))
  expect(Exit.isFailure(suspendedExit)).toBe(true)
  if (Exit.isFailure(suspendedExit)) {
    const fail = Cause.findErrorOption(suspendedExit.cause)
    expect(fail._tag).toBe("Some")
    if (fail._tag === "Some") expect(fail.value).toBeInstanceOf(SnapshotError)
  }
})

test("per-session leaf string cache skips store.put() on unchanged strings, drops dead strings, and never caches ArrayBuffer", async () => {
  const { store: base } = makeCasStore(0)
  let puts = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      puts++
      return base.put(bytes)
    },
    get: (key) => base.get(key),
  }
  const rt = Runtime.make()
  const session = rt.experimental.session({ store })
  await evalOk(session, "let big = 'M'.repeat(140_000); const dup = [big, big]")
  const snap1 = await session.save()
  expect(puts).toBe(1)
  const key = snap1.header.session?.blobs?.[0]
  expect(key).toBeString()

  // Second save with unchanged string: 0 puts, key still listed in header.session.blobs.
  await evalOk(session, "const small = 123")
  const snap2 = await session.save()
  expect(puts).toBe(1)
  expect(snap2.header.session?.blobs).toEqual([key!])

  // Restored session seeds its cache from decodedStrings: saving again performs 0 puts.
  const restored = await rt.experimental.restore(toBytes(snap2), { store })
  await evalOk(restored, "const another = 456")
  const snap3 = await restored.save()
  expect(puts).toBe(1)
  expect(snap3.header.session?.blobs).toEqual([key!])

  // Dropping the large string clears it from the cache so recreating it re-puts (safe with external blob GC).
  await evalOk(restored, "big = 'tiny'; dup.length = 0")
  const snapEmpty = await restored.save()
  expect(snapEmpty.header.session?.blobs).toBeUndefined()
  await evalOk(restored, "big = 'M'.repeat(140_000)")
  const snapRebuilt = await restored.save()
  expect(puts).toBe(2)
  expect(snapRebuilt.header.session?.blobs).toEqual([key!])

  // ArrayBuffer is NEVER cached by identity: mutating a Uint8Array view re-spills updated bytes.
  await evalOk(restored, "const ab = new ArrayBuffer(140_000); const view = new Uint8Array(ab); view[0] = 11")
  const snapBuf1 = await restored.save()
  expect(puts).toBe(3)
  await evalOk(restored, "view[0] = 99")
  const snapBuf2 = await restored.save()
  expect(puts).toBe(4)
  const restoredBuf = await rt.experimental.restore(toBytes(snapBuf2), { store })
  expect(await evalOk(restoredBuf, "view[0]")).toBe(99)
  const restoredOldBuf = await rt.experimental.restore(toBytes(snapBuf1), { store })
  expect(await evalOk(restoredOldBuf, "view[0]")).toBe(11)
})

test("re-suspending a resumed session reuses cached leaf string keys with 0 store.put() calls", async () => {
  const { store: base } = makeCasStore(0)
  let puts = 0
  const store: Runtime.SessionStore = {
    put: (bytes) => {
      puts++
      return base.put(bytes)
    },
    get: (key) => base.get(key),
  }
  const g1 = gatedRuntime()
  const s1 = g1.rt.experimental.session({ store })
  const r1 = s1.program("const big = 'Z'.repeat(140_000); await wait('a'); return big.length").run()
  await g1.entered("a")
  const susp1 = await s1.suspend()
  expect(await r1).toEqual(susp1)
  expect(puts).toBe(1)

  const g2 = gatedRuntime()
  const resumed = await g2.rt.experimental.resume(toBytes(susp1.state), { store })
  const r2 = resumed.program.run()
  await g2.entered("a")
  const susp2 = await resumed.session.suspend()
  expect(await r2).toEqual(susp2)
  expect(puts).toBe(1)
  expect(susp2.state.header.session?.blobs).toEqual(susp1.state.header.session?.blobs)
})

test("SessionStore.getMany (sync and async) and bounded fallback concurrency (8)", async () => {
  const { store: base } = makeCasStore(0)
  const rt = Runtime.make()
  const s = rt.experimental.session({ store: base })
  await evalOk(
    s,
    "const items = Array.from({ length: 20 }, (_, i) => String(i).padStart(4, '0') + 'Q'.repeat(140_000))",
  )
  const snap = await s.save()
  expect(snap.header.session?.blobs).toHaveLength(20)
  const raw = toBytes(snap)

  // Memoized toBytes returns the same Uint8Array instance.
  expect(toBytes(snap)).toBe(raw)

  // Sync getMany preserves Effect.runSync and skips single-key get().
  let syncGets = 0
  let syncBatchCalls = 0
  const syncBatchStore: Runtime.SessionStore = {
    put: base.put,
    get: (k) => {
      syncGets++
      return base.get(k)
    },
    getMany: (keys) => {
      syncBatchCalls++
      return new Map(keys.map((k) => [k, base.get(k) as Uint8Array]))
    },
  }
  const ert = EffectRuntime.make()
  const syncRestored = Effect.runSync(ert.experimental.restore(raw, { store: syncBatchStore }))
  expect(syncGets).toBe(0)
  expect(syncBatchCalls).toBe(1)
  expect(await Effect.runPromise(syncRestored.eval("items.map((x) => x.slice(0, 4))"))).toMatchObject({
    ok: true,
    value: Array.from({ length: 20 }, (_, i) => String(i).padStart(4, "0")),
  })

  // Async getMany & validation errors.
  let asyncGets = 0
  let asyncBatchCalls = 0
  const asyncBatchStore: Runtime.SessionStore = {
    put: base.put,
    get: (k) => {
      asyncGets++
      return base.get(k)
    },
    getMany: async (keys) => {
      asyncBatchCalls++
      await Promise.resolve()
      return new Map(keys.map((k) => [k, base.get(k) as Uint8Array]))
    },
  }
  const asyncRestored = await rt.experimental.restore(raw, { store: asyncBatchStore })
  expect(asyncGets).toBe(0)
  expect(asyncBatchCalls).toBe(1)
  expect(await evalOk(asyncRestored, "items.length")).toBe(20)

  const missingKeyStore: Runtime.SessionStore = {
    put: base.put,
    get: base.get,
    getMany: () => new Map(),
  }
  await expect(rt.experimental.restore(raw, { store: missingKeyStore })).rejects.toThrow(SnapshotError)

  const badTypeStore: Runtime.SessionStore = {
    put: base.put,
    get: base.get,
    getMany: () => ({}) as unknown as ReadonlyMap<string, Uint8Array>,
  }
  await expect(rt.experimental.restore(raw, { store: badTypeStore })).rejects.toThrow(SnapshotError)

  // Fallback without getMany caps parallel async get() calls to 8.
  let inFlight = 0
  let maxInFlight = 0
  const throttledStore: Runtime.SessionStore = {
    put: base.put,
    get: async (k) => {
      inFlight++
      if (inFlight > maxInFlight) maxInFlight = inFlight
      await new Promise((resolve) => setTimeout(resolve, 2))
      inFlight--
      return base.get(k)
    },
  }
  const fallbackRestored = await rt.experimental.restore(raw, { store: throttledStore })
  expect(maxInFlight).toBe(8)
  expect(await evalOk(fallbackRestored, "items[19].slice(0, 4)")).toBe("0019")

  // Fallback with 20 sync gets stays synchronous under Effect.runSync.
  const syncFallback = Effect.runSync(ert.experimental.restore(raw, { store: base }))
  expect(await Effect.runPromise(syncFallback.eval("items[0].slice(0, 4)"))).toMatchObject({ ok: true, value: "0000" })
})

test("shared string and ArrayBuffer CAS blob restores accurately when raw entries are released mid-decode", async () => {
  const { store } = makeCasStore(0)
  const rt = Runtime.make()
  const s = rt.experimental.session({ store })
  await evalOk(
    s,
    `
    const text = 'A'.repeat(140_000)
    const textAlias = text
    const ab1 = new Uint8Array(140_000).fill(65).buffer
    const ab2 = new Uint8Array(140_000).fill(65).buffer
    const lone = '\\uD800' + 'L'.repeat(140_000)
    const loneAlias = [lone, lone, lone]
  `,
  )
  const snap = await s.save()
  // text + ab1 + ab2 all share 1 CAS key; lone surrogate stays inline.
  expect(snap.header.session?.blobs).toHaveLength(1)
  const restored = await rt.experimental.restore(toBytes(snap), { store })
  expect(
    await evalOk(
      restored,
      `
      const v1 = new Uint8Array(ab1)
      const v2 = new Uint8Array(ab2)
      v1[0] = 66
      return [text.length, text === textAlias, v1[0], v2[0], ab1 === ab2, lone.charCodeAt(0), loneAlias[2].length]
    `,
    ),
  ).toEqual([140_000, true, 66, 65, false, 0xd800, 140_001])
})

test("session.run exposes the exact Run passed to globals(run) across concurrent async restores and resumes", async () => {
  const { store: base } = makeCasStore(0)
  const seen = new Map<string, Runtime.Run>()
  const makeRt = () =>
    Runtime.make({
      globals: (run) => {
        seen.set(run.id, run)
        return {
          tag: Host.fn(() => {
            run.metadata = { id: run.id }
            return run.id
          }),
        }
      },
    })

  const rt1 = makeRt()
  const sA = rt1.experimental.session({ runId: "run-a", store: base })
  expect(sA.run).toBe(seen.get("run-a")!)
  await evalOk(sA, "tag(); const big = 'A'.repeat(140_000)")
  const bytesA = toBytes(await sA.save())

  const sB = rt1.experimental.session({ runId: "run-b", store: base })
  expect(sB.run).toBe(seen.get("run-b")!)
  await evalOk(sB, "tag(); const big = 'B'.repeat(140_000)")
  const bytesB = toBytes(await sB.save())

  const delayedStore: Runtime.SessionStore = {
    put: base.put,
    get: async (key) => {
      await new Promise((resolve) => setTimeout(resolve, 5))
      return base.get(key)
    },
  }
  seen.clear()
  const rt2 = makeRt()
  const [rA, rB] = await Promise.all([
    rt2.experimental.restore(bytesA, { store: delayedStore }),
    rt2.experimental.restore(bytesB, { store: delayedStore }),
  ])
  expect(rA.run).toBe(seen.get("run-a")!)
  expect(rB.run).toBe(seen.get("run-b")!)
  expect(rA.run).not.toBe(rB.run)
  expect(rA.run.metadata).toEqual({ id: "run-a" })
  expect(rB.run.metadata).toEqual({ id: "run-b" })

  // Effect API exposes the exact same Run handle on session and resumed.session.
  const effectSeen = new Map<string, EffectRuntime.Run>()
  const ert = EffectRuntime.make({
    globals: (run) => {
      effectSeen.set(run.id, run)
      return { wait: EffectHost.fn(() => Effect.never, { type: "async", idempotent: true }) }
    },
  })
  const es = ert.experimental.session({ runId: "run-e", store: base })
  expect(es.run).toBe(effectSeen.get("run-e")!)
  const running = Effect.runPromise(es.program("const big = 'E'.repeat(140_000); await wait()").run())
  await new Promise((resolve) => setTimeout(resolve, 5))
  const suspended = await Effect.runPromise(es.suspend())
  await running
  effectSeen.clear()
  const resumed = await Effect.runPromise(ert.experimental.resume(toBytes(suspended.state), { store: delayedStore }))
  expect(resumed.session.run).toBe(effectSeen.get("run-e")!)
})

test("SessionStore accepts custom PromiseLike thenables for put, get, and getMany", async () => {
  const { store: base } = makeCasStore(0)
  const thenable = <A>(value: A): Promise<A> =>
    ({
      then(onFulfilled?: ((v: A) => unknown) | null) {
        return Promise.resolve().then(() => (onFulfilled ? onFulfilled(value) : value))
      },
    }) as Promise<A>

  const thenableStore: Runtime.SessionStore = {
    put: (bytes) => thenable(base.put(bytes) as string),
    get: (key) => thenable(base.get(key) as Uint8Array),
  }
  const rt = Runtime.make()
  const s = rt.experimental.session({ store: thenableStore })
  await evalOk(s, "const big = 'T'.repeat(140_000)")
  const snap = await s.save()
  const restored = await rt.experimental.restore(toBytes(snap), { store: thenableStore })
  expect(await evalOk(restored, "big.length")).toBe(140_000)

  const batchThenableStore: Runtime.SessionStore = {
    ...thenableStore,
    getMany: (keys) => thenable(new Map(keys.map((k) => [k, base.get(k) as Uint8Array]))),
  }
  const ert = EffectRuntime.make()
  const restoredEffect = await Effect.runPromise(ert.experimental.restore(toBytes(snap), { store: batchThenableStore }))
  expect(await Effect.runPromise(restoredEffect.eval("big.length"))).toMatchObject({ ok: true, value: 140_000 })
})

test("leaf blob externalization runs before intra-snapshot string interning and keeps blob keys un-interned", async () => {
  const { store } = makeCasStore(0)
  const rt = Runtime.make()
  const s = rt.experimental.session({ store })
  await evalOk(
    s,
    `
    const bigWellFormed = "W".repeat(140_000)
    const wfCopies = [bigWellFormed, bigWellFormed, bigWellFormed]
    const bigIllFormed = "\\uD800" + "I".repeat(140_000)
    const illCopies = [bigIllFormed, bigIllFormed, bigIllFormed]
    const dualKey = "K".repeat(140_000)
    const o1 = Object.create(null); o1[dualKey] = dualKey
    const o2 = Object.create(null); o2[dualKey] = dualKey
  `,
  )
  const snap = await s.save()
  const blobs = snap.header.session?.blobs ?? []
  expect(blobs).toHaveLength(2)
  // Well-formed values are spilled to CAS, never placed in snapshot.strings (unless also repeated as property keys).
  expect(snap.strings?.some((entry) => entry === "W".repeat(140_000))).toBe(false)
  // Blob hex keys inside ["x", ["session.blob", key]] are never rewritten into string table entries.
  for (const key of blobs) expect(snap.strings?.includes(key)).toBe(false)
  // Repeated >= 128 KiB lone-surrogate strings stay inline and are interned in snapshot.strings.
  expect(snap.strings?.some((entry) => entry.length === 140_001 && entry.charCodeAt(0) === 0xd800)).toBe(true)
  // Repeated >= 128 KiB property key is interned while its value is spilled.
  expect(snap.strings?.includes("K".repeat(140_000))).toBe(true)

  const restored = await rt.experimental.restore(toBytes(snap), { store })
  expect(
    await evalOk(
      restored,
      `wfCopies.every((x) => x === bigWellFormed && x.length === 140_000)
        && illCopies.every((x) => x === bigIllFormed && x.length === 140_001 && x.charCodeAt(0) === 0xd800)
        && o1[dualKey] === dualKey && o2[dualKey] === dualKey && Object.keys(o1)[0] === dualKey`,
    ),
  ).toBe(true)
})

test("Host.observe after() re-checks call.paused() when a sibling hook starts a new tentative suspend on rollback", async () => {
  const runCase = async (kind: "fn" | "durable" | "effect") => {
    const blobs = new Map<string, Uint8Array>()
    let putGate: PromiseWithResolvers<void> | undefined
    let putEntered: PromiseWithResolvers<void> | undefined
    const store: Runtime.SessionStore = {
      put(bytes) {
        const key = new Bun.CryptoHasher("sha256").update(bytes).digest("hex")
        const copy = new Uint8Array(bytes)
        if (putGate !== undefined) {
          putEntered?.resolve()
          const gate = putGate.promise
          return gate.then(() => {
            blobs.set(key, copy)
            return key
          })
        }
        blobs.set(key, copy)
        return key
      },
      get: (key) => blobs.get(key)!,
    }
    const enteredA = Promise.withResolvers<void>()
    const enteredB = Promise.withResolvers<void>()
    const gateA = Promise.withResolvers<string>()
    const gateB = Promise.withResolvers<string>()
    const afterLog: Array<{ which: string; duringSecondPause: boolean }> = []
    let secondPauseActive = false
    let putGate2: PromiseWithResolvers<void> | undefined
    let susp2: Promise<Runtime.Suspended> | undefined

    if (kind === "effect") {
      let es!: EffectRuntime.Session
      const ert = EffectRuntime.make({
        globals: () => ({
          w: EffectHost.observe(
            EffectHost.fn(
              (args) =>
                Effect.promise(() => {
                  if (args[0] === "A") {
                    enteredA.resolve()
                    return gateA.promise
                  }
                  enteredB.resolve()
                  return gateB.promise
                }),
              { type: "async", idempotent: true },
            ),
            {
              after: (call) =>
                Effect.sync(() => {
                  const which = String(call.args[0])
                  afterLog.push({ which, duringSecondPause: secondPauseActive })
                  if (which === "A") {
                    putGate2 = Promise.withResolvers<void>()
                    putGate = putGate2
                    secondPauseActive = true
                    susp2 = Effect.runPromise(es.suspend())
                  }
                }),
            },
          ),
        }),
      })
      es = ert.experimental.session({ store })
      const pA = Effect.runPromise(es.program(`const a = "A".repeat(140_000); return await w("A")`).run())
      const pB = Effect.runPromise(es.program(`const b = "B".repeat(140_000); return await w("B")`).run())
      await Promise.all([enteredA.promise, enteredB.promise])

      const putGate1 = Promise.withResolvers<void>()
      putEntered = Promise.withResolvers<void>()
      putGate = putGate1
      const susp1 = Effect.runPromise(es.suspend()).catch((e) => e)
      await putEntered.promise

      gateA.resolve("va")
      gateB.resolve("vb")
      for (let i = 0; i < 6; i++) await Promise.resolve()
      expect(afterLog).toEqual([])

      putGate = undefined
      putGate1.reject(new Error("put1 failed"))
      await susp1
      for (let i = 0; i < 8; i++) await Promise.resolve()
      expect(afterLog).toEqual([{ which: "A", duringSecondPause: false }])

      putGate2!.resolve()
      expect((await susp2!).ok).toBe("suspended")
      secondPauseActive = false
      for (let i = 0; i < 6; i++) await Promise.resolve()
      expect(afterLog).toEqual([{ which: "A", duringSecondPause: false }])
      expect((await pA).ok).toBe("suspended")
      expect((await pB).ok).toBe("suspended")
      return
    }

    let s!: Runtime.Session
    const rt = Runtime.make({
      globals: () => ({
        w: Host.observe(
          kind === "fn"
            ? Host.fn(
                (args) => {
                  if (args[0] === "A") {
                    enteredA.resolve()
                    return gateA.promise
                  }
                  enteredB.resolve()
                  return gateB.promise
                },
                { type: "async", idempotent: true },
              )
            : Host.durableFn<{ which: string }>({
                start: (args) => ({ which: String(args[0]) }),
                wait: (data) => {
                  if (data.which === "A") {
                    enteredA.resolve()
                    return gateA.promise
                  }
                  enteredB.resolve()
                  return gateB.promise
                },
                cancel: () => {},
              }),
          {
            after: (call) => {
              const which = String(call.args[0])
              afterLog.push({ which, duringSecondPause: secondPauseActive })
              if (which === "A") {
                putGate2 = Promise.withResolvers<void>()
                putGate = putGate2
                secondPauseActive = true
                susp2 = s.suspend()
              }
            },
          },
        ),
      }),
    })
    s = rt.experimental.session({ store })
    const pA = s.program(`const a = "A".repeat(140_000); return await w("A")`).run()
    const pB = s.program(`const b = "B".repeat(140_000); return await w("B")`).run()
    await Promise.all([enteredA.promise, enteredB.promise])

    const putGate1 = Promise.withResolvers<void>()
    putEntered = Promise.withResolvers<void>()
    putGate = putGate1
    const susp1 = s.suspend().catch((e) => e)
    await putEntered.promise

    gateA.resolve("va")
    gateB.resolve("vb")
    for (let i = 0; i < 6; i++) await Promise.resolve()
    expect(afterLog).toEqual([])

    putGate = undefined
    putGate1.reject(new Error("put1 failed"))
    await susp1
    for (let i = 0; i < 8; i++) await Promise.resolve()
    expect(afterLog).toEqual([{ which: "A", duringSecondPause: false }])

    putGate2!.resolve()
    expect((await susp2!).ok).toBe("suspended")
    secondPauseActive = false
    for (let i = 0; i < 6; i++) await Promise.resolve()
    expect(afterLog).toEqual([{ which: "A", duringSecondPause: false }])
    expect((await pA).ok).toBe("suspended")
    expect((await pB).ok).toBe("suspended")
  }

  await runCase("fn")
  await runCase("durable")
  await runCase("effect")
})