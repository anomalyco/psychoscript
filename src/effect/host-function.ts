export * as Host from "./host-function.js"

import { Effect } from "effect"
import type { Json } from "../data.js"
import { fail, missing } from "../host-function.js"
import {
  type Call,
  type CallResult,
  DurableFn,
  type DurableCall,
  Fn,
  Getter,
  Namespace,
  type ObservedCall,
  type Snapshot,
  type Type,
} from "../runtime/contract.js"
import {
  type GetterOptions,
  makeFn,
  makeGetter,
  observeWork,
  type Options,
  type Properties,
} from "../runtime/host-describe.js"
import { HostFailure } from "../runtime/model.js"
import type { Services } from "./runtime.js"
import { adapt, work } from "./work.js"

// Host functions a program calls as globals. Arguments cross into the host as copies (`Date`, `Map`, `Set`,
// `Uint8Array`, `URL`, `Headers`, errors, plain data), and results cross back the same way; a function inside a
// result is callable too. A host function may return a value, a Promise, or an Effect, and an Effect's requirements
// join the runtime's environment. An Effect runs as `HostWork` with the services the run was started with.

export type { Call, CallResult, DurableCall, GetterOptions, ObservedCall, Options, Properties, Snapshot, Type }
export { DurableFn, fail, Fn, Getter, missing, Namespace }
export { functionMarker } from "../runtime/contract.js"
export { HostFailure as Failure }

type Requirements<A> = 0 extends 1 & A ? never : A extends Effect.Effect<infer _A, infer _E, infer R> ? R : never

/** A host function: `f` gets the program's arguments, as they crossed, and the call. */
export const fn = <
  F extends (args: ReadonlyArray<any>, call: Call) => unknown,
  const P extends Properties = {},
>(
  f: F,
  options: Options<P> = {} as Options<P>,
): Fn<Requirements<ReturnType<F>> | Services<P>> =>
  makeFn((args, call) => adapt(f(args, call)), options, options.source ?? f)

/**
 * A lazy property getter backed by a synchronous host function: `f` is called only when the program reads the
 * property, and may return a value, a Promise, or an Effect (which suspends the read until it settles).
 */
export const getter = <F extends (call: Call) => unknown>(
  f: F,
  options: GetterOptions = {},
): Getter<Requirements<ReturnType<F>>> => makeGetter(f, options, adapt)

/** A hook that runs before a call: `R` is the services it needs. */
type Before<R> = (call: ObservedCall) => Effect.Effect<void, unknown, R>

/** A hook that runs once a call has ended: `R` is the services it needs. */
type After<R> = (call: ObservedCall, result: CallResult) => Effect.Effect<void, never, R>

/**
 * Hooks around every call of an observed host function. A failing `before` stops the call. The two hooks may need
 * different services; `ObserveHooks<Audit>` gives both the same one.
 */
export type ObserveHooks<R1 = never, R2 = R1> = {
  readonly before?: Before<R1> | undefined
  readonly after?: After<R2> | undefined
}

/**
 * An observed host function: the services its hooks need join the ones it already had. A union is observed as a union
 * of what each kind observes. A plain JS function is lowered to a `Fn` first (see `observe`).
 */
export type Observed<T, R = never> =
  T extends Fn<infer R1>
    ? Fn<R1 | R>
    : T extends DurableFn<infer R1>
      ? DurableFn<R1 | R>
      : T extends Getter<infer R1>
        ? Getter<R1 | R>
        : T extends Namespace<infer R1>
          ? Namespace<R1 | R>
          : T extends (...args: any) => any
            ? Fn<R>
            : never

/** What `observe` accepts: a host function, a durable function, a getter, a namespace, or a plain JS function. */
export type Observable = Fn<any> | DurableFn<any> | Getter<any> | Namespace<any> | ((...args: Array<any>) => unknown)

/**
 * Wraps a host function so `before` runs before each call and `after` sees how it ended, once. Observe-only: the
 * arguments, the result and every option stay the function's own. `Host.observe(fn, {})` is `fn` itself.
 *
 * A durable function's `before` runs once, before `start`, and never on a resume; `after` runs when `wait` ends, or
 * when `cancel` ends a call `wait` did not report. A namespace's calls carry their resolved path, and function
 * members of properties are observed too, each key appended to the path. A plain JS function is lowered as a plain
 * host global is: `sync`, taking functions, with its own name and length.
 */
export const observe = <T extends Observable, R1 = never, R2 = never>(
  value: T,
  hooks: ObserveHooks<R1, R2>,
): Observed<T, R1 | R2> => {
  const before = hooks.before
  const after = hooks.after
  return observeWork<ObservedCall>(
    value,
    {
      before: before === undefined ? undefined : (call) => work(Effect.suspend(() => before(call))),
      after:
        after === undefined
          ? undefined
          : (call, result) => work(Effect.uninterruptible(Effect.suspend(() => after(call, result)))),
    },
    { withContext: true, adapt },
  ) as Observed<T, R1 | R2>
}

/**
 * A host function whose work keeps running across a suspend. `start` begins it and gives JSON data, kept in a saved
 * run; `wait(data)` runs right after, and again after a resume, for the result. `cancel(data)` runs only when the run
 * is interrupted, or ends with the work still running. The program always gets a promise.
 */
export const durableFn = <Data extends Json, R = never, const P extends Properties = {}>(options: {
  readonly start: (args: ReadonlyArray<any>, call: Call) => Effect.Effect<Data, unknown, R>
  readonly wait: (data: Data, call: DurableCall) => Effect.Effect<unknown, unknown, R>
  readonly cancel: (data: Data, call: DurableCall) => Effect.Effect<void, unknown, R>
  readonly properties?: P | undefined
}): DurableFn<R | Services<P>> =>
  new DurableFn<R | Services<P>>(
    (args, call) => work(Effect.suspend(() => options.start(args, call))),
    (data, call) => work(Effect.suspend(() => options.wait(data as Data, call))),
    (data, call) => work(Effect.suspend(() => options.cancel(data as Data, call))),
    options.properties,
  )

/**
 * A lazy object of host functions, for catalogs too large to build as objects. `keys(path)` lists the names under a
 * path, for `Object.keys` and `for...in`; `resolve(path)` gives the function a call reaches, or a failure (see
 * `missing`) the call throws. Any path can be read, so `ns.a.b` is a path whether or not anything is there.
 */
export const namespace = <R = never>(options: {
  readonly keys: (path: ReadonlyArray<string>) => ReadonlyArray<string>
  readonly resolve: (path: ReadonlyArray<string>) => Fn<R> | DurableFn<R> | HostFailure
}): Namespace<R> => new Namespace(options.keys, options.resolve)
