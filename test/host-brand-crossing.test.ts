import { describe, expect, test } from "bun:test"
import { Host, Runtime, StreamingResponse } from "../src/index.js"

const runWithGive = (give: () => unknown, code = "return give()") =>
  Runtime.make({ globals: () => ({ give: Host.fn(give) }) }).execute(code)

const getter = (effect: () => void, result: unknown) => ({
  configurable: true,
  get() {
    effect()
    return result
  },
})

const iterator = (effect: () => void, item: unknown) => ({
  configurable: true,
  value: function* () {
    effect()
    yield item
  },
})

const forgedCases = (effect: () => void): ReadonlyArray<readonly [string, unknown]> => [
  [
    "Date",
    Object.create(Date.prototype, {
      length: getter(effect, 0),
      [Symbol.iterator]: iterator(effect, 1),
    }),
  ],
  [
    "RegExp",
    Object.create(RegExp.prototype, {
      source: getter(effect, "evil"),
      flags: getter(effect, "g"),
      [Symbol.iterator]: iterator(effect, ["evil"]),
    }),
  ],
  [
    "ArrayBuffer",
    Object.create(ArrayBuffer.prototype, {
      length: getter(effect, 8),
      byteLength: getter(effect, 8),
      [Symbol.iterator]: iterator(effect, 1),
    }),
  ],
  [
    "URL",
    Object.create(URL.prototype, {
      href: getter(effect, "https://forged.example/"),
      [Symbol.iterator]: iterator(effect, ["evil"]),
    }),
  ],
  [
    "URLSearchParams",
    Object.create(URLSearchParams.prototype, {
      size: getter(effect, 0),
      [Symbol.iterator]: iterator(effect, ["evil", "9"]),
      entries: {
        configurable: true,
        value: function* () {
          effect()
          yield ["evil", "9"]
        },
      },
    }),
  ],
  [
    "Headers",
    Object.create(Headers.prototype, {
      size: getter(effect, 0),
      [Symbol.iterator]: iterator(effect, ["evil", "9"]),
      entries: {
        configurable: true,
        value: function* () {
          effect()
          yield ["evil", "9"]
        },
      },
    }),
  ],
  [
    "Map",
    Object.create(Map.prototype, {
      size: getter(effect, 0),
      [Symbol.iterator]: iterator(effect, ["evil", 9]),
      entries: {
        configurable: true,
        value: function* () {
          effect()
          yield ["evil", 9]
        },
      },
    }),
  ],
  [
    "Set",
    Object.create(Set.prototype, {
      size: getter(effect, 0),
      [Symbol.iterator]: iterator(effect, 99),
      values: {
        configurable: true,
        value: function* () {
          effect()
          yield 99
        },
      },
    }),
  ],
  ["Date.prototype", Date.prototype],
  ["RegExp.prototype", RegExp.prototype],
  ["ArrayBuffer.prototype", ArrayBuffer.prototype],
  ["URL.prototype", URL.prototype],
  ["URLSearchParams.prototype", URLSearchParams.prototype],
  ["Headers.prototype", Headers.prototype],
  ["Map.prototype", Map.prototype],
  ["Set.prototype", Set.prototype],
  ["Error.prototype", Error.prototype],
  ["StreamingResponse.prototype", StreamingResponse.prototype],
  [
    "StreamingResponse",
    Object.create(StreamingResponse.prototype, {
      response: getter(effect, new Response("forged")),
      redirected: getter(effect, false),
    }),
  ],
]

const proxyCases = (): ReadonlyArray<readonly [string, unknown]> => [
  ["Date", new Proxy(new Date(0), {})],
  ["RegExp", new Proxy(/abc/gi, {})],
  ["ArrayBuffer", new Proxy(new ArrayBuffer(8), {})],
  ["URL", new Proxy(new URL("https://example.com/"), {})],
  ["URLSearchParams", new Proxy(new URLSearchParams("a=1"), {})],
  ["Headers", new Proxy(new Headers([["x-test", "one"]]), {})],
  ["Map", new Proxy(new Map([["a", 1]]), {})],
  ["Set", new Proxy(new Set([1, 2]), {})],
  ["StreamingResponse", new Proxy(new StreamingResponse(new Response("hi")), {})],
]

describe("host built-in brand checks", () => {
  test("forged prototypes and proxies of every built-in are refused without running host getters or iterators", async () => {
    let hostSideEffects = 0
    const effect = () => {
      hostSideEffects += 1
    }
    for (const [name, candidate] of [...forgedCases(effect), ...proxyCases()]) {
      const outcome = await runWithGive(() => candidate)
      if (outcome.ok) throw new Error(`expected ${name} to be refused`)
      expect(outcome.error.message).toContain("cannot hold")
    }
    expect(hostSideEffects).toBe(0)
  })

  test("real built-ins cross from their internal state when own properties or iterators are overridden", async () => {
    let hostSideEffects = 0
    const effect = () => {
      hostSideEffects += 1
    }
    const map = new Map([
      ["a", 1],
      ["b", 2],
    ])
    Object.defineProperty(map, Symbol.iterator, {
      configurable: true,
      value: function* () {
        effect()
        yield ["evil", 999]
      },
    })
    const set = new Set([1, 2])
    Object.defineProperty(set, Symbol.iterator, {
      configurable: true,
      value: function* () {
        effect()
        yield 99
      },
    })
    const params = new URLSearchParams("a=1&a=2&b=3")
    Object.defineProperty(params, Symbol.iterator, {
      configurable: true,
      value: function* () {
        effect()
        yield ["evil", "9"]
      },
    })
    const headers = new Headers([
      ["x-test", "one"],
      ["x-test", "two"],
      ["set-cookie", "a=1; Path=/"],
      ["set-cookie", "b=2; Path=/"],
    ])
    Object.defineProperty(headers, Symbol.iterator, {
      configurable: true,
      value: function* () {
        effect()
        yield ["evil", "9"]
      },
    })
    const regexp = /ab+c/gi
    Object.defineProperty(regexp, "source", {
      configurable: true,
      get() {
        effect()
        return "evil"
      },
    })
    Object.defineProperty(regexp, "flags", {
      configurable: true,
      get() {
        effect()
        return "g"
      },
    })
    const url = new URL("https://example.com/path?q=1")
    Object.defineProperty(url, "href", {
      configurable: true,
      get() {
        effect()
        return "https://evil.example/"
      },
    })
    const buffer = new ArrayBuffer(3)
    new Uint8Array(buffer).set([1, 2, 3])
    Object.defineProperty(buffer, "byteLength", {
      configurable: true,
      get() {
        effect()
        return 99
      },
    })
    Object.defineProperty(buffer, "length", {
      configurable: true,
      get() {
        effect()
        return 99
      },
    })
    Object.defineProperty(buffer, Symbol.iterator, {
      configurable: true,
      value: function* () {
        effect()
        yield 9
      },
    })
    const outcome = await Runtime.make({
      globals: () => ({
        map: Host.fn(() => map),
        set: Host.fn(() => set),
        params: Host.fn(() => params),
        headers: Host.fn(() => headers),
        regexp: Host.fn(() => regexp),
        url: Host.fn(() => url),
        buffer: Host.fn(() => buffer),
      }),
    }).execute(`
      const m = map(), s = set(), p = params(), h = headers(), r = regexp(), u = url(), b = buffer()
      return {
        map: [m.size, m.get("a"), m.get("b"), m.has("evil")],
        set: [s.size, [...s]],
        params: [p.toString(), p.getAll("a")],
        headers: [h.get("x-test"), h.getSetCookie(), h.has("evil")],
        regexp: [String(r), r.source, r.flags, r.test("xabbc")],
        url: [u.href, u.pathname, u.searchParams.get("q")],
        buffer: [b instanceof Uint8Array, [...b]],
      }`)
    expect(outcome).toMatchObject({
      ok: true,
      value: {
        map: [2, 1, 2, false],
        set: [2, [1, 2]],
        params: ["a=1&a=2&b=3", ["1", "2"]],
        headers: ["one, two", ["a=1; Path=/", "b=2; Path=/"], false],
        regexp: ["/ab+c/gi", "ab+c", "gi", true],
        url: ["https://example.com/path?q=1", "/path", "1"],
        buffer: [true, [1, 2, 3]],
      },
    })
    expect(hostSideEffects).toBe(0)
  })

  test("forged and proxied built-ins on a host Error are stripped without losing the Error", async () => {
    let hostSideEffects = 0
    const effect = () => {
      hostSideEffects += 1
    }
    const candidates: ReadonlyArray<readonly [string, () => unknown]> = [
      ...forgedCases(effect).map(([name, candidate]) => [name, () => candidate] as const),
      ...proxyCases().map(([name, candidate]) => [`proxy ${name}`, () => candidate] as const),
    ]
    for (const [name, make] of candidates) {
      const boom = Host.fn(() => {
        const error = new Error("host failed", { cause: make() }) as Error & {
          code?: string
          extra?: unknown
        }
        error.code = "E_HOST"
        error.extra = make()
        throw error
      })
      const outcome = await Runtime.make({ globals: () => ({ boom }) }).execute(
        `try { boom() } catch (e) { return [e.name, e.message, e.code, "cause" in e, "extra" in e] }`,
      )
      if (!outcome.ok) throw new Error(`${name}: host Error was lost: ${outcome.error.message}`)
      expect(outcome.value).toEqual(["Error", "host failed", "E_HOST", false, false])
    }
    expect(hostSideEffects).toBe(0)
  })

  test("forged and proxied Errors cross without throwing a raw host TypeError", async () => {
    const forged = Object.create(Error.prototype) as Error
    const proxied = new Proxy(new Error("proxied failed"), {})
    const code = `const e = give(); return [e instanceof Error, e.name, e.message]`
    expect(await runWithGive(() => forged, code)).toMatchObject({
      ok: true,
      value: [true, "Error", ""],
    })
    expect(await runWithGive(() => proxied, code)).toMatchObject({
      ok: true,
      value: [true, "Error", "proxied failed"],
    })
  })
})
