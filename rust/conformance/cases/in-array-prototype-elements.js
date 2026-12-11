// `i in array` for a hole or an index past the end looks at the prototypes, which a program may give elements.
const a = [1, , 3]
const before = [0 in a, 1 in a, 3 in a, -1 in a, 1.5 in a]
// An index some object already has as a key, and one no key was made of.
const keyed = { 5: 1 }
const named = [5 in [1], 123457 in [1], Object.keys(keyed)]
// After a write to some other built-in, the built-ins are the run's own copies; their prototypes still hold no index.
Math.touched = 1
const copied = [5 in [1], 223457 in [1, , 3], 1 in [1, , 3], 0 in [1]]
Array.prototype[1] = "p"
Array.prototype[7] = "q"
Object.prototype[9] = "o"
const b = [1]
let counted = 0
for (let i = 0; i < 10; i++) if (i in b) counted++
return [before, named, copied, [a[1], 1 in a, 7 in a, 9 in a, 8 in a], [b[7], 7 in b, counted]]
