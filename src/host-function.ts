export * as Host from "./host-function.js"

import type { Json } from "./data.js"
import {
  type Call as RunCall,
  type CallResult,
  DurableFn,
  type DurableCall as RunDurableCall,
  type ObservedCall as RunObservedCall,
  Fn,
  Getter,
  HostDefect,
  HostWork,
  Interrupted,
  Namespace,
  type Settled,
  type Snapshot,
  type Type,
} from "./runtime/contract.js"
import {
  type GetterOptions,
  makeFn,
  makeGetter,
  observeValue,
  type Options,
  type Properties,
  setWorkObserver,
  type WorkHooks,
  type WorkObserveOptions,
} from "./runtime/host-describe.js"
import { HostFailure } from "./runtime/model.js"

// Host functions a program calls as globals. Arguments cross into the host as copies (`Date`, `Map`, `Set`,
// `Uint8Array`, `URL`, `Headers`, errors, plain data), and results cross back the same way; a function inside a
// result is callable too. A host function returns a value or a Promise, or throws.

/** What every call of a host function gets. */
export type Call = Omit<RunCall, "context">

/** What every call of a durable function gets: also the arguments it was called with, as they crossed. */
export type DurableCall = Omit<RunDurableCall, "context">

/** A call an observed host function makes, with its arguments and where it was called from. */
export type ObservedCall = Call & {
  readonly args: ReadonlyArray<unknown>
  /** `[]` for a direct call, a namespace's resolved path, or a property's key and those below it. */
  readonly path: ReadonlyArray<string>
}

export type { CallResult, GetterOptions, Options, Properties, Snapshot, Type }
export { DurableFn, Fn, Getter, Namespace }
export { functionMarker } from "./runtime/contract.js"
export { HostFailure as Failure }

/** A host function: `f` gets the program's arguments, as they crossed, and the call, and returns a value or a Promise. */
export const fn = (f: (args: ReadonlyArray<any>, call: Call) => unknown, options: Options = {}): Fn =>
  makeFn(f as (args: ReadonlyArray<unknown>, call: RunCall) => unknown, options)

/**
 * A lazy property getter backed by a synchronous host function: `f` is called only when the program reads the
 * property, and may return a value or a Promise (which suspends the read until it settles).
 */
export const getter = (f: (call: Call) => unknown, options: GetterOptions = {}): Getter =>
  makeGetter(f as (call: RunCall) => unknown, options)

/** Hooks around every call of an observed host function. A failing `before` stops the call. */
export type ObserveHooks = {
  readonly before?: ((call: ObservedCall) => void | Promise<void>) | undefined
  readonly after?: ((call: ObservedCall, result: CallResult) => void | Promise<void>) | undefined
}

/** What `observe` accepts: a host function, a durable function, a getter, a namespace, or a plain JS function. */
export type Observable = Fn | DurableFn | Getter | Namespace | ((...args: Array<any>) => unknown)

/**
 * An observed host function: observing keeps the function's kind. A union is observed as a union of what each kind
 * observes, and a plain JS function, lowered to a `Fn` (see `observe`), is observed as one.
 */
export type Observed<T> =
  T extends Fn<any>
    ? Fn
    : T extends DurableFn<any>
      ? DurableFn
      : T extends Getter<any>
        ? Getter
        : T extends Namespace<any>
          ? Namespace
          : T extends (...args: any) => any
            ? Fn
            : never

/**
 * Wraps a host function so `before` runs before each call and `after` sees how it ended, once. Observe-only: the
 * arguments, the result and every option stay the function's own. `Host.observe(fn, {})` is `fn` itself.
 *
 * A durable function's `before` runs once, before `start`, and never on a resume; `after` runs when `wait` ends, or
 * when `cancel` ends a call `wait` did not report. A namespace's calls carry their resolved path, and function
 * members of properties are observed too, each key appended to the path. A plain JS function is lowered as a plain
 * host global is: `sync`, taking functions, with its own name and length.
 */
export const observe = <T extends Observable>(value: T, hooks: ObserveHooks): Observed<T> =>
  observeCore(value, hooks) as Observed<T>

type RawPhase = (args: ReadonlyArray<unknown>, call: RunCall) => unknown
type RawDurablePhase = (data: unknown, call: RunDurableCall) => unknown

type CallShape = { readonly args: ReadonlyArray<unknown> }

const observeCore = <C extends CallShape>(value: unknown, hooks: WorkHooks<C>, options?: WorkObserveOptions): unknown => {
  if (hooks.before === undefined && hooks.after === undefined) return value
  const withContext = options?.withContext === true
  return observeValue(value, {
    fn: (target, path) => (args, call) =>
      observedRun(target.type, observedCall<C>(call, args, path, withContext), call, target.run, hooks),
    durable: (target, path) => ({
      start: (args, call) => startRun(args, call, target.start, hooks, path, withContext),
      wait: (data, call) => waitRun(data, call, target.wait, hooks, path, withContext),
      cancel: (data, call) => cancelRun(data, call, target.cancel, hooks, path, withContext),
    }),
    adapt: options?.adapt,
  })
}

const observedCall = <C>(
  call: RunCall,
  args: ReadonlyArray<unknown>,
  path: ReadonlyArray<string>,
  withContext: boolean,
): C => {
  const base = {
    key: call.key,
    args,
    path,
    suspending: call.suspending,
    get signal() {
      return call.signal
    },
  }
  if (withContext) {
    Object.defineProperty(base, "context", { value: call.context, enumerable: true, writable: true, configurable: true })
  }
  return base as unknown as C
}

// The object a durable call's `before` saw in `start`, kept on the driver by call id so a rebuilt wrapper (a round
// trip, a namespace lookup) still gives `after` the same one. A run resumed into a fresh runtime has no `start`, so
// `wait` or `cancel` builds a fresh object there: identity cannot hold across a resume.
const durableObserved = <C>(call: RunDurableCall, path: ReadonlyArray<string>, withContext: boolean): C => {
  const seen = call.observed?.get()
  if (seen !== undefined) return seen as unknown as C
  const observed = observedCall<C>(call, call.args, path, withContext)
  // The Promise API's call has no `context`; the driver keeps whatever shape this API's hooks are given.
  call.observed?.set(observed as unknown as RunObservedCall)
  return observed
}

// Starts one layer (`HostWork`, `Promise`, or immediate value) and returns a stop handle while pending. Calling the
// handle returns `true` when a `HostWork` is finishing its own cleanup and will call `onSettled` itself.
const startStep = (
  context: unknown,
  value: unknown,
  onSettled: (settled: Settled) => void,
): (() => boolean) | undefined => {
  if (value instanceof HostWork) {
    let done = false
    let stop: (() => void) | void
    try {
      stop = value.start(context, (settled) => {
        if (done) return
        done = true
        onSettled(settled)
      })
    } catch (error) {
      if (!done) {
        done = true
        onSettled({ ok: false, error })
      }
      return undefined
    }
    if (done) return undefined
    return () => {
      if (done) return true
      if (typeof stop === "function") {
        try {
          stop()
        } catch {
          // A hand-built work's stop that throws never calls `done`: settle now, once, as the stop would have.
          done = true
          return false
        }
      }
      return true
    }
  }
  if (value instanceof Promise) {
    value.then(
      (resolved) => onSettled({ ok: true, value: resolved }),
      (error) => onSettled({ ok: false, error }),
    )
    return () => false
  }
  onSettled({ ok: true, value })
  return undefined
}

// One call: `before`, the function, and `after` when it really ends. A sync function with sync hooks stays synchronous;
// anything else leaves the program a value, a pending promise, or work to block on.
const observedRun = <C extends CallShape>(
  type: Type,
  observed: C,
  call: RunCall,
  raw: (args: ReadonlyArray<unknown>, call: RunCall) => unknown,
  hooks: WorkHooks<C>,
): unknown => {
  const kind = type === "async" ? "async" : "sync"
  const early = hooks.before?.(observed)
  if (isPending(early)) return gated(kind, early, observed, call, raw, hooks)
  let value: unknown
  try {
    value = raw(observed.args, call)
  } catch (error) {
    return failureAfter(error, observed, call, hooks)
  }
  if (kind === "async") return pending(value, observed, call, hooks)
  // A sync call that gave a Promise is still pending: the program gets a promise at once, and `after` waits for it.
  if (value instanceof Promise) return announce(pending(value, observed, call, hooks))
  // A HostWork blocks through its first layer; if that gives another pending value, the program gets a promise for it.
  if (value instanceof HostWork) return pending(value, observed, call, hooks, false)
  return successAfter(value, observed, call, hooks)
}

// A hook result: void is done, a Promise or HostWork is waited for.
const successAfter = <C>(value: unknown, observed: C, call: RunCall, hooks: WorkHooks<C>): unknown => {
  const ended = runAfter(observed, call, hooks, { status: "success", value })
  return isPending(ended) ? waited(ended, { ok: true, value }) : value
}

const failureAfter = <C>(error: unknown, observed: C, call: RunCall, hooks: WorkHooks<C>): unknown => {
  const ended = runAfter(observed, call, hooks, { status: "failure", error })
  if (isPending(ended)) return waited(ended, { ok: false, error })
  throw error
}

// A work that settles with what `before` gave, then runs the call through the same watcher a sync result uses.
const gated = <C extends CallShape>(
  type: "sync" | "async",
  before: Promise<void> | HostWork,
  observed: C,
  call: RunCall,
  raw: (args: ReadonlyArray<unknown>, call: RunCall) => unknown,
  hooks: WorkHooks<C>,
): HostWork =>
  new HostWork((context, done) => {
    let stopped = false
    let ended = false
    let stopStep: (() => boolean) | undefined

    const finish = (settled: Settled): void => {
      if (ended) return
      ended = true
      done(settled)
    }

    const settle = (value: unknown): void => {
      if (ended) return
      let advanced = false
      const stop = startStep(context, pending(value, observed, call, hooks, type === "async"), (settled) => {
        advanced = true
        stopStep = undefined
        finish(settled)
      })
      if (!advanced && !ended) stopStep = stop
    }

    let advanced = false
    const stop = startStep(context, before, (settled) => {
      advanced = true
      stopStep = undefined
      if (ended) return
      if (stopped) return finish({ ok: false, error: new Interrupted() })
      // A failing `before` stops the call, and `after` does not run.
      if (!settled.ok) return finish(settled)
      let value: unknown
      try {
        value = raw(observed.args, call)
      } catch (error) {
        return settle(rejected(error))
      }
      // A sync call that gave a Promise is still pending: the program gets a promise at once, and `after` waits for it.
      if (type === "sync" && value instanceof Promise) {
        ended = true
        return done({ ok: true, value: pending(value, observed, call, hooks) })
      }
      settle(value)
    })
    if (!advanced && !ended) stopStep = stop

    return () => {
      if (ended) return
      stopped = true
      if (stopStep !== undefined && stopStep()) return
      finish({ ok: false, error: new Interrupted() })
    }
  })

// What a sync call leaves pending the program's promise: a work that waits for the end and fires `after` there.
const pending = <C>(
  value: unknown,
  observed: C,
  call: Call,
  hooks: WorkHooks<C>,
  deep = true,
): HostWork => {
  // The driver starts this work a step later, and a Promise that rejects in between would be unhandled: this marks it
  // observed without changing what the watcher sees.
  if (value instanceof Promise) value.catch(() => {})
  return new HostWork((context, done) => {
    let stopped = false
    let ended = false
    let stopStep: (() => boolean) | undefined
    let stopAfter: (() => void) | undefined

    const finish = (settled: Settled): void => {
      if (ended) return
      ended = true
      const final: Settled = stopped ? { ok: false, error: new Interrupted() } : settled
      stopAfter = completeAfter(context, observed, call, hooks, final, done)
    }

    const settle = (next: unknown): void => {
      if (ended) return
      let advanced = false
      const stop = startStep(context, next, (settled) => {
        advanced = true
        stopStep = undefined
        if (ended) return
        if (stopped) return finish(settled)
        if (settled.ok && isPending(settled.value)) {
          if (deep) return settle(settled.value)
          ended = true
          return done({ ok: true, value: pending(settled.value, observed, call, hooks) })
        }
        finish(settled)
      })
      if (!advanced && !ended) stopStep = stop
    }

    settle(value)

    return () => {
      if (ended) return stopAfter?.()
      stopped = true
      if (stopStep !== undefined && stopStep()) return
      finish({ ok: false, error: new Interrupted() })
    }
  })
}

// A work the program blocks on just long enough to be handed a promise for `value`.
const announce = (value: HostWork): HostWork => new HostWork((_, done) => void done({ ok: true, value }))

// A work that settles with a failure, so a caught throw takes the same path as a result.
const rejected = (error: unknown): HostWork => new HostWork((_, done) => void done({ ok: false, error }))

// Waits for an async hook (`Promise` or `HostWork`) before settling with `final`.
const waitHook = (
  context: unknown,
  wait: Promise<unknown> | HostWork,
  final: Settled,
  done: (settled: Settled) => void,
): (() => void) | undefined => {
  let finished = false
  let stopped = false
  const settle = (result: Settled) => {
    if (finished) return
    finished = true
    done(result)
  }
  const stop = startStep(context, wait, (hook) =>
    settle(!hook.ok ? hook : stopped ? { ok: false, error: new Interrupted() } : final),
  )
  if (finished || stop === undefined) return undefined
  return () => {
    if (finished) return
    stopped = true
    if (!stop()) settle({ ok: false, error: new Interrupted() })
  }
}

// A work that waits for an async hook, then settles with the call's result.
const waited = (wait: Promise<unknown> | HostWork, settled: Settled): HostWork =>
  new HostWork((context, done) => waitHook(context, wait, settled, done))

const runAfter = <C>(
  observed: C,
  call: Call,
  hooks: WorkHooks<C>,
  result: CallResult,
): void | Promise<void> | HostWork => {
  // `after` never runs while the run is suspending: the call is detached, not ended.
  if (hooks.after === undefined || call.suspending()) return
  return hooks.after(observed, result)
}

// Runs `after` and gives `done` its result, unless the run stops first: a Promise hook still running is given up on,
// while a HostWork hook finishes its cleanup first.
const completeAfter = <C>(
  context: unknown,
  observed: C,
  call: Call,
  hooks: WorkHooks<C>,
  final: Settled,
  done: (settled: Settled) => void,
  result: CallResult = outcome(final),
): (() => void) | undefined => {
  let endedHook: void | Promise<void> | HostWork
  try {
    endedHook = runAfter(observed, call, hooks, result)
  } catch (error) {
    done({ ok: false, error })
    return
  }
  if (!isPending(endedHook)) {
    done(final)
    return
  }
  return waitHook(context, endedHook, final, done)
}

// One durable phase as work: wait for `before` if there is one, run the phase, settle what it gave through its
// pending layers, then give how it ended to `report` (`undefined` means this end is not reported) before settling
// with it. A failing or unfinished `before` ends the call as it is, with no `after` and without running the phase.
const phase = <C>(
  observed: C,
  call: Call,
  hooks: WorkHooks<C>,
  before: void | Promise<void> | HostWork,
  run: () => unknown,
  report: (settled: Settled) => CallResult | undefined,
  mark?: () => void,
): HostWork =>
  new HostWork((context, done) => {
    let stopped = false
    let ended = false
    // Whether `before` finished and the phase started: a stop before then is not the phase's end, so it reports
    // nothing. `wait` and `cancel` have no `before` and begin at once.
    let began = false
    let stopStep: (() => boolean) | undefined
    let stopAfter: (() => void) | undefined

    const close = (settled: Settled): void => {
      if (ended) return
      ended = true
      const final: Settled = stopped ? { ok: false, error: new Interrupted() } : settled
      const shown = began ? report(final) : undefined
      if (shown === undefined) return done(final)
      mark?.()
      stopAfter = completeAfter(context, observed, call, hooks, final, done, shown)
    }

    const settle = (next: unknown): void => {
      if (ended) return
      let advanced = false
      const stop = startStep(context, next, (settled) => {
        advanced = true
        stopStep = undefined
        if (ended) return
        if (!stopped && settled.ok && isPending(settled.value)) return settle(settled.value)
        close(settled)
      })
      if (!advanced && !ended) stopStep = stop
    }

    const begin = (): void => {
      began = true
      let value: unknown
      try {
        value = run()
      } catch (error) {
        return close({ ok: false, error })
      }
      settle(value)
    }

    if (isPending(before)) {
      let advanced = false
      const stop = startStep(context, before, (settled) => {
        advanced = true
        stopStep = undefined
        if (ended) return
        if (stopped) return close({ ok: false, error: new Interrupted() })
        // A failing `before` stops the call: no phase, no data, no after.
        if (!settled.ok) {
          ended = true
          return done(settled)
        }
        begin()
      })
      if (!advanced && !ended) stopStep = stop
    } else begin()

    return () => {
      if (ended) return stopAfter?.()
      stopped = true
      if (stopStep !== undefined && stopStep()) return
      close({ ok: false, error: new Interrupted() })
    }
  })

// A durable `start`: `before` once, then the raw start. A failing start reports `after(failure)`.
const startRun = <C>(
  args: ReadonlyArray<unknown>,
  call: RunCall,
  run: RawPhase,
  hooks: WorkHooks<C>,
  path: ReadonlyArray<string>,
  withContext: boolean,
): unknown => {
  const observed = observedCall<C>(call, args, path, withContext)
  call.observed?.set(observed as unknown as RunObservedCall)
  return phase(
    observed,
    call,
    hooks,
    hooks.before?.(observed),
    () => run(args, call),
    // A success ends the call in `wait`, which reports it; a suspend detaches the start, so it reports nothing.
    (settled) => (settled.ok || call.suspending() ? undefined : outcome(settled)),
  )
}

// A durable `wait`: its end is the call's end, unless the run is suspending, which detaches it. The driver's call
// records the report, so a wrapper rebuilt by a round trip or a namespace lookup still knows.
const waitRun = <C>(
  data: unknown,
  call: RunDurableCall,
  run: RawDurablePhase,
  hooks: WorkHooks<C>,
  path: ReadonlyArray<string>,
  withContext: boolean,
): unknown => {
  const observed = durableObserved<C>(call, path, withContext)
  return phase(
    observed,
    call,
    hooks,
    undefined,
    () => run(data, call),
    (settled) => (call.suspending() ? undefined : outcome(settled)),
    // Only an `after` needs to know `wait` reported, so a call without one records nothing.
    hooks.after === undefined ? undefined : () => call.reported.set(),
  )
}

// A durable `cancel`: it always runs on a real abort, and reports `interrupted` only for a call `wait` did not
// report.
const cancelRun = <C>(
  data: unknown,
  call: RunDurableCall,
  run: RawDurablePhase,
  hooks: WorkHooks<C>,
  path: ReadonlyArray<string>,
  withContext: boolean,
): unknown => {
  const observed = durableObserved<C>(call, path, withContext)
  return phase(
    observed,
    call,
    hooks,
    undefined,
    () => run(data, call),
    () => (hooks.after === undefined || call.reported.get() ? undefined : { status: "interrupted" }),
    hooks.after === undefined ? undefined : () => call.reported.set(),
  )
}

const isPending = (value: unknown): value is Promise<unknown> | HostWork =>
  value instanceof Promise || value instanceof HostWork

const outcome = (settled: Settled): CallResult =>
  settled.ok
    ? { status: "success", value: settled.value }
    : settled.error instanceof Interrupted
      ? { status: "interrupted" }
      : settled.error instanceof HostDefect
        ? { status: "failure", error: settled.error.error }
        : { status: "failure", error: settled.error }

setWorkObserver(observeCore)

/**
 * A host function whose work keeps running across a suspend. `start` begins it and gives JSON data, kept in a saved
 * run; `wait(data)` runs right after, and again after a resume, for the result. `cancel(data)` runs only when the run
 * is aborted, or ends with the work still running. The program always gets a promise.
 */
export const durableFn = <Data extends Json>(options: {
  readonly start: (args: ReadonlyArray<any>, call: Call) => Data | Promise<Data>
  readonly wait: (data: Data, call: DurableCall) => unknown
  readonly cancel: (data: Data, call: DurableCall) => void | Promise<void>
  readonly properties?: Readonly<Record<string, unknown>> | undefined
}): DurableFn =>
  new DurableFn(
    (args, call) => options.start(args, call),
    (data, call) => options.wait(data as Data, call),
    (data, call) => options.cancel(data as Data, call),
    options.properties,
  )

/**
 * A lazy object of host functions, for catalogs too large to build as objects. `keys(path)` lists the names under a
 * path, for `Object.keys` and `for...in`; `resolve(path)` gives the function a call reaches, or a failure (see
 * `missing`) the call throws. Any path can be read, so `ns.a.b` is a path whether or not anything is there.
 */
export const namespace = (options: {
  readonly keys: (path: ReadonlyArray<string>) => ReadonlyArray<string>
  readonly resolve: (path: ReadonlyArray<string>) => Fn | DurableFn | HostFailure
}): Namespace => new Namespace(options.keys, options.resolve)

/** A failure with its own diagnostic `kind` and `suggestions`, to throw from a host function. */
export const fail = (kind: string, message: string, suggestions?: ReadonlyArray<string>): HostFailure =>
  new HostFailure(kind, message, suggestions)

/** What `resolve` gives for a path with no function: calling it throws this failure. */
export const missing = (message: string, suggestions?: ReadonlyArray<string>, kind = "ExecutionFailure"): HostFailure =>
  new HostFailure(kind, message, suggestions)
