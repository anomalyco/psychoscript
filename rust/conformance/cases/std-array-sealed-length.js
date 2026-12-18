const out = []
const writes = {
  shrink: (a) => { a.length = 1 },
  clear: (a) => { a.length = 0 },
  same: (a) => { a.length = 3 },
  grow: (a) => { a.length = 5 },
  decrement: (a) => { a.length-- },
  computed: (a) => { a["length"] = 0 },
  define: (a) => Object.defineProperty(a, "length", { value: 1 }),
  assign: (a) => Object.assign(a, { length: 1 }),
}
for (const [mk, make] of [["frozen", (x) => Object.freeze(x)], ["sealed", (x) => Object.seal(x)], ["nonext", (x) => Object.preventExtensions(x)]]) {
  for (const [name, write] of Object.entries(writes)) {
    const a = make([1, 2, 3])
    try { write(a); out.push(`${mk} ${name} ok ${a.length} ${JSON.stringify(a)}`) } catch (e) { out.push(`${mk} ${name} ${e.message} ${a.length} ${JSON.stringify(a)}`) }
  }
}
const sparse = [1]
sparse[20000000] = 2
Object.seal(sparse)
try { sparse.length = 1; out.push(`sparse ok ${sparse.length}`) } catch (e) { out.push(`sparse ${e.message} ${sparse.length}`) }
return out
