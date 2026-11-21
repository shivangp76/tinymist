/// path: preamble.typ
#let mtext = text.with(font: ("New Computer Modern",))
#let ind = math.bold([1])
#let aa = $cal(A)$
#let pp = $cal(P)$
#let horz = $dash.em$
#let st = mtext("s.t.")
#let Var = math.op("Var")
#let Top = math.bold("Top")
#let iid = math.upright("iid")
#let mid = math.mid($|$)
#let ang(..sink) = $lr(chevron.l #sink.pos().join(",") chevron.r)$
#let Gal(field, subfield) = $op("Gal")(#field slash #subfield)$
#let rowmat(rows: "n", f) = $mat(horz, #f(1), horz; , dots.v, ; horz, #f(rows), horz;)$
#let restr(content) = $lr(zwj#content|)$
#let innerproduct(u, v) = $lr(chevron.l #u, #v chevron.r)$
#let iprod = innerproduct
#let nrm(x) = math.lr(sym.bar.v.double + x + sym.bar.v.double)
#let dif = math.op("d")
#let hl(body) = box(fill: yellow, outset: 2pt, body)
#let theorem(body) = block(stroke: (left: 2pt), inset: 0.45em)[*Theorem.* #body]
-----
/// compile: true

#import "preamble.typ": *
Let $ind_A (x)$ and $pp_t ind = ind$ hold.
Also $aa x st Var(x) -> Top iid$ and $ind ind$.
$ang(x, y) Gal(F, K) #rowmat(i => $a_#i$) restr(f) mid y$
#theorem[Body text with $ind$.]
Then $Var(X) + Var(Y)$ and $iprod(u, dif v) nrm(x) dif t$ and #hl[marked].
