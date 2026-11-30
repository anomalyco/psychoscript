import { conversions } from "./callback.js"
import { ToPrimitiveSymbol } from "./model.js"
import { Builtin, Callable, DateObj, Obj, own, reads, type Slot, type Value } from "./objects.js"
import { isOpaque } from "./references.js"
import { Invoke } from "./signals.js"

/**
 * Conversion methods that only read and never call program code. A program getter makes one answer a Prefetch, and
 * an object that needs conversion makes it answer a Convert; either one sends the operation back to the prelude.
 * Identity is the guard, so replacing a method needs no invalidation and a restored realm needs no saved state.
 */
const pure = new WeakSet<Callable>()

export const markPure = (target: Obj, names: ReadonlyArray<string>): void => {
  for (const name of names) {
    const slot = own(target, name)
    if (slot !== undefined && "value" in slot && slot.value instanceof Callable) pure.add(slot.value)
  }
}

export const MISS: unique symbol = Symbol("miss")

/** Native activations the last `fastToPrimitive` made, for the VM to charge as fuel. */
export const natives = { n: 0 }

/**
 * ToPrimitive in TypeScript when every method it would call is a pure built-in found as a data property. Every check
 * is a plain read, so their order is free: the cheapest one that usually decides a miss goes first.
 */
export const fastToPrimitive = (value: Obj, hint: "default" | "number" | "string"): Value | typeof MISS => {
  natives.n = 0
  if (isOpaque(value)) return MISS
  const stringFirst = hint === "string" || (hint === "default" && value instanceof DateObj)
  // A class's own toString is the usual miss. Of the pure methods only Date's valueOf can answer without toString, so
  // outside a Date that miss is certain before valueOf is even looked up.
  const toString = conversionMethod(value, "toString")
  if (toString === MISS && (stringFirst || !(value instanceof DateObj))) return MISS
  if (slotOf(value, ToPrimitiveSymbol) !== undefined) return MISS
  const firstMethod = stringFirst ? toString : conversionMethod(value, "valueOf")
  if (firstMethod === MISS) return MISS
  const first = firstMethod === undefined ? value : callPure(value, firstMethod)
  if (first === MISS || !(first instanceof Obj)) return first
  const secondMethod = stringFirst ? conversionMethod(value, "valueOf") : toString
  if (secondMethod === MISS) return MISS
  const second = secondMethod === undefined ? value : callPure(value, secondMethod)
  if (second === MISS || !(second instanceof Obj)) return second
  // Let the prelude throw the TypeError at the operation's source location.
  return MISS
}

const conversionMethod = (value: Obj, name: string): Builtin | undefined | typeof MISS => {
  const slot = slotOf(value, name)
  if (slot === undefined) return undefined
  if (!("value" in slot)) return MISS
  const method = slot.value
  if (!(method instanceof Callable)) return undefined
  return method instanceof Builtin && pure.has(method) ? method : MISS
}

// `lookup` for keys that are never an array index or `length`, which every object keeps in `props`.
const slotOf = (value: Obj, key: string | symbol): Slot | undefined => {
  for (let current: Obj | null = value; current !== null; current = current.proto) {
    const slot = current.props.get(key)
    if (slot !== undefined) return slot
  }
  return undefined
}

// A primitive result, an Obj meaning "try the next method", or MISS for the prelude path.
const callPure = (value: Obj, method: Builtin): Value | typeof MISS => {
  const count = conversions.count
  const replay = conversions.replay
  const table = reads.table
  const list = reads.list
  conversions.replay = undefined
  reads.table = undefined
  reads.list = undefined
  try {
    conversions.count = 0
    natives.n++
    const result = method.invoke(value, [], undefined)
    if (!(result instanceof Invoke)) return isPlain(result) ? (result as Value) : MISS
    // Array.prototype.toString hands off to join. Follow that one hop, with the same purity guard.
    if (!(result.callable instanceof Builtin) || !pure.has(result.callable)) return MISS
    conversions.count = 0
    natives.n++
    const inner = result.callable.invoke(result.thisValue, result.args, undefined)
    return isPlain(inner) ? (inner as Value) : MISS
  } catch {
    // A borrowed built-in can throw on this receiver. The prelude repeats it and locates that error at the operation.
    return MISS
  } finally {
    conversions.count = count
    conversions.replay = replay
    reads.table = table
    reads.list = list
  }
}

// A primitive, or an Obj that is a value rather than a signal such as Convert or Prefetch.
const isPlain = (result: unknown): boolean => result === null || typeof result !== "object" || result instanceof Obj
