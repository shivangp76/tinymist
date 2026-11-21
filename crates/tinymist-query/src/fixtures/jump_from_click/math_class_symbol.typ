/// path: theorems.typ
#let thm(body) = block(width: 100%, stroke: 0.5pt, inset: 0.45em)[*Theorem.* #body]
-----
/// path: notation.typ
#let to = math.class("relation", sym.arrow.r)
-----
/// compile: true

#import "theorems.typ": thm
#import "notation.typ": to
#thm[Let $f: A to B$.]
