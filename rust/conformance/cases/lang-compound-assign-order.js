// `x += …` as a statement reads `x` before the right side runs, also when the right side writes `x`.
const out = {}
const y = 2
{ let x = 1; x += x++; out.postfix = x }
{ let x = 1; x += ++x; out.prefix = x }
{ let x = 1; x += (x = 5); out.assign = x }
{ let x = 1; x += x += 2; out.nested = x }
{ let x = 1; x += x < 2 ? (x = 10) : 0; out.conditional = x }
{ let x = 1; x += y * (x = 5); out.product = x }
{ let x = 1; x += ([x] = [7])[0]; out.arrayPattern = x }
{ let x = 1; x += ({ x } = { x: 7 }).x; out.objectPattern = x }
{ let x = 1; x += await (x = 5); out.awaited = x }
{ let s = "a"; s += (s = "b"); out.string = s }
{ let s = "a"; s += `${s = "b"}c`; out.template = s }
{ let s = "a"; s += "b"; s += (s += "c"); s += s; out.builder = s }
{ let n = 1n; n += n++; out.bigint = String(n) }
{ let x = 1; for (let i = 0; i < 3; i++) x += x++; out.loop = x }
{ let x = 1; x += y; x += x; (x = 3); x += y; out.writesOutside = x }
{ let x = 9; x -= (x = 5); out.minus = x }
{ let x = 1; const v = (x += (x = 5)); out.used = [x, v] }
{ let x = 1; const read = () => x; x += x++; out.captured = read() }
const add = (p) => { p += p++; return p }
out.parameter = add(1)
return out
