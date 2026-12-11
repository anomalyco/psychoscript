// `i in array` for a hole or an index past the end looks at the prototypes, which a program may give elements.
const a = [1, , 3]
const before = [0 in a, 1 in a, 3 in a, -1 in a, 1.5 in a]
Array.prototype[1] = "p"
Array.prototype[7] = "q"
Object.prototype[9] = "o"
const b = [1]
let counted = 0
for (let i = 0; i < 10; i++) if (i in b) counted++
return [before, [a[1], 1 in a, 7 in a, 9 in a, 8 in a], [b[7], 7 in b, counted]]
