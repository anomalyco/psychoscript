import {
  type Call,
  type CallResult,
  DurableFn,
  type DurableCall,
  Fn,
  Getter,
  type HostWork,
  Namespace,
  type ObservedCall,
  promiseWork,
  type Snapshot,
} from "./contract.js"
import { HostFailure } from "./model.js"

export type Properties = Readonly<Record<string, unknown>>

export type Options<P extends Properties = Properties> =
  | {
      readonly type?: "sync" | "sync-thenable"
      readonly idempotent?: false
      readonly snapshot?: Snapshot | undefined
      /**
       * The function whose `name` and `length` the program sees. By default the one given to `fn`, so a wrapper can
       * keep the name and length of the function it stands for.
       */
      readonly source?: Function
      /**
       * Lets a program call the function with `new`, as it would a class. `new` calls it the same way a plain call
       * does, and the program gets what it returns.
       */
      readonly constructible?: boolean
      /**
       * Lets the program pass back a function that was inside a result, on its own or inside an argument: it arrives
       * as the host function itself, and the run can't be suspended until the call completes. Without it, such a
       * function is treated like any other function in an argument (see `Runtime.Translate`).
       */
      readonly takesFunctions?: boolean
      /**
       * Own properties attached to the function in the program (methods, nested objects, constants), so one global or
       * returned value can be both callable and carry members (`agent(prompt)` and `agent.start(options)`).
       */
      readonly properties?: P | undefined
    }
  | {
      readonly type: "async"
      /**
       * Safe to run twice: a suspend aborts a call in progress, and the resumed run calls it again with the same key.
       * Without it, a suspend fails while a call is in progress. A predicate decides per call, from the arguments as
       * they crossed to the host; it is called once, when the call is queued, and the saved call keeps its answer. It
       * must be synchronous, fast and pure, and must not mutate the arguments: they are the call's own.
       */
      readonly idempotent?: boolean | ((args: ReadonlyArray<unknown>) => boolean)
      readonly snapshot?: Snapshot | undefined
      readonly constructible?: boolean
      readonly takesFunctions?: boolean
      readonly source?: Function
      readonly properties?: P | undefined
    }

export type GetterOptions = {
  /** Whether the property is enumerable on the object. Defaults to `true`. */
  readonly enumerable?: boolean
  readonly snapshot?: Snapshot | undefined
}

export const makeFn = <R = never>(
  run: (args: ReadonlyArray<unknown>, call: Call) => unknown,
  options: Options = {},
  source: Function | undefined = options.source,
): Fn<R> =>
  new Fn(
    run,
    options.type ?? "sync",
    options.type === "async"
      ? typeof options.idempotent === "function"
        ? options.idempotent
        : options.idempotent === true
      : false,
    options.snapshot,
    options.constructible === true,
    options.takesFunctions === true,
    source,
    options.properties,
  )

export const makeGetter = <R = never>(
  f: (call: Call) => unknown,
  options: GetterOptions = {},
  adapt?: (value: unknown) => unknown,
): Getter<R> => {
  const run = (_args: ReadonlyArray<unknown>, call: Call) => {
    const result = f(call)
    const next = result instanceof Promise ? promiseWork(result) : result
    return adapt === undefined ? next : adapt(next)
  }
  return new Getter(makeFn(run, { snapshot: options.snapshot }, f), options.enumerable ?? true)
}

export type DescribeTarget = {
  readonly fn: (fn: Fn<any>, path: ReadonlyArray<string>) => (args: ReadonlyArray<unknown>, call: Call) => unknown
  readonly durable: (
    fn: DurableFn<any>,
    path: ReadonlyArray<string>,
  ) => {
    readonly start: (args: ReadonlyArray<unknown>, call: Call) => unknown
    readonly wait: (data: unknown, call: DurableCall) => unknown
    readonly cancel: (data: unknown, call: DurableCall) => unknown
  }
  readonly adapt?: ((value: unknown) => unknown) | undefined
}

export const observeValue = (
  value: unknown,
  target: DescribeTarget,
  path: ReadonlyArray<string> = [],
  seen: Set<object> = new Set(),
): unknown => {
  if (value instanceof Fn) return observeFn(value, target, path, seen)
  if (value instanceof DurableFn) return observeDurable(value, target, path, seen)
  if (value instanceof Getter) return observeGetter(value, target, path, seen)
  if (value instanceof Namespace) return observeNamespace(value, target, path, seen)
  if (typeof value === "function") return observeFn(lower(value, target.adapt), target, path, seen)
  return value
}

const observeGetter = (
  getter: Getter<any>,
  target: DescribeTarget,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): Getter => new Getter(observeFn(getter.fn, target, path, seen), getter.enumerable)

const observeFn = (fn: Fn<any>, target: DescribeTarget, path: ReadonlyArray<string>, seen: Set<object>): Fn =>
  new Fn(
    target.fn(fn, path),
    fn.type,
    fn.idempotent,
    fn.snapshot,
    fn.constructible,
    fn.takesFunctions,
    fn.source ?? fn.run,
    observeProperties(fn.properties, target, path, seen),
  ) as Fn

const observeDurable = (
  fn: DurableFn<any>,
  target: DescribeTarget,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): DurableFn => {
  const parts = target.durable(fn, path)
  return new DurableFn(parts.start, parts.wait, parts.cancel, observeProperties(fn.properties, target, path, seen))
}

export const observeNamespace = (
  ns: Namespace<any>,
  target: DescribeTarget,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): Namespace =>
  new Namespace(
    (at) => ns.keys(at),
    (at) => {
      const found = ns.resolve(at)
      if (found instanceof HostFailure) return found
      return observeValue(found, target, [...path, ...at], seen) as Fn | DurableFn
    },
  )

// Observes the function-valued members of a properties object, keeping every key in its order. A value with nothing
// to observe is kept as it is.
export const observeProperties = (
  properties: Readonly<Record<string, unknown>> | undefined,
  target: DescribeTarget,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): Readonly<Record<string, unknown>> | undefined =>
  properties === undefined
    ? undefined
    : (observeMembers(properties, target, path, seen) as Readonly<Record<string, unknown>>)

const observeMembers = (
  members: object,
  target: DescribeTarget,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): object => {
  if (seen.has(members)) return members
  seen.add(members)
  let changed = false
  const out: Record<string, unknown> = {}
  for (const [key, member] of Object.entries(members)) {
    const next = observeMember(member, target, [...path, key], seen)
    if (next !== member) changed = true
    out[key] = next
  }
  seen.delete(members)
  return changed ? out : members
}

const observeMember = (
  value: unknown,
  target: DescribeTarget,
  path: ReadonlyArray<string>,
  seen: Set<object>,
): unknown => {
  if (
    value instanceof Fn ||
    value instanceof DurableFn ||
    value instanceof Getter ||
    value instanceof Namespace ||
    typeof value === "function"
  ) {
    return observeValue(value, target, path, seen)
  }
  if (isPlainObject(value)) return observeMembers(value, target, path, seen)
  return value
}

const isPlainObject = (value: unknown): value is object => {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return false
  const prototype = Object.getPrototypeOf(value)
  return prototype === Object.prototype || prototype === null
}

// A plain JS function as psychoscript lowers a plain function global (see `runtime/extensions.ts`): `sync`, taking
// functions, with its own name and length, and its own enumerable properties.
const lower = (value: Function, adapt?: (value: unknown) => unknown): Fn => {
  const entries = Object.entries(value)
  const run =
    adapt === undefined
      ? (args: ReadonlyArray<unknown>) => value(...args)
      : (args: ReadonlyArray<unknown>) => adapt(value(...args))
  return makeFn(
    run,
    {
      takesFunctions: true,
      ...(entries.length > 0 ? { properties: Object.fromEntries(entries) } : {}),
    },
    value,
  )
}

export type WorkHooks<C = ObservedCall> = {
  readonly before?: ((call: C) => void | Promise<void> | HostWork) | undefined
  readonly after?: ((call: C, result: CallResult) => void | Promise<void> | HostWork) | undefined
}

export type WorkObserveOptions = {
  readonly withContext?: boolean
  readonly adapt?: ((value: unknown) => unknown) | undefined
}

type WorkObserver = <C extends { readonly args: ReadonlyArray<unknown> }>(
  value: unknown,
  hooks: WorkHooks<C>,
  options?: WorkObserveOptions,
) => unknown

let workObserver: WorkObserver | undefined

export const setWorkObserver = (observer: WorkObserver): void => {
  workObserver = observer
}

export const observeWork: WorkObserver = (value, hooks, options) => workObserver!(value, hooks, options)
