import { describe, expect, test } from "bun:test"
import { Context, Effect, Exit, Fiber } from "effect"
import { Host, Runtime, toBytes } from "../src/effect/index.js"
import { Host as PromiseHost, Runtime as PromiseRuntime } from "../src/index.js"

class ServiceA extends Context.Service<ServiceA, { readonly read: (i: number) => string }>()("ServiceA") {}
class ServiceB extends Context.Service<ServiceB, { readonly close: () => string }>()("ServiceB") {}
class ServiceC extends Context.Service<ServiceC, { readonly onThrow: (msg: string) => string }>()("ServiceC") {}

const latch = <A = void>() => {
  let resolve!: (value: A) => void
  const promise = new Promise<A>((done) => (resolve = done))
  return { promise, resolve }
}

describe("host async iterables", () => {
  test("AsyncGenerator works with for await, Array.fromAsync, yield*, and manual next()", async () => {
    async function* notes(prefix: string) {
      yield `${prefix}:1`
      await Bun.sleep(1)
      yield `${prefix}:2`
      yield `${prefix}:3`
    }

    const runtime = PromiseRuntime.make({
      globals: () => ({
        worker: {
          notes: PromiseHost.fn(([prefix]) => notes(String(prefix))),
        },
      }),
    })

    const result = await runtime.execute(`
      const seen = []
      for await (const note of worker.notes("a")) seen.push(note)

      const all = await Array.fromAsync(worker.notes("b"))

      async function* relay() {
        yield* worker.notes("c")
      }
      const relayed = []
      for await (const note of relay()) relayed.push(note)

      const gen = worker.notes("d")
      const sameSelf = gen[Symbol.asyncIterator]() === gen
      const first = await gen.next()
      const rest = []
      for await (const note of gen) rest.push(note)

      return { seen, all, relayed, sameSelf, first, rest }
    `)

    expect(result).toMatchObject({
      ok: true,
      value: {
        seen: ["a:1", "a:2", "a:3"],
        all: ["b:1", "b:2", "b:3"],
        relayed: ["c:1", "c:2", "c:3"],
        sameSelf: true,
        first: { value: "d:1", done: false },
        rest: ["d:2", "d:3"],
      },
    })
  })

  test("plain objects and custom classes with [Symbol.asyncIterator] cross cleanly", async () => {
    class Cursor {
      private i = 0
      async next() {
        return this.i < 2 ? { value: `c${this.i++}`, done: false } : { value: undefined, done: true }
      }
    }
    class NoteStream {
      [Symbol.asyncIterator]() {
        return new Cursor()
      }
    }

    const reusable = {
      id: "stream-1",
      tag: () => "tagged",
      [Symbol.asyncIterator]() {
        let i = 0
        return {
          async next() {
            return i < 2 ? { value: i++, done: false } : { value: undefined, done: true }
          },
        }
      },
    }

    const makeSelfIterator = () => ({
      id: "self-1",
      i: 0,
      [Symbol.asyncIterator]() {
        return this
      },
      async next() {
        return this.i < 2 ? { value: `s${this.i++}`, done: false } : { value: undefined, done: true }
      },
    })

    const runtime = PromiseRuntime.make({
      globals: () => ({
        reusable,
        makeClass: PromiseHost.fn(() => new NoteStream()),
        makeSelf: PromiseHost.fn(() => makeSelfIterator()),
      }),
    })

    const result = await runtime.execute(`
      const first = await Array.fromAsync(reusable)
      const second = await Array.fromAsync(reusable)
      const fromClass = await Array.fromAsync(makeClass())
      const self = makeSelf()
      const selfSame = self[Symbol.asyncIterator]() === self
      const fromSelf = await Array.fromAsync(self)
      return {
        id: reusable.id,
        tag: reusable.tag(),
        first,
        second,
        fromClass,
        selfId: self.id,
        selfSame,
        fromSelf,
      }
    `)

    expect(result).toMatchObject({
      ok: true,
      value: {
        id: "stream-1",
        tag: "tagged",
        first: [0, 1],
        second: [0, 1],
        fromClass: ["c0", "c1"],
        selfId: "self-1",
        selfSame: true,
        fromSelf: ["s0", "s1"],
      },
    })
  })

  test("values yielded by a host async iterator cross through fromHost", async () => {
    async function* rich() {
      yield {
        at: new Date(1000),
        tags: new Set(["x", "y"]),
        meta: new Map([["k", 7]]),
        bytes: new Uint8Array([1, 2, 3]),
        ack: () => "acked",
      }
    }

    const runtime = PromiseRuntime.make({
      globals: () => ({ rich: PromiseHost.fn(() => rich()) }),
    })

    expect(
      await runtime.execute(`
        for await (const item of rich()) {
          return [
            item.at instanceof Date && item.at.getTime(),
            item.tags.has("y"),
            item.meta.get("k"),
            [...item.bytes],
            item.ack(),
          ]
        }
      `),
    ).toMatchObject({
      ok: true,
      value: [1000, true, 7, [1, 2, 3], "acked"],
    })
  })

  test("break, return, and throw inside for await invoke host return() cleanup", async () => {
    const log: Array<string> = []

    async function* tracked(name: string) {
      try {
        yield 1
        yield 2
        yield 3
      } finally {
        log.push(`closed:${name}`)
      }
    }

    const noReturn = {
      [Symbol.asyncIterator]() {
        let i = 0
        return {
          async next() {
            return i < 5 ? { value: i++, done: false } : { value: undefined, done: true }
          },
        }
      },
    }

    const runtime = PromiseRuntime.make({
      globals: () => ({
        tracked: PromiseHost.fn(([name]) => tracked(String(name))),
        noReturn,
      }),
    })

    const result = await runtime.execute(`
      const out = []
      for await (const x of tracked("break")) {
        out.push(x)
        if (x === 1) break
      }
      const early = async () => {
        for await (const x of tracked("return")) {
          if (x === 2) return x
        }
      }
      const earlyVal = await early()
      let caught
      try {
        for await (const x of tracked("throw")) {
          if (x === 1) throw new Error("stop")
        }
      } catch (e) {
        caught = e.message
      }
      for await (const x of noReturn) {
        if (x === 1) break
      }
      return { out, earlyVal, caught }
    `)

    expect(result).toMatchObject({
      ok: true,
      value: { out: [1], earlyVal: 2, caught: "stop" },
    })
    expect(log).toEqual(["closed:break", "closed:return", "closed:throw"])
  })

  test("errors thrown or rejected from next() reach the loop and preserve Host.fail diagnostics", async () => {
    async function* failing() {
      yield "ok"
      throw PromiseHost.fail("StreamBroken", "lost connection", ["retry"])
    }

    const runtime = PromiseRuntime.make({
      globals: () => ({
        failing: PromiseHost.fn(() => failing()),
      }),
    })

    expect(
      await runtime.execute(`
        const seen = []
        let err
        try {
          for await (const x of failing()) seen.push(x)
        } catch (e) {
          err = e.message
        }
        return [seen, err]
      `),
    ).toMatchObject({
      ok: true,
      value: [["ok"], "lost connection"],
    })

    expect(
      await runtime.execute(`
        for await (const x of failing()) {}
      `),
    ).toMatchObject({
      ok: false,
      error: { kind: "StreamBroken", message: "lost connection", suggestions: ["retry"] },
    })
  })

  test("invalid [Symbol.asyncIterator]() results produce standard TypeErrors", async () => {
    const runtime = PromiseRuntime.make({
      globals: () => ({
        badPrimitive: { [Symbol.asyncIterator]: () => 42 },
        missingNext: { [Symbol.asyncIterator]: () => ({}) },
      }),
    })

    expect(await runtime.execute(`for await (const x of badPrimitive) {}`)).toMatchObject({
      ok: false,
      error: { message: expect.stringContaining("Iterator method result must be an object") },
    })
    expect(await runtime.execute(`for await (const x of missingNext) {}`)).toMatchObject({
      ok: false,
      error: { message: expect.stringContaining("Iterator next must be a function") },
    })
  })

  test("aborting a run aborts Host.asyncIterable call.signal and closes raw async iterators", async () => {
    const rawStarted = latch()
    const rawClosed = latch()
    const hostStarted = latch()
    let hostSignal: AbortSignal | undefined

    const rawHanging = {
      [Symbol.asyncIterator]() {
        return {
          next() {
            rawStarted.resolve()
            return new Promise<IteratorResult<string>>(() => {})
          },
          return() {
            rawClosed.resolve()
            return Promise.resolve({ value: undefined, done: true as const })
          },
        }
      },
    }

    const hostHanging = PromiseHost.asyncIterable(() => ({
      next(_, call) {
        hostSignal = call.signal
        hostStarted.resolve()
        return new Promise(() => {})
      },
    }))

    const runtime = PromiseRuntime.make({
      globals: () => ({ rawHanging, hostHanging }),
    })

    const c1 = new AbortController()
    const r1 = runtime.execute(`for await (const x of rawHanging) {}`, { signal: c1.signal })
    await rawStarted.promise
    c1.abort("cancel-raw")
    await expect(r1).rejects.toMatchObject({ name: "AbortError", cause: "cancel-raw" })
    await rawClosed.promise

    const c2 = new AbortController()
    const r2 = runtime.execute(`for await (const x of hostHanging) {}`, { signal: c2.signal })
    await hostStarted.promise
    c2.abort("cancel-host")
    await expect(r2).rejects.toMatchObject({ name: "AbortError", cause: "cancel-host" })
    expect(hostSignal?.aborted).toBe(true)
  })

  test("aborting after many steps invokes raw iterator return() at most once, and never after done: true", async () => {
    // 1. Yield 50 items, then hang on item 51 and abort: return() must fire exactly once.
    const hangingReady = latch()
    const hangingClosed = latch()
    let hangingReturns = 0
    let seenBeforeAbort = 0

    const manyThenHang = {
      [Symbol.asyncIterator]() {
        let i = 0
        return {
          next() {
            if (i < 50) return Promise.resolve({ value: i++, done: false as const })
            hangingReady.resolve()
            return new Promise<IteratorResult<number>>(() => {})
          },
          return() {
            hangingReturns++
            hangingClosed.resolve()
            return Promise.resolve({ value: undefined, done: true as const })
          },
        }
      },
    }

    // 2. Yield 50 items and finish with done: true, then hang on something else and abort: return() must fire 0 times.
    const finishedHangStarted = latch()
    let finishedReturns = 0

    const manyThenDone = {
      [Symbol.asyncIterator]() {
        let i = 0
        return {
          next() {
            if (i < 50) return Promise.resolve({ value: i++, done: false as const })
            return Promise.resolve({ value: undefined, done: true as const })
          },
          return() {
            finishedReturns++
            return Promise.resolve({ value: undefined, done: true as const })
          },
        }
      },
    }

    // 3. Multiple concurrent pending next() calls aborted together: return() must fire once.
    let concurrentPending = 0
    const bothPending = latch()
    const concurrentClosed = latch()
    let concurrentReturns = 0

    const concurrentHang = {
      [Symbol.asyncIterator]() {
        return {
          next() {
            concurrentPending++
            if (concurrentPending === 2) bothPending.resolve()
            return new Promise<IteratorResult<number>>(() => {})
          },
          return() {
            concurrentReturns++
            concurrentClosed.resolve()
            return Promise.resolve({ value: undefined, done: true as const })
          },
        }
      },
    }

    const runtime = PromiseRuntime.make({
      globals: () => ({
        manyThenHang,
        manyThenDone,
        concurrentHang,
        count: PromiseHost.fn(() => {
          seenBeforeAbort++
        }),
        park: PromiseHost.fn(
          () => {
            finishedHangStarted.resolve()
            return new Promise(() => {})
          },
          { type: "async" },
        ),
      }),
    })

    const c1 = new AbortController()
    const r1 = runtime.execute(`for await (const x of manyThenHang) { count(x) }`, { signal: c1.signal })
    await hangingReady.promise
    c1.abort("stop-midway")
    await expect(r1).rejects.toMatchObject({ name: "AbortError", cause: "stop-midway" })
    await hangingClosed.promise
    expect(seenBeforeAbort).toBe(50)
    expect(hangingReturns).toBe(1)

    const c2 = new AbortController()
    const r2 = runtime.execute(
      `
        const items = []
        for await (const x of manyThenDone) items.push(x)
        await park()
      `,
      { signal: c2.signal },
    )
    await finishedHangStarted.promise
    c2.abort("stop-after-done")
    await expect(r2).rejects.toMatchObject({ name: "AbortError", cause: "stop-after-done" })
    expect(finishedReturns).toBe(0)

    const c3 = new AbortController()
    const r3 = runtime.execute(
      `
        const it = concurrentHang[Symbol.asyncIterator]()
        await Promise.all([it.next(), it.next()])
      `,
      { signal: c3.signal },
    )
    await bothPending.promise
    c3.abort("stop-concurrent")
    await expect(r3).rejects.toMatchObject({ name: "AbortError", cause: "stop-concurrent" })
    await concurrentClosed.promise
    expect(concurrentReturns).toBe(1)
  })

  test("async iterable and iterator methods reject host-returned functions by default", async () => {
    const read = () => "secret"
    const rawIterable = {
      [Symbol.asyncIterator]() {
        return {
          async next() {
            return { value: undefined, done: true as const }
          },
        }
      },
    }
    const hostIterable = PromiseHost.asyncIterable(() => ({
      next: async () => ({ value: undefined, done: true as const }),
    }))
    const runtime = PromiseRuntime.make({
      globals: () => ({
        open: PromiseHost.fn(() => ({ read })),
        rawIterable,
        hostIterable,
      }),
    })

    for (const code of [
      `hostIterable[Symbol.asyncIterator](open().read)`,
      `await hostIterable[Symbol.asyncIterator]().next(open().read)`,
      `rawIterable[Symbol.asyncIterator](open().read)`,
      `await rawIterable[Symbol.asyncIterator]().next(open().read)`,
    ]) {
      expect(await runtime.execute(code)).toMatchObject({
        ok: false,
        error: { message: expect.stringContaining("contains a function, which cannot be passed to the host") },
      })
    }
  })

  test("concurrent for await loops interleave cleanly", async () => {
    const a1 = latch<string>()
    const b1 = latch<string>()
    const order: Array<string> = []

    const makeStream = (first: Promise<string>, second: string) =>
      PromiseHost.asyncIterable(() => {
        let step = 0
        return {
          async next() {
            step++
            if (step === 1) return { value: await first, done: false }
            if (step === 2) return { value: second, done: false }
            return { value: undefined, done: true }
          },
        }
      })

    const runtime = PromiseRuntime.make({
      globals: () => ({
        a: makeStream(a1.promise, "a2"),
        b: makeStream(b1.promise, "b2"),
        record: PromiseHost.fn(([v]) => {
          order.push(String(v))
          if (v === "b1") a1.resolve("a1")
        }),
      }),
    })

    const running = runtime.execute(`
      const drain = async (s) => {
        const out = []
        for await (const v of s) { record(v); out.push(v) }
        return out
      }
      return await Promise.all([drain(a), drain(b)])
    `)

    await Bun.sleep(5)
    // Resolve b1 first; a1 only resolves once b1 has been yielded and processed, proving concurrency.
    b1.resolve("b1")
    expect(await running).toMatchObject({
      ok: true,
      value: [
        ["a1", "a2"],
        ["b1", "b2"],
      ],
    })
    expect(order[0]).toBe("b1")
    expect(order).toContain("a1")
  })

  test("Effect Host.asyncIterable infers Services<G> across next/return/throw and supports interruption", async () => {
    const log: Array<string> = []

    const makeIterable = () =>
      Host.asyncIterable(() => {
        let i = 0
        return {
          next: () =>
            Effect.map(ServiceA, (a) => (i < 2 ? { value: a.read(i++), done: false } : { value: undefined, done: true })),
          return: () => Effect.map(ServiceB, (b) => ({ value: b.close(), done: true })),
          throw: (reason) =>
            Effect.map(ServiceC, (c) => ({ value: c.onThrow((reason as Error).message), done: true })),
        }
      })

    const runtime = Runtime.make({
      globals: () => ({
        events: makeIterable(),
        open: Host.fn(() => makeIterable()),
        openAsync: Host.fn(() => Effect.succeed(makeIterable())),
        hanging: Host.asyncIterable(() => ({
          next: () =>
            Effect.never.pipe(
              Effect.onInterrupt(() => Effect.sync(() => void log.push("interrupted"))),
            ),
        })),
      }),
    })

    const effect = runtime.execute(`
      const a = await Array.fromAsync(events)
      const b = []
      for await (const x of open()) {
        b.push(x)
        if (b.length === 1) break
      }
      const it = openAsync()[Symbol.asyncIterator]()
      const thrown = await it.throw(new Error("oops"))
      return { a, b, thrown }
    `)

    // @ts-expect-error ServiceA, ServiceB, and ServiceC are required
    void (() => Effect.runPromise(effect))
    // @ts-expect-error ServiceB and ServiceC are missing
    void (() => Effect.runPromise(Effect.provideService(effect, ServiceA, { read: String })))
    void (() =>
      Effect.runPromise(
        // @ts-expect-error ServiceC is missing
        effect.pipe(
          Effect.provideService(ServiceA, { read: String }),
          Effect.provideService(ServiceB, { close: () => "c" }),
        ),
      ))

    const result = await Effect.runPromise(
      effect.pipe(
        Effect.provideService(ServiceA, { read: (n) => `item:${n}` }),
        Effect.provideService(ServiceB, {
          close: () => {
            log.push("returned")
            return "closed"
          },
        }),
        Effect.provideService(ServiceC, { onThrow: (msg) => `caught:${msg}` }),
      ),
    )

    expect(result).toMatchObject({
      ok: true,
      value: {
        a: ["item:0", "item:1"],
        b: ["item:0"],
        thrown: { value: "caught:oops", done: true },
      },
    })
    expect(log).toEqual(["returned"])

    // Interrupting an Effect run while awaiting next() interrupts the Effect fiber cleanly.
    const exit = await Effect.runPromiseExit(
      Effect.gen(function* () {
        const fiber = yield* Effect.forkChild(
          runtime.execute(`for await (const x of hanging) {}`).pipe(
            Effect.provideService(ServiceA, { read: String }),
            Effect.provideService(ServiceB, { close: () => "" }),
            Effect.provideService(ServiceC, { onThrow: String }),
          ),
        )
        yield* Effect.sleep(5)
        yield* Fiber.interrupt(fiber)
        return yield* Fiber.await(fiber)
      }),
    )
    expect(Exit.isSuccess(exit) && Exit.hasInterrupts(exit.value)).toBe(true)
    expect(log).toContain("interrupted")
  })

  test("suspend while awaiting next() fails cleanly with SuspendError naming the iterator step", async () => {
    const waiting = latch()
    const release = latch<string>()

    const runtime = Runtime.make({
      globals: () => ({
        worker: {
          notes: Host.fn(() =>
            Host.asyncIterable(() => {
              let done = false
              return {
                next: () => {
                  if (done) return { value: undefined, done: true }
                  done = true
                  waiting.resolve()
                  return release.promise.then((value) => ({ value, done: false }))
                },
              }
            }),
          ),
        },
      }),
    })

    const program = runtime.program(`
      const out = []
      for await (const note of worker.notes()) out.push(note)
      return out
    `)
    const fiber = Effect.runFork(program.run())
    await waiting.promise
    const error = await Effect.runPromise(Effect.flip(program.suspend()))
    expect(error.running).toMatchObject([{ path: "worker.notes[Symbol.asyncIterator]().next" }])
    expect(error.message).toContain("worker.notes[Symbol.asyncIterator]().next")

    // The run stays alive after a refused suspend and finishes once the step resolves.
    release.resolve("hello")
    expect(await Effect.runPromise(Fiber.join(fiber))).toMatchObject({ ok: true, value: ["hello"] })
  })

  test("global Host.asyncIterable survives suspend before iteration; an open iterator becomes lost between steps", async () => {
    const waiting = latch()
    const gate = latch<void>()

    const make = (hangPause: boolean) =>
      Runtime.make({
        globals: () => ({
          events: Host.asyncIterable(() => {
            let i = 0
            return {
              next: () => (i < 2 ? { value: `e${i++}`, done: false } : { value: undefined, done: true }),
            }
          }),
          pause: Host.fn(
            () =>
              hangPause
                ? Effect.andThen(
                    Effect.sync(() => waiting.resolve()),
                    Effect.promise(() => gate.promise),
                  )
                : Effect.void,
            { type: "async", idempotent: true },
          ),
        }),
      })

    // 1. Suspending before iterating a global Host.asyncIterable resumes cleanly.
    const before = make(true).program(`await pause(); return await Array.fromAsync(events)`)
    const f1 = Effect.runFork(before.run())
    await waiting.promise
    const s1 = await Effect.runPromise(before.suspend())
    expect(await Effect.runPromise(Fiber.join(f1))).toBe(s1)
    if (s1.ok !== "suspended") throw new Error("expected suspended")
    expect(await Effect.runPromise(make(false).resume(toBytes(s1.state)).run())).toMatchObject({
      ok: true,
      value: ["e0", "e1"],
    })

    // 2. Suspending between steps of an open iterator loses the live iterator, while a fresh loop on `events` still works.
    const waiting2 = latch()
    const makeMid = (hangPause: boolean) =>
      Runtime.make({
        globals: () => ({
          events: Host.asyncIterable(() => {
            let i = 0
            return {
              next: () => (i < 2 ? { value: `e${i++}`, done: false } : { value: undefined, done: true }),
            }
          }),
          pause: Host.fn(
            () =>
              hangPause
                ? Effect.andThen(
                    Effect.sync(() => waiting2.resolve()),
                    Effect.promise(() => gate.promise),
                  )
                : Effect.void,
            { type: "async", idempotent: true },
          ),
        }),
      })

    const mid = makeMid(true).program(`
      let lostMessage
      try {
        for await (const e of events) {
          await pause()
        }
      } catch (error) {
        lostMessage = error.message
      }
      const fresh = await Array.fromAsync(events)
      return { lostMessage, fresh }
    `)
    const f2 = Effect.runFork(mid.run())
    await waiting2.promise
    const s2 = await Effect.runPromise(mid.suspend())
    expect(await Effect.runPromise(Fiber.join(f2))).toBe(s2)
    if (s2.ok !== "suspended") throw new Error("expected suspended")
    expect(await Effect.runPromise(makeMid(false).resume(toBytes(s2.state)).run())).toMatchObject({
      ok: true,
      value: {
        lostMessage: expect.stringContaining("came from the host and was lost when the run was suspended"),
        fresh: ["e0", "e1"],
      },
    })
  })
})
