const out = []
const attempt = (label, target, write) => {
  try { write(target); out.push(`${label} ok ${JSON.stringify(Object.keys(target))}`) } catch (e) { out.push(`${label} ${e.message} ${JSON.stringify(Object.keys(target))}`) }
}
const readOnly = {}
Object.defineProperty(readOnly, "y", { value: 1 })
attempt("defined", Object.create(readOnly), (o) => { o.y = 9 })
attempt("computed", Object.create(readOnly), (o) => { o["y"] = 9 })
attempt("compound", Object.create(readOnly), (o) => { o.y += 1 })
attempt("increment", Object.create(readOnly), (o) => { o.y++ })
attempt("assign", Object.create(readOnly), (o) => Object.assign(o, { y: 2 }))
attempt("grandchild", Object.create(Object.create(readOnly)), (o) => { o.y = 9 })
attempt("frozen", Object.create(Object.freeze({ y: 1 })), (o) => { o.y = 9 })
attempt("frozen index", Object.create(Object.freeze({ 0: 1 })), (o) => { o[0] = 9 })
attempt("frozen array", Object.create(Object.freeze([1])), (o) => { o[0] = 9 })
attempt("Math", Object.create(Math), (o) => { o.PI = 3 })
attempt("function name", Object.create(function f() {}), (o) => { o.name = "n" })
attempt("function length", Object.create(() => 1), (o) => { o.length = 2 })
class A { constructor() { this.y = 2 } }
Object.defineProperty(A.prototype, "y", { value: 1 })
try { new A(); out.push("constructor ok") } catch (e) { out.push(`constructor ${e.message}`) }
// A site that wrote the property before the prototype made it read-only.
const set = (o) => { o.z = 9 }
const later = {}
set(Object.create(later))
set(Object.create(later))
Object.defineProperty(later, "z", { value: 1, writable: false })
attempt("after a write", Object.create(later), set)
// What still writes: a writable inherited property, an own one, a shadowing define, and a setter.
attempt("writable", Object.create({ y: 1 }), (o) => { o.y = 9 })
attempt("own", Object.create(readOnly), (o) => { Object.defineProperty(o, "y", { value: 1, writable: true }); o.y = 9 })
attempt("define", Object.create(readOnly), (o) => Object.defineProperty(o, "y", { value: 9, enumerable: true }))
attempt("setter", Object.create({ set y(v) { this.got = v } }), (o) => { o.y = 9 })
attempt("non-extensible", Object.create(readOnly), (o) => { Object.preventExtensions(o); o.y = 9 })
return out
