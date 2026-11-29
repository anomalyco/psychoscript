import { constants, type Method, methods } from "../runtime/native.js"
import { Obj, coerceToNumber, type NativeFast, NOT_FAST } from "../runtime/objects.js"
import { conversions, withPrimitives } from "../runtime/callback.js"
import type { Interpreter } from "../runtime/interpreter.js"

// Convert only the arguments a method consumes; like JS, extras are ignored
// (so built-ins work as callbacks receiving (element, index, array)).
// Each has a fast entry for number arguments, which need no conversions: the VM calls it with them in place.
const unary = (name: string, op: (a: number) => number): Method => [
  name,
  1,
  (_, args) => {
    const a = args[0]
    if (typeof a === "number") {
      conversions.count++
      return op(a)
    }
    return withPrimitives("number", [a], ([a]) => op(coerceToNumber(a)))
  },
  (_, a) => (typeof a === "number" ? op(a) : NOT_FAST),
]
const binary = (name: string, op: (a: number, b: number) => number): Method => [
  name,
  2,
  (_, args) => {
    const a = args[0]
    const b = args[1]
    if (typeof a === "number" && typeof b === "number") {
      conversions.count++
      return op(a, b)
    }
    return withPrimitives("number", [a, b], ([a, b]) => op(coerceToNumber(a), coerceToNumber(b)))
  },
  (_, a, b) => (typeof a === "number" && typeof b === "number" ? op(a, b) : NOT_FAST),
]
const variadic = (name: string, op: (...values: Array<number>) => number): Method => {
  const fast: NativeFast = (_, a, b, argc) => {
    if (argc === 0) return op()
    if (typeof a !== "number") return NOT_FAST
    if (argc === 1) return op(a)
    return typeof b === "number" ? op(a, b) : NOT_FAST
  }
  return [
    name,
    2,
    (_, args) => {
      if (args.every((value) => typeof value === "number")) {
        conversions.count++
        return op(...(args as Array<number>))
      }
      return withPrimitives("number", args, (values) => op(...values.map(coerceToNumber)))
    },
    fast,
  ]
}

// Math's methods need nothing from a runtime, so their bodies are made once and shared by every runtime's natives.
let shared: ReadonlyArray<Method> | undefined

const mathMethods = (): ReadonlyArray<Method> =>
  (shared ??= [
    ["random", 0, () => Math.random()],
    variadic("max", Math.max),
    variadic("min", Math.min),
    variadic("hypot", Math.hypot),
    unary("abs", Math.abs),
    unary("acos", Math.acos),
    unary("acosh", Math.acosh),
    unary("asin", Math.asin),
    unary("asinh", Math.asinh),
    unary("atan", Math.atan),
    binary("atan2", Math.atan2),
    unary("atanh", Math.atanh),
    unary("floor", Math.floor),
    unary("ceil", Math.ceil),
    unary("round", Math.round),
    unary("trunc", Math.trunc),
    unary("sign", Math.sign),
    unary("sqrt", Math.sqrt),
    unary("cbrt", Math.cbrt),
    binary("pow", Math.pow),
    unary("cos", Math.cos),
    unary("cosh", Math.cosh),
    unary("sin", Math.sin),
    unary("sinh", Math.sinh),
    unary("tan", Math.tan),
    unary("tanh", Math.tanh),
    unary("log", Math.log),
    unary("log2", Math.log2),
    unary("log10", Math.log10),
    unary("log1p", Math.log1p),
    unary("exp", Math.exp),
    unary("expm1", Math.expm1),
    unary("f16round", Math.f16round),
    unary("fround", Math.fround),
    unary("clz32", Math.clz32),
    binary("imul", Math.imul),
  ])

export const mathGlobal = <R>(ctx: Interpreter<R>) => {
  const builtins = ctx.builtins
  const math = new Obj(builtins.Object)
  constants(math, {
    PI: Math.PI,
    E: Math.E,
    LN2: Math.LN2,
    LN10: Math.LN10,
    LOG2E: Math.LOG2E,
    LOG10E: Math.LOG10E,
    SQRT2: Math.SQRT2,
    SQRT1_2: Math.SQRT1_2,
  })
  methods(builtins, math, mathMethods())
  return math
}
