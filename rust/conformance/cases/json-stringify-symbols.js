// JSON.stringify leaves out a symbol property, writes null for one in an array, and gives undefined for one alone.
return [
  JSON.stringify(Symbol.iterator) === undefined,
  JSON.stringify([Symbol.iterator, 1]),
  JSON.stringify({ a: Symbol.iterator, b: 1 }),
  JSON.stringify({ a: [Symbol.asyncIterator, 1], b: { c: Symbol.toPrimitive } }, null, 2),
  JSON.stringify({ a: Symbol.iterator, b: [Symbol.iterator] }, (k, v) => v),
  JSON.stringify({ a: Symbol.iterator, b: [Symbol.iterator] }, ["a", "b"]),
  JSON.stringify({ a: 1, b: [2] }, (k, v) => (k === "a" || k === "0" ? Symbol.iterator : v)),
  JSON.stringify({ toJSON() { return { s: Symbol.iterator, n: 1 } } }),
  JSON.stringify({ get g() { return Symbol.iterator }, x: [Symbol.iterator] }),
  { a: Symbol.iterator, b: [Symbol.iterator], c: 1 },
]
