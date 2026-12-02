import { checkArrayLength, MAX_ARRAY_LENGTH } from "../runtime/limits.js"
import {
  constructor,
  iteratorMethods,
  methods,
  prototypeFrom,
  receiver,
  requiresNew,
} from "../runtime/native.js"
import { IteratorSymbol, rangeError, typeError } from "../runtime/model.js"
import {
  ArrayBufferObj,
  coerceToInteger,
  coerceToString,
  DataViewObj,
  define,
  defineAccessor,
  frozen,
  get,
  hidden,
  type HostTypedArray,
  hostKind,
  Native,
  type NativeResult,
  Obj,
  coerceToNumber,
  toElement,
  typedArray,
  typedArrayNames,
  type TypedArrayKind,
  TypedArrayObj,
  type Value,
} from "../runtime/objects.js"
import { describeValue } from "../runtime/references.js"
import { Invoke } from "../runtime/signals.js"
import { requireCallback, withPrimitives, withReads } from "../runtime/callback.js"
import type { Interpreter } from "../runtime/interpreter.js"
import { sortArray } from "./array.js"
import { toBigInt } from "./number.js"

const MAX_INDEX = 2 ** 53 - 1

/** ToNumber on each value, in order, after ToPrimitive (which may call program code; see `withPrimitives`). */
const numbers = (values: Array<Value>, body: (numbers: Array<number>) => ReturnType<typeof withPrimitives>) =>
  withPrimitives("number", values, (primitives) => body(primitives.map(coerceToNumber)), true)

/** ToIntegerOrInfinity on a number. */
const integer = (value: number): number => (Number.isNaN(value) ? 0 : Math.trunc(value) + 0)

/** ToIndex on a number: a RangeError for a negative or unsafe one. */
const toIndex = (value: number, what: string): number => {
  const index = integer(value)
  if (index < 0 || index > MAX_INDEX) throw rangeError(`Invalid ${what}: ${String(value)}`)
  return index
}

/** A relative index (`slice`) clamped to `[0, length]`; `undefined` stands for `fallback`. */
const relative = (raw: Value, value: number, length: number, fallback: number): number => {
  if (raw === undefined) return fallback
  const index = integer(value)
  return index < 0 ? Math.max(length + index, 0) : Math.min(index, length)
}

// InitializeTypedArrayFromArrayBuffer: a view that shares the buffer's memory.
const viewOf = (kind: TypedArrayKind, buffer: ArrayBufferObj, args: Array<Value>, proto: Obj) =>
  numbers([args[1]], ([rawOffset]) => {
    const size = hostKind(kind).BYTES_PER_ELEMENT
    const offset = toIndex(rawOffset!, "typed array offset")
    if (offset % size !== 0) throw rangeError(`start offset of ${kind} should be a multiple of ${size}`)
    return numbers([args[2]], ([rawLength]) => {
      const length = args[2] === undefined ? undefined : toIndex(rawLength!, "typed array length")
      const available = buffer.data.byteLength
      if (length === undefined && available % size !== 0) {
        throw rangeError(`byte length of ${kind} should be a multiple of ${size}`)
      }
      if (length === undefined && offset > available) {
        throw rangeError(`Start offset ${offset} is outside the bounds of the buffer`)
      }
      const count = length ?? (available - offset) / size
      if (offset + count * size > available) throw rangeError(`Invalid typed array length: ${count}`)
      return typedArray(proto, new (hostKind(kind))(buffer.data, offset, count), buffer)
    })
  })

export const arrayBufferGlobal = <R>(ctx: Interpreter<R>): Native => {
  const builtins = ctx.builtins
  const proto = builtins.ArrayBuffer
  const ctor = constructor(builtins, proto, {
    name: "ArrayBuffer",
    length: 1,
    call: requiresNew("ArrayBuffer"),
    construct: (args, newTarget) =>
      numbers([args[0]], ([raw]) => {
        const length = toIndex(raw!, "array buffer length")
        return withReads(() => {
          const options = args[1]
          if (options instanceof Obj && get(options, "maxByteLength") !== undefined) {
            throw typeError("Resizable ArrayBuffers (maxByteLength) are not supported.")
          }
          if (length > MAX_ARRAY_LENGTH) throw rangeError("Array buffer allocation failed")
          return new ArrayBufferObj(prototypeFrom(newTarget, proto), new ArrayBuffer(length))
        })
      }),
  })
  methods(builtins, ctor, [
    ["isView", 1, (_, args) => args[0] instanceof TypedArrayObj || args[0] instanceof DataViewObj],
  ])
  const self = (thisValue: Value, name: string) => receiver(ArrayBufferObj, thisValue, `ArrayBuffer.prototype.${name}`)
  defineAccessor(proto, "byteLength", (thisValue) => self(thisValue, "byteLength").data.byteLength)
  defineAccessor(proto, "maxByteLength", (thisValue) => self(thisValue, "maxByteLength").data.byteLength)
  defineAccessor(proto, "resizable", (thisValue) => (self(thisValue, "resizable"), false))
  defineAccessor(proto, "detached", (thisValue) => (self(thisValue, "detached"), false))
  methods(builtins, proto, [
    [
      "slice",
      2,
      (thisValue, args) => {
        const data = self(thisValue, "slice").data
        return numbers([args[0], args[1]], ([start, end]) => {
          const length = data.byteLength
          const first = relative(args[0], start!, length, 0)
          const final = relative(args[1], end!, length, length)
          return new ArrayBufferObj(builtins.ArrayBuffer, data.slice(first, Math.max(first, final)))
        })
      },
    ],
  ])
  return ctor
}

// The DataView element types and their sizes in bytes.
const viewTypes = [
  ["Int8", 1],
  ["Uint8", 1],
  ["Int16", 2],
  ["Uint16", 2],
  ["Int32", 4],
  ["Uint32", 4],
  ["Float16", 2],
  ["Float32", 4],
  ["Float64", 8],
  ["BigInt64", 8],
  ["BigUint64", 8],
] as const

type ViewGet = (this: DataView, offset: number, littleEndian: boolean) => number | bigint
type ViewSet = (this: DataView, offset: number, value: number | bigint, littleEndian: boolean) => void

export const dataViewGlobal = <R>(ctx: Interpreter<R>): Native => {
  const builtins = ctx.builtins
  const proto = builtins.DataView
  const ctor = constructor(builtins, proto, {
    name: "DataView",
    length: 1,
    call: requiresNew("DataView"),
    construct: (args, newTarget) => {
      const buffer = args[0]
      if (!(buffer instanceof ArrayBufferObj)) {
        throw typeError("First argument to DataView constructor must be an ArrayBuffer")
      }
      return numbers([args[1]], ([rawOffset]) => {
        const offset = integer(rawOffset!)
        const available = buffer.data.byteLength
        if (offset < 0 || offset > available) {
          throw rangeError(`Start offset ${offset} is outside the bounds of the buffer`)
        }
        return numbers([args[2]], ([rawLength]) => {
          const length = args[2] === undefined ? available - offset : integer(rawLength!)
          if (length < 0 || offset + length > available) throw rangeError(`Invalid DataView length ${length}`)
          return new DataViewObj(prototypeFrom(newTarget, proto), new DataView(buffer.data, offset, length), buffer)
        })
      })
    },
  })
  const self = (thisValue: Value, name: string) => receiver(DataViewObj, thisValue, `DataView.prototype.${name}`)
  defineAccessor(proto, "buffer", (thisValue) => self(thisValue, "buffer").buffer)
  defineAccessor(proto, "byteLength", (thisValue) => self(thisValue, "byteLength").view.byteLength)
  defineAccessor(proto, "byteOffset", (thisValue) => self(thisValue, "byteOffset").view.byteOffset)
  const outside = "Offset is outside the bounds of the DataView"
  // GetViewValue and SetViewValue: the index and value convert before the bounds are checked.
  const index = (raw: number) => {
    const at = integer(raw)
    if (at < 0 || at > MAX_INDEX) throw rangeError(outside)
    return at
  }
  const inBounds = (target: DataViewObj, at: number, size: number) => {
    if (at + size > target.view.byteLength) throw rangeError(outside)
    return at
  }
  methods(
    builtins,
    proto,
    viewTypes.flatMap(([type, size]) => {
      const read = DataView.prototype[`get${type}`] as ViewGet
      const write = DataView.prototype[`set${type}`] as ViewSet
      const convert = type.startsWith("Big") ? toBigInt : coerceToNumber
      return [
        [
          `get${type}`,
          1,
          (thisValue, args) => {
            const target = self(thisValue, `get${type}`)
            return numbers([args[0]], ([raw]) => {
              const at = index(raw!)
              return read.call(target.view, inBounds(target, at, size), Boolean(args[1]))
            })
          },
        ],
        [
          `set${type}`,
          2,
          (thisValue, args) => {
            const target = self(thisValue, `set${type}`)
            return numbers([args[0]], ([raw]) => {
              const at = index(raw!)
              return withPrimitives("number", [args[1]], ([value]) => {
                const converted = convert(value)
                write.call(target.view, inBounds(target, at, size), converted, Boolean(args[2]))
                return undefined
              })
            })
          },
        ],
      ] as const
    }),
  )
  return ctor
}

/** ToIntegerOrInfinity on an argument that is not an object, so needs no program code; undefined stays undefined. */
const plain = (value: Value) => (value === undefined ? undefined : coerceToInteger(value))

type WithIntegers = (
  target: TypedArrayObj,
  args: Array<Value>,
  a: number | undefined,
  b: number | undefined,
  c: number | undefined,
) => NativeResult

const isBigInt = (kind: TypedArrayKind) => kind === "BigInt64Array" || kind === "BigUint64Array"

/** The TypedArray constructor kind `ctor` makes, or the TypeError for anything else. */
const kindOf = (builtins: Interpreter<unknown>["builtins"], ctor: Value): TypedArrayKind => {
  const slot = ctor instanceof Native ? ctor.props.get("prototype") : undefined
  const proto = slot !== undefined && "value" in slot ? slot.value : undefined
  const kind = typedArrayNames.find((name) => builtins[name] === proto)
  if (kind === undefined) throw typeError(`${describeValue(ctor)} is not a typed array constructor.`)
  return kind
}

/**
 * The elements a typed array, array, iterable or array-like holds, read in the prelude (see `collectBytes`): a new
 * typed array of `kind` with prototype `into`, or set into the typed array `into` at `offset`.
 */
const collect = <R>(
  ctx: Interpreter<R>,
  kind: TypedArrayKind,
  source: Value,
  name: string,
  into: Obj,
  offset: number,
  mapper?: Value,
  thisArg?: Value,
) => {
  const callback = mapper === undefined ? undefined : requireCallback(mapper, name)
  if (source instanceof TypedArrayObj && callback === undefined) return finishElements(source.array, kind, into, offset)
  return new Invoke(
    ctx.prelude.fn("collectBytes"),
    undefined,
    [source, name, callback, thisArg, into, offset, kind],
    undefined,
  )
}

/**
 * A new typed array of `kind` with prototype `into` holding `source` (values, or another typed array's elements),
 * or `source` written into the typed array `into` at `offset`. The host array converts the elements.
 */
export const finishElements = (
  source: HostTypedArray | ReadonlyArray<Value>,
  kind: TypedArrayKind,
  into: Obj,
  offset: number,
): Value => {
  if (!Array.isArray(source) && isBigInt(kind) !== isBigInt((source as HostTypedArray)[Symbol.toStringTag])) {
    throw typeError("Cannot mix BigInt and other types, use explicit conversions")
  }
  const array = Array.isArray(source) ? elementsOf(kind, source) : (source as HostTypedArray)
  if (!(into instanceof TypedArrayObj)) {
    if (array !== source) return typedArray(into, array)
    checkArrayLength(array.length * hostKind(kind).BYTES_PER_ELEMENT)
    return typedArray(into, new (hostKind(kind))(array))
  }
  if (!Number.isInteger(offset) || offset < 0 || array.length + offset > into.array.length) {
    throw rangeError("offset is out of bounds")
  }
  into.array.set(array as never, offset)
  return undefined
}

/** A host typed array of `kind` holding `values`, each converted as an element write converts it. */
export const elementsOf = (kind: TypedArrayKind, values: ReadonlyArray<Value>): HostTypedArray => {
  const Kind = hostKind(kind)
  checkArrayLength(values.length * Kind.BYTES_PER_ELEMENT)
  const array = new Kind(values.length)
  values.forEach((value, at) => {
    ;(array as unknown as Array<number | bigint>)[at] = toElement(array, value)
  })
  return array
}

// InitializeTypedArray: from a length, a buffer, another typed array, or the values an object holds.
const construct = <R>(ctx: Interpreter<R>, kind: TypedArrayKind, args: Array<Value>, proto: Obj) => {
  const source = args[0]
  if (source instanceof ArrayBufferObj) return viewOf(kind, source, args, proto)
  if (source !== null && typeof source === "object") return collect(ctx, kind, source, `new ${kind}(...)`, proto, 0)
  // ToIndex: fractions truncate and NaN is 0.
  const length = source === undefined ? 0 : Math.trunc(coerceToNumber(source)) || 0
  if (!Number.isFinite(length) || length < 0) throw rangeError(`Invalid typed array length: ${coerceToString(source)}`)
  const Kind = hostKind(kind)
  checkArrayLength(length * Kind.BYTES_PER_ELEMENT)
  return typedArray(proto, new Kind(length))
}

/** One typed array constructor: `Int8Array`, `Float64Array` and the rest, inheriting from %TypedArray%. */
export const typedArrayGlobal = <R>(ctx: Interpreter<R>, kind: TypedArrayKind): Native => {
  const builtins = ctx.builtins
  const proto = builtins[kind]
  const ctor = constructor(builtins, proto, {
    name: kind,
    length: 3,
    call: requiresNew(kind),
    construct: (args, newTarget) => construct(ctx, kind, args, prototypeFrom(newTarget, proto)),
  })
  ctor.proto = get(builtins.TypedArray, "constructor") as Obj
  define(ctor, "BYTES_PER_ELEMENT", hostKind(kind).BYTES_PER_ELEMENT, frozen)
  define(proto, "BYTES_PER_ELEMENT", hostKind(kind).BYTES_PER_ELEMENT, frozen)
  return ctor
}

/** %TypedArray%, which no program can construct, and the prototype methods every typed array kind shares. */
export const typedArrayIntrinsic = <R>(ctx: Interpreter<R>): Native => {
  const builtins = ctx.builtins
  const proto = builtins.TypedArray
  const abstract = () => {
    throw typeError("Abstract class TypedArray not directly constructable")
  }
  const ctor = constructor(builtins, proto, { name: "TypedArray", length: 0, call: abstract, construct: abstract })
  methods(builtins, ctor, [
    [
      "from",
      1,
      (thisValue, args) => {
        const kind = kindOf(builtins, thisValue)
        return collect(ctx, kind, args[0], `${kind}.from`, builtins[kind], 0, args[1], args[2])
      },
    ],
    [
      "of",
      0,
      (thisValue, args) => {
        const kind = kindOf(builtins, thisValue)
        return finishElements(args, kind, builtins[kind], 0)
      },
    ],
  ])

  const self = (thisValue: Value, name: string) => receiver(TypedArrayObj, thisValue, `%TypedArray%.prototype.${name}`)
  // ToIntegerOrInfinity on `count` arguments from `start`, an undefined one staying undefined, then `body`, for when one
  // is an object: its ToPrimitive may call program code (see `withPrimitives`). Otherwise each method converts them
  // with `plain` and calls its body directly, so the common call allocates nothing.
  const integers = (target: TypedArrayObj, args: Array<Value>, start: number, count: number, body: WithIntegers) =>
    numbers(args.slice(start, start + count), (converted) => {
      const values = converted.map((value, at) => (args[start + at] === undefined ? undefined : integer(value)))
      return body(target, args, values[0], values[1], values[2])
    })
  const at: WithIntegers = (target, _, index) => target.array.at(index ?? 0)
  const slice: WithIntegers = (target, _, start, end) => target.derive(builtins, target.array.slice(start, end))
  const subarray: WithIntegers = (target, _, start, end) =>
    target.derive(builtins, target.array.subarray(start, end), target.bufferObj(builtins))
  const set: WithIntegers = (target, args, offset = 0) => {
    if (offset < 0) throw rangeError("offset is out of bounds")
    return collect(ctx, target.tag, args[0], "%TypedArray%.prototype.set", target, offset)
  }
  const copyWithin: WithIntegers = (target, _, to = 0, start = 0, end) => {
    target.array.copyWithin(to, start, end)
    return target
  }
  const indexOf: WithIntegers = (target, args, from) => target.array.indexOf(args[0] as never, from)
  const lastIndexOf: WithIntegers = (target, args, from) =>
    args.length < 2 ? target.array.lastIndexOf(args[0] as never) : target.array.lastIndexOf(args[0] as never, from ?? 0)
  const includes: WithIntegers = (target, args, from) => target.array.includes(args[0] as never, from)
  // An element value after ToPrimitive, then ToNumber or ToBigInt for `array`.
  const element = (array: HostTypedArray, value: Value, body: (element: number | bigint) => NativeResult) =>
    value instanceof Obj
      ? withPrimitives("number", [value], ([primitive]) => body(toElement(array, primitive)))
      : body(toElement(array, value))
  // TypedArrayCreateSameType: the receiver's kind, never a subclass (a Buffer's are Uint8Arrays).
  const same = (target: TypedArrayObj, array: HostTypedArray) => typedArray(builtins[target.tag], array)
  defineAccessor(proto, "buffer", (thisValue) => self(thisValue, "buffer").bufferObj(builtins))
  defineAccessor(proto, "length", (thisValue) => self(thisValue, "length").array.length)
  defineAccessor(proto, "byteLength", (thisValue) => self(thisValue, "byteLength").array.byteLength)
  defineAccessor(proto, "byteOffset", (thisValue) => self(thisValue, "byteOffset").array.byteOffset)
  methods(builtins, proto, [
    [
      "at",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "at")
        if (args[0] instanceof Obj) return integers(target, args, 0, 1, at)
        return at(target, args, plain(args[0]), undefined, undefined)
      },
    ],
    [
      "slice",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "slice")
        if (args[0] instanceof Obj || args[1] instanceof Obj) return integers(target, args, 0, 2, slice)
        return slice(target, args, plain(args[0]), plain(args[1]), undefined)
      },
    ],
    // A view on the same memory, as in JS: writes through one are visible through the other.
    [
      "subarray",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "subarray")
        if (args[0] instanceof Obj || args[1] instanceof Obj) return integers(target, args, 0, 2, subarray)
        return subarray(target, args, plain(args[0]), plain(args[1]), undefined)
      },
    ],
    [
      "set",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "set")
        if (args[1] instanceof Obj) return integers(target, args, 1, 1, set)
        return set(target, args, plain(args[1]), undefined, undefined)
      },
    ],
    [
      "fill",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "fill")
        if (!(args[0] instanceof Obj || args[1] instanceof Obj || args[2] instanceof Obj)) {
          target.array.fill(toElement(target.array, args[0]) as never, plain(args[1]), plain(args[2]))
          return target
        }
        return element(target.array, args[0], (value) =>
          integers(target, args, 1, 2, (target, _, start, end) => {
            target.array.fill(value as never, start, end)
            return target
          }),
        )
      },
    ],
    [
      "reverse",
      0,
      (thisValue) => {
        const target = self(thisValue, "reverse")
        target.array.reverse()
        return target
      },
    ],
    [
      "sort",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "sort")
        // Without a comparator, typed arrays sort numerically rather than by string.
        if (args[0] === undefined) {
          target.array.sort()
          return target
        }
        return sortArray(ctx, target, args[0], "TypedArray.sort")
      },
    ],
    [
      "toSorted",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "toSorted")
        const copy = same(target, target.array.slice())
        if (args[0] === undefined) {
          copy.array.sort()
          return copy
        }
        return sortArray(ctx, copy, args[0], "TypedArray.toSorted")
      },
    ],
    [
      "toReversed",
      0,
      (thisValue) => {
        const target = self(thisValue, "toReversed")
        return same(target, target.array.toReversed())
      },
    ],
    [
      "with",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "with")
        // The value is converted before the index is checked, as in JS.
        const replace: WithIntegers = (target, args, index = 0) =>
          element(target.array, args[1], (value) => {
            const array = target.array
            const resolved = index < 0 ? array.length + index : index
            if (resolved < 0 || resolved >= array.length) throw rangeError("Invalid typed array index")
            return same(target, array.with(resolved, value as never))
          })
        if (args[0] instanceof Obj) return integers(target, args, 0, 1, replace)
        return replace(target, args, plain(args[0]), undefined, undefined)
      },
    ],
    [
      "copyWithin",
      2,
      (thisValue, args) => {
        const target = self(thisValue, "copyWithin")
        if (args[0] instanceof Obj || args[1] instanceof Obj || args[2] instanceof Obj)
          return integers(target, args, 0, 3, copyWithin)
        return copyWithin(target, args, plain(args[0]), plain(args[1]), plain(args[2]))
      },
    ],
    // The host compares strictly, so a value of another type never matches.
    [
      "indexOf",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "indexOf")
        if (args[1] instanceof Obj) return integers(target, args, 1, 1, indexOf)
        return indexOf(target, args, plain(args[1]), undefined, undefined)
      },
    ],
    [
      "lastIndexOf",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "lastIndexOf")
        if (args[1] instanceof Obj) return integers(target, args, 1, 1, lastIndexOf)
        return lastIndexOf(target, args, plain(args[1]), undefined, undefined)
      },
    ],
    [
      "includes",
      1,
      (thisValue, args) => {
        const target = self(thisValue, "includes")
        if (args[1] instanceof Obj) return integers(target, args, 1, 1, includes)
        return includes(target, args, plain(args[1]), undefined, undefined)
      },
    ],
    [
      "join",
      1,
      (thisValue, args) => self(thisValue, "join").join(args[0] === undefined ? "," : coerceToString(args[0])),
    ],
    ["toString", 0, (thisValue) => self(thisValue, "toString").toString()],
    ...iteratorMethods(builtins, self),
    // The callback methods are the prelude's.
  ])
  define(proto, IteratorSymbol, get(proto, "values"), hidden)
  return ctor
}
