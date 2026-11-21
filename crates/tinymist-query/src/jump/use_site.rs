//! Traces content that a document pulls in from elsewhere back to the place
//! where the document uses it.
//!
//! Content keeps the span of the place where it was written. A glyph of
//! `#let ind = math.bold([1])` in a preamble therefore points into the preamble
//! wherever `$ind$` is used, and a glyph of `math.op("Var")` points nowhere,
//! since text made from a string has no span. Clicking either in the preview
//! should land on the `ind` or `Var` the document wrote instead.
//!
//! The *home* file of a page is the user file that most of the page's text is
//! written in directly, outside any `let`. A glyph is *foreign* if it has no
//! span, or comes from a `let` binding in another file, like a preamble or a
//! package. The home file's glyphs rendered just before and after a foreign
//! glyph are its *anchors*. The identifier that produced the glyph is searched
//! in the home file's source between the anchors, or as the callee of a call
//! that wraps an anchor (the closing chevron of `ang(x, y)` follows `y`, which
//! the call `ang(..)` wraps).
//!
//! Only the syntax is consulted, so an identifier is matched by name: by the
//! names of the bindings around the glyph, then by those of the bindings that
//! use them, e.g. `rowmat` for a dash of `#let horz = $dash.em$`. A glyph
//! without a span carries no name, so it is matched by the identifiers whose
//! own spans no glyph carries, by its initial (`Var` for `math.op("Var")`), by
//! a string literal showing its text, or by a list marker for a bullet. When
//! nothing matches, the click keeps its previous target.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use ecow::EcoString;

use tinymist_analysis::syntax::find_source_by_expr;
use tinymist_project::LspWorld;
use tinymist_world::{debug_loc::SourceSpanOffset, vfs::WorkspaceResolver};
use typst::{
    World,
    layout::{Frame, FrameItem, Point},
    syntax::{
        FileId, LinkedNode, Source, Span, SyntaxKind,
        ast::{self, AstNode},
    },
};

/// Resolves foreign items of one page to their use sites, flattening the page
/// lazily on first use.
pub(super) struct UseSites<'a> {
    world: &'a LspWorld,
    page: &'a Frame,
    flat: OnceCell<FlatPage>,
}

/// A glyph of the page, in rendering order.
struct FlatGlyph {
    span: Span,
    offset: u16,
    /// The text the glyph shows.
    text: EcoString,
    /// The index of the text item the glyph belongs to.
    item: usize,
    /// The glyph's box: `x0, y0, x1, y1` in page coordinates.
    rect: [f64; 4],
}

impl FlatGlyph {
    fn distance_to(&self, p: Point) -> f64 {
        let [x0, y0, x1, y1] = self.rect;
        let (px, py) = (p.x.to_pt(), p.y.to_pt());
        let dx = (x0 - px).max(px - x1).max(0.0);
        let dy = (y0 - py).max(py - y1).max(0.0);
        dx.hypot(dy)
    }
}

/// The glyphs of a page, in rendering order.
struct FlatPage {
    glyphs: Vec<FlatGlyph>,
    /// The user file that most glyphs written outside a `let` come from.
    home: Option<FileId>,
    /// The spans carried by the page's glyphs.
    rendered: HashSet<Span>,
}

/// Why a glyph needs to be traced to a use site.
enum Foreign {
    /// The glyph has no span.
    Detached,
    /// The glyph comes from the bindings `chain` (innermost first) in `file`.
    Bound { file: FileId, chain: Vec<String> },
}

/// A glyph or shape the search for a use site starts from.
enum Origin {
    /// A glyph at this index of the flattened page.
    Glyph(usize),
    /// A shape or image at this position.
    Area(Point),
}

impl<'a> UseSites<'a> {
    pub(super) fn new(world: &'a LspWorld, page: &'a Frame) -> Self {
        Self {
            world,
            page,
            flat: OnceCell::new(),
        }
    }

    fn flat(&self) -> &FlatPage {
        self.flat
            .get_or_init(|| FlatPage::new(self.world, self.page))
    }

    /// Finds where the home file uses the clicked glyph, if the glyph is
    /// foreign. `center` is the glyph's center in page coordinates.
    pub(super) fn of_glyph(
        &self,
        span: Span,
        offset: u16,
        center: Point,
    ) -> Option<SourceSpanOffset> {
        let flat = self.flat();
        let index = flat
            .glyphs
            .iter()
            .enumerate()
            .filter(|(_, g)| g.span == span && g.offset == offset)
            .min_by(|(_, a), (_, b)| a.distance_to(center).total_cmp(&b.distance_to(center)))?
            .0;

        let foreign = self.foreign(span)?;
        self.resolve(&foreign, Origin::Glyph(index))
    }

    /// Finds where the home file uses the clicked shape or image, if it comes
    /// from a binding in another file.
    pub(super) fn of_area(&self, span: Span, center: Point) -> Option<SourceSpanOffset> {
        let foreign @ Foreign::Bound { .. } = self.foreign(span)? else {
            return None;
        };
        self.resolve(&foreign, Origin::Area(center))
    }

    fn foreign(&self, span: Span) -> Option<Foreign> {
        let Some(file) = span.id() else {
            return Some(Foreign::Detached);
        };
        if Some(file) == self.flat().home {
            return None;
        }
        let source = self.world.source(file).ok()?;
        let chain = binding_chain(&source.find(span)?);
        (!chain.is_empty()).then_some(Foreign::Bound { file, chain })
    }

    fn resolve(&self, foreign: &Foreign, origin: Origin) -> Option<SourceSpanOffset> {
        let flat = self.flat();
        let home = flat.home?;
        let source = self.world.source(home).ok()?;

        let (left, right, index) = match origin {
            Origin::Glyph(index) => (
                flat.anchor(home, index, Dir::Left),
                flat.anchor(home, index, Dir::Right),
                Some(index),
            ),
            Origin::Area(center) => {
                let nearest = flat
                    .glyphs
                    .iter()
                    .enumerate()
                    .filter(|(_, g)| g.span.id() == Some(home))
                    .min_by(|(_, a), (_, b)| {
                        a.distance_to(center).total_cmp(&b.distance_to(center))
                    })?
                    .0;
                (Some(nearest), Some(nearest), None)
            }
        };
        // A lone anchor on another line, like the last line of the page body
        // for a page number in the footer, or the first line below a title,
        // says little about where the item is used: only a call around it
        // that is named after the item's binding does.
        let remote = matches!(
            (index, left, right),
            (Some(index), Some(anchor), None) | (Some(index), None, Some(anchor))
                if !flat.same_line(index, anchor)
        );
        let left = left.and_then(|i| Anchor::new(&source, &flat.glyphs[i], i));
        let right = right.and_then(|i| Anchor::new(&source, &flat.glyphs[i], i));
        if left.is_none() && right.is_none() {
            return None;
        }

        let search = Search {
            world: self.world,
            source: &source,
            flat,
            left: left.as_ref(),
            right: right.as_ref(),
            index,
            remote,
        };
        let ident = match foreign {
            Foreign::Bound { file, chain } => search.bound(*file, chain),
            Foreign::Detached => search.detached(),
        }?;

        Some(SourceSpanOffset {
            span: ident.span(),
            offset: 0,
        })
    }
}

impl FlatPage {
    fn new(world: &LspWorld, page: &Frame) -> Self {
        let mut glyphs = Vec::new();
        flatten(page, Point::zero(), &mut 0, &mut glyphs);

        // Count the glyphs written directly in a file, rather than in a
        // binding that a document may use, like the label of a theorem.
        let mut direct = HashMap::<Span, bool>::new();
        let mut counts = HashMap::<FileId, usize>::new();
        for glyph in &glyphs {
            let Some(id) = glyph.span.id() else {
                continue;
            };
            if WorkspaceResolver::is_package_file(id) {
                continue;
            }
            let is_direct = *direct.entry(glyph.span).or_insert_with(|| {
                world
                    .source(id)
                    .ok()
                    .and_then(|source| Some(!in_binding(&source.find(glyph.span)?)))
                    .unwrap_or(false)
            });
            if is_direct {
                *counts.entry(id).or_default() += 1;
            }
        }
        let home = counts
            .into_iter()
            .max_by_key(|&(id, count)| (count, std::cmp::Reverse(id.into_raw())))
            .map(|(id, _)| id);
        let rendered = glyphs.iter().map(|g| g.span).collect();

        Self {
            glyphs,
            home,
            rendered,
        }
    }

    /// Whether the glyphs at `a` and `b` overlap vertically.
    fn same_line(&self, a: usize, b: usize) -> bool {
        let [_, ay0, _, ay1] = self.glyphs[a].rect;
        let [_, by0, _, by1] = self.glyphs[b].rect;
        ay0 < by1 && by0 < ay1
    }

    /// The nearest glyph of the home file before or after the glyph at
    /// `index`.
    fn anchor(&self, home: FileId, index: usize, dir: Dir) -> Option<usize> {
        let is_home = |i: &usize| self.glyphs[*i].span.id() == Some(home);
        match dir {
            Dir::Left => (0..index).rev().find(is_home),
            Dir::Right => (index + 1..self.glyphs.len()).find(is_home),
        }
    }
}

fn flatten(frame: &Frame, origin: Point, items: &mut usize, out: &mut Vec<FlatGlyph>) {
    for &(pos, ref item) in frame.items() {
        let mut pos = origin + pos;
        match item {
            FrameItem::Group(group) => {
                // TODO: Handle transformation.
                flatten(&group.frame, pos, items, out);
            }
            FrameItem::Text(text) => {
                *items += 1;
                for glyph in &text.glyphs {
                    let width = glyph.x_advance.at(text.size);
                    let (span, offset) = glyph.span;
                    out.push(FlatGlyph {
                        span,
                        offset,
                        text: text.text[glyph.range()].into(),
                        item: *items,
                        rect: [
                            pos.x.to_pt(),
                            (pos.y - text.size).to_pt(),
                            (pos.x + width).to_pt(),
                            pos.y.to_pt(),
                        ],
                    });
                    pos.x += width;
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
enum Dir {
    Left,
    Right,
}

/// A glyph of the home file next to the foreign item.
struct Anchor<'s> {
    /// The index of the glyph on the flattened page.
    index: usize,
    /// The glyph's position in the home file.
    cursor: usize,
    node: LinkedNode<'s>,
}

impl<'s> Anchor<'s> {
    fn new(source: &'s Source, glyph: &FlatGlyph, index: usize) -> Option<Self> {
        let node = source.find(glyph.span)?;
        let cursor = node.offset() + glyph.offset as usize;
        Some(Self {
            index,
            cursor,
            node,
        })
    }
}

struct Search<'a, 's> {
    world: &'a LspWorld,
    /// The home file.
    source: &'s Source,
    flat: &'a FlatPage,
    left: Option<&'a Anchor<'s>>,
    right: Option<&'a Anchor<'s>>,
    /// The index of the clicked glyph, if a glyph was clicked.
    index: Option<usize>,
    /// Whether the only anchor is on another line than the clicked glyph.
    remote: bool,
}

impl<'s> Search<'_, 's> {
    /// Searches the use of a glyph that comes from the bindings `chain` in
    /// `file`. The bindings are tried from the innermost outwards, then the
    /// other top-level bindings of `file` that use them, e.g. `rowmat` for the
    /// dash of `#let horz = $dash.em$` that `rowmat` draws.
    fn bound(&self, file: FileId, chain: &[String]) -> Option<LinkedNode<'s>> {
        for name in chain {
            let is_name = |ident: &LinkedNode| ident.leaf_text() == name.as_str();
            let ordinal = self.ordinal(|_, g| self.glyph_in_binding(file, g, name));
            if let Some(ident) = self.between(&is_name, ordinal) {
                return Some(ident);
            }
            if let Some(ident) = self.wrapping_call(&is_name) {
                return Some(ident);
            }
        }

        let users = self.users(file, chain);
        let is_user = |ident: &LinkedNode| users.contains(ident.leaf_text().as_str());
        if let Some(ident) = self.wrapping_call(&is_user) {
            return Some(ident);
        }
        self.between(&is_user, Ordinal::default())
    }

    /// The top-level bindings that use any of `names`, which are bound in
    /// `file`: those of `file` itself, then those of the user files the home
    /// file imports, directly or not. A preamble may wrap a binding of a
    /// package, like `#let proof = proofblock(..)` for the label `Proof.`
    /// that a theorem package draws.
    fn users(&self, file: FileId, names: &[String]) -> HashSet<String> {
        let mut users = self
            .world
            .source(file)
            .map(|source| top_level_users(&source, names))
            .unwrap_or_default();

        let mut queue = vec![self.source.clone()];
        let mut seen = HashSet::from([self.source.id(), file]);
        while let Some(source) = queue.pop() {
            for imported in imported_sources(self.world, &source) {
                if WorkspaceResolver::is_package_file(imported.id()) || !seen.insert(imported.id())
                {
                    continue;
                }
                let known = names
                    .iter()
                    .cloned()
                    .chain(users.iter().cloned())
                    .collect::<Vec<_>>();
                users.extend(top_level_users(&imported, &known));
                queue.push(imported);
            }
        }
        users
    }

    /// Searches the use of a glyph that has no span, e.g. of `Var` for
    /// `#let Var = math.op("Var")`. Any identifier whose own span no glyph
    /// carries is a candidate.
    ///
    /// Text without a span usually starts like the identifier that shows it
    /// (`Var`, `s.t.` for `st`, `d` for `dif`), so a glyph of a word only
    /// matches identifiers with the same initial. Other glyphs, like a comma
    /// or a bar, are drawn by a call around the anchors, e.g. the closing bar
    /// of `norm(x)` or the comma of `ang(x, y)`.
    fn detached(&self) -> Option<LinkedNode<'s>> {
        if self.remote {
            return None;
        }
        let index = self.index?;
        let unrendered = |ident: &LinkedNode| {
            let rendered = |span| self.flat.rendered.contains(&span);
            !rendered(ident.span()) && callee_call(ident).is_none_or(|call| !rendered(call.span()))
        };

        if let Some(literal) = self.string_literal(index) {
            return Some(literal);
        }
        let Some(initial) = self.detached_initial(index) else {
            return self.detached_symbol(&unrendered);
        };
        let same_initial = |c: Option<char>| {
            c.is_some_and(|c| plain_letter(c).eq_ignore_ascii_case(&plain_letter(initial)))
        };
        let matches = |ident: &LinkedNode| {
            unrendered(ident) && same_initial(ident.leaf_text().chars().next())
        };
        let ordinal = self.ordinal(|i, g| {
            g.span.is_detached()
                && self
                    .detached_initial(i)
                    .is_some_and(|c| same_initial(Some(c)))
        });
        self.between(&matches, ordinal)
            .or_else(|| self.wrapping_call(&matches))
    }

    /// Finds the string literal that the run of the glyph at `index` shows,
    /// like an author's name passed to a template as a string, between the
    /// anchors or in a call around one.
    fn string_literal(&self, index: usize) -> Option<LinkedNode<'s>> {
        let run: String = self.flat.glyphs[self.detached_run(index)]
            .iter()
            .map(|g| g.text.as_str())
            .collect();
        let run = run.trim();
        if run.chars().filter(|c| c.is_alphanumeric()).count() < 2 {
            return None;
        }
        let shows_run = |node: &LinkedNode| {
            node.cast::<ast::Str>()
                .is_some_and(|literal| literal.get().contains(run))
        };

        let mut regions = Vec::new();
        if let Some((lo, hi)) = self.between_range() {
            regions.push(lo..hi);
        }
        for anchor in [self.left, self.right].into_iter().flatten() {
            let call =
                std::iter::successors(anchor.node.parent().cloned(), |n| n.parent().cloned())
                    .find(is_call);
            regions.extend(call.map(|call| call.range()));
        }
        regions.into_iter().find_map(|region| {
            let mut found = None;
            find_node(
                &LinkedNode::new(self.source.root()),
                &region,
                &shows_run,
                &mut found,
            );
            found
        })
    }

    /// Searches the use of a glyph without a span that shows no letter, like
    /// an arrow, a comma, or a bar. Its candidates are the identifiers between
    /// the anchors that no word without a span there claims by its initial,
    /// and the calls around the left anchor that end before the right one.
    fn detached_symbol(&self, unrendered: &dyn Fn(&LinkedNode) -> bool) -> Option<LinkedNode<'s>> {
        // The bullet or number of a list item.
        if let Some((lo, hi)) = self.between_range() {
            let mut markers = Vec::new();
            let is_marker = |node: &LinkedNode| {
                matches!(
                    node.kind(),
                    SyntaxKind::ListMarker | SyntaxKind::EnumMarker | SyntaxKind::TermMarker
                )
            };
            collect_nodes(
                &LinkedNode::new(self.source.root()),
                lo..hi,
                &is_marker,
                &mut markers,
            );
            if let Some(marker) = markers.pop() {
                return Some(marker);
            }
        }

        let (start, end) = self.range();
        let claimed = (start..end)
            .filter(|&i| self.flat.glyphs[i].span.is_detached())
            .filter_map(|i| self.detached_initial(i))
            .map(plain_letter)
            .map(|c| c.to_ascii_lowercase())
            .collect::<HashSet<_>>();
        let unclaimed = |ident: &LinkedNode| {
            unrendered(ident)
                && ident
                    .leaf_text()
                    .chars()
                    .next()
                    .is_none_or(|c| !claimed.contains(&c.to_ascii_lowercase()))
        };

        let mut found = self.idents_between(&unclaimed).unwrap_or_default();
        // A call draws its closing glyphs right after its arguments, so it
        // can't have drawn a glyph after a glyph of another binding.
        if let Some(index) = self.index
            && (start..index).all(|i| self.flat.glyphs[i].span.is_detached())
        {
            found.extend(self.closing_calls(unrendered));
        }
        found.sort_by_key(|(pos, _)| *pos);
        let ordinal =
            self.ordinal(|i, g| g.span.is_detached() && self.detached_initial(i).is_none());
        self.pick(found.into_iter().map(|(_, ident)| ident).collect(), ordinal)
            .or_else(|| self.wrapping_call(unrendered))
    }

    /// The glyphs strictly between the anchors.
    fn range(&self) -> (usize, usize) {
        let start = self.left.map_or(0, |a| a.index + 1);
        let end = self.right.map_or(self.flat.glyphs.len(), |a| a.index);
        (start, end)
    }

    /// The first letter of the run of glyphs without a span the glyph at
    /// `index` belongs to.
    fn detached_initial(&self, index: usize) -> Option<char> {
        self.flat.glyphs[self.detached_run(index)]
            .iter()
            .filter_map(|g| g.text.chars().next())
            .find(|c| c.is_alphabetic())
    }

    /// The run of glyphs without a span the glyph at `index` belongs to: the
    /// glyphs of one text item whose offsets increase.
    fn detached_run(&self, index: usize) -> Range<usize> {
        let glyphs = &self.flat.glyphs;
        let mut start = index;
        while start > 0 {
            let (prev, cur) = (&glyphs[start - 1], &glyphs[start]);
            if !(prev.span.is_detached() && prev.item == cur.item && prev.offset < cur.offset) {
                break;
            }
            start -= 1;
        }
        let mut end = index + 1;
        while end < glyphs.len() {
            let (prev, cur) = (&glyphs[end - 1], &glyphs[end]);
            if !(cur.span.is_detached() && prev.item == cur.item && prev.offset < cur.offset) {
                break;
            }
            end += 1;
        }
        start..end
    }

    /// The callees of the calls around the left anchor that end before the
    /// right one, with the calls' ends. Such a call may draw a glyph after its
    /// arguments, like the closing bar of `norm(x)`.
    fn closing_calls(&self, pred: &dyn Fn(&LinkedNode) -> bool) -> Vec<(usize, LinkedNode<'s>)> {
        let Some(left) = self.left else {
            return Vec::new();
        };
        let hi = self.right.map_or(self.source.text().len(), |a| a.cursor);
        std::iter::successors(left.node.parent().cloned(), |n| n.parent().cloned())
            .filter(|node| is_call(node) && node.range().end <= hi)
            .filter_map(|call| {
                let callee = call.children().next()?;
                (is_use(&callee) && pred(&callee)).then(|| (call.range().end, callee))
            })
            .collect()
    }

    /// Whether the glyph comes from the binding `name` in `file`.
    fn glyph_in_binding(&self, file: FileId, glyph: &FlatGlyph, name: &str) -> bool {
        glyph.span.id() == Some(file)
            && self
                .world
                .source(file)
                .ok()
                .and_then(|source| {
                    let node = source.find(glyph.span)?;
                    Some(binding_chain(&node).iter().any(|n| n == name))
                })
                .unwrap_or(false)
    }

    /// Counts the instances of foreign content between the anchors: the clicked
    /// glyph belongs to the `before`-th instance after the left anchor, with
    /// `after` instances following it up to the right anchor. An instance is a
    /// run of glyphs matching `member` that advance through one source, so that
    /// `$ind ind$` yields two instances.
    fn ordinal(&self, member: impl Fn(usize, &FlatGlyph) -> bool) -> Ordinal {
        let Some(index) = self.index else {
            return Ordinal::default();
        };
        let glyphs = &self.flat.glyphs;
        let (start, end) = self.range();

        let mut instances = 0usize;
        let mut clicked = 0;
        let mut prev: Option<(&FlatGlyph, Option<usize>)> = None;
        for (i, glyph) in glyphs.iter().enumerate().take(end).skip(start) {
            if !member(i, glyph) {
                prev = None;
                continue;
            }
            let pos = self.position(glyph);
            let continues = prev.is_some_and(|(p, p_pos)| {
                p.span.id() == glyph.span.id()
                    && if glyph.span.is_detached() {
                        p.item == glyph.item && p.offset < glyph.offset
                    } else {
                        p_pos.zip(pos).is_some_and(|(a, b)| a < b)
                    }
            });
            if !continues {
                instances += 1;
            }
            if i == index {
                clicked = instances.saturating_sub(1);
            }
            prev = Some((glyph, pos));
        }

        Ordinal {
            before: clicked,
            after: instances.saturating_sub(clicked + 1),
        }
    }

    /// The position of a traceable glyph in its source.
    fn position(&self, glyph: &FlatGlyph) -> Option<usize> {
        let source = self.world.source(glyph.span.id()?).ok()?;
        Some(source.find(glyph.span)?.offset() + glyph.offset as usize)
    }

    /// Finds the identifier matching `pred` between the anchors in the source,
    /// picking the one at the clicked glyph's ordinal.
    fn between(
        &self,
        pred: &dyn Fn(&LinkedNode) -> bool,
        ordinal: Ordinal,
    ) -> Option<LinkedNode<'s>> {
        let found = self.idents_between(pred)?;
        self.pick(found.into_iter().map(|(_, ident)| ident).collect(), ordinal)
    }

    /// Collects the identifiers matching `pred` between the anchors in the
    /// source, with their positions.
    fn idents_between(
        &self,
        pred: &dyn Fn(&LinkedNode) -> bool,
    ) -> Option<Vec<(usize, LinkedNode<'s>)>> {
        let (lo, hi) = self.between_range()?;
        let mut found = Vec::new();
        collect_idents(
            &LinkedNode::new(self.source.root()),
            lo..hi,
            pred,
            &mut found,
        );
        Some(
            found
                .into_iter()
                .map(|ident| (ident.offset(), ident))
                .collect(),
        )
    }

    /// The source range between the anchors, unless the only anchor is on
    /// another line.
    fn between_range(&self) -> Option<(usize, usize)> {
        if self.remote {
            return None;
        }
        let lo = self.left.map_or(0, |a| a.cursor + 1);
        let hi = self.right.map_or(self.source.text().len(), |a| a.cursor);
        (lo < hi).then_some((lo, hi))
    }

    /// Picks the candidate, in source order, at the clicked glyph's ordinal.
    fn pick(&self, mut found: Vec<LinkedNode<'s>>, ordinal: Ordinal) -> Option<LinkedNode<'s>> {
        let last = found.len().checked_sub(1)?;
        let pick = match (self.left, self.right) {
            (None, Some(_)) => last.saturating_sub(ordinal.after),
            _ => ordinal.before.min(last),
        };
        Some(found.swap_remove(pick))
    }

    /// Finds the innermost call wrapping an anchor whose callee matches
    /// `pred`, and returns the callee.
    fn wrapping_call(&self, pred: &dyn Fn(&LinkedNode) -> bool) -> Option<LinkedNode<'s>> {
        let mut best: Option<(usize, LinkedNode<'s>)> = None;
        for anchor in [self.left, self.right].into_iter().flatten() {
            let mut node = anchor.node.parent().cloned();
            while let Some(current) = node {
                if is_call(&current)
                    && let Some(callee) = current.children().next()
                    && is_use(&callee)
                    && pred(&callee)
                {
                    let len = current.range().len();
                    if best.as_ref().is_none_or(|(best_len, _)| len < *best_len) {
                        best = Some((len, callee));
                    }
                    break;
                }
                node = current.parent().cloned();
            }
        }
        best.map(|(_, callee)| callee)
    }
}

#[derive(Default, Clone, Copy)]
struct Ordinal {
    before: usize,
    after: usize,
}

/// The sources a file imports at its top level.
fn imported_sources(world: &LspWorld, source: &Source) -> Vec<Source> {
    source
        .root()
        .children()
        .filter_map(|node| node.cast::<ast::ModuleImport>())
        .filter_map(|import| find_source_by_expr(world, source.id(), import.source()))
        .collect()
}

/// Whether the node lies in a `let` binding.
fn in_binding(node: &LinkedNode) -> bool {
    std::iter::successors(Some(node.clone()), |n| n.parent().cloned())
        .any(|n| n.kind() == SyntaxKind::LetBinding)
}

/// The names of the `let` bindings enclosing the node, innermost first.
fn binding_chain(node: &LinkedNode) -> Vec<String> {
    let mut chain = Vec::new();
    let mut current = Some(node.clone());
    while let Some(node) = current {
        if let Some(binding) = node.cast::<ast::LetBinding>() {
            chain.extend(
                binding
                    .kind()
                    .bindings()
                    .iter()
                    .map(|ident| ident.get().to_string()),
            );
        }
        current = node.parent().cloned();
    }
    chain
}

/// The names of the top-level bindings of a file that use any of `names`,
/// directly or through other top-level bindings, excluding `names`.
fn top_level_users(source: &Source, names: &[String]) -> HashSet<String> {
    // The names each top-level binding introduces and the names it reads.
    let bindings = LinkedNode::new(source.root())
        .children()
        .filter_map(|node| {
            let binding = node.cast::<ast::LetBinding>()?;
            let bound = binding
                .kind()
                .bindings()
                .iter()
                .map(|ident| ident.get().to_string())
                .collect::<Vec<_>>();
            let mut read = HashSet::new();
            collect_reads(&node, &mut read);
            Some((bound, read))
        })
        .collect::<Vec<_>>();

    let mut used: HashSet<String> = names.iter().cloned().collect();
    loop {
        let before = used.len();
        for (bound, read) in &bindings {
            if bound.iter().any(|name| !used.contains(name))
                && read.iter().any(|name| used.contains(name))
            {
                used.extend(bound.iter().cloned());
            }
        }
        if used.len() == before {
            break;
        }
    }
    for name in names {
        used.remove(name);
    }
    used
}

/// Collects the names of the variables read under the node.
fn collect_reads(node: &LinkedNode, out: &mut HashSet<String>) {
    for child in node.children() {
        if is_use(&child) {
            out.insert(child.leaf_text().to_string());
        }
        collect_reads(&child, out);
    }
}

/// Whether the identifier reads a variable, rather than e.g. naming a binding,
/// a parameter, or a field.
fn is_use(node: &LinkedNode) -> bool {
    if !matches!(node.kind(), SyntaxKind::Ident | SyntaxKind::MathIdent) {
        return false;
    }
    let Some(parent) = node.parent() else {
        return true;
    };
    let is = |expr: Option<ast::Expr>| expr.is_some_and(|expr| expr.span() == node.span());
    match parent.kind() {
        // The value of `let x = y`, not the name.
        SyntaxKind::LetBinding => is(parent.cast::<ast::LetBinding>().and_then(|b| b.init())),
        // The body of `let f(x) = y`, not the name.
        SyntaxKind::Closure => is(parent.cast::<ast::Closure>().map(|c| c.body())),
        // The target of `x.y`, not the field.
        SyntaxKind::FieldAccess => is(parent.cast::<ast::FieldAccess>().map(|f| f.target())),
        // The iterable of `for x in y`, not the pattern.
        SyntaxKind::ForLoop => is(parent.cast::<ast::ForLoop>().map(|f| f.iterable())),
        // The value of `x: y`, not the name.
        SyntaxKind::Named => is(parent.cast::<ast::Named>().map(|n| n.expr())),
        SyntaxKind::Params
        | SyntaxKind::ImportItemPath
        | SyntaxKind::RenamedImportItem
        | SyntaxKind::ModuleImport
        | SyntaxKind::Destructuring
        | SyntaxKind::DestructAssignment => false,
        _ => !std::iter::successors(Some(parent.clone()), |n| n.parent().cloned())
            .any(|n| n.kind() == SyntaxKind::Params),
    }
}

/// Maps a styled math letter, like the bold `𝐓` of `math.bold("Top")`, to its
/// plain Latin letter.
fn plain_letter(c: char) -> char {
    const LETTERLIKE: &[(char, char)] = &[
        ('ℬ', 'B'),
        ('ℰ', 'E'),
        ('ℱ', 'F'),
        ('ℋ', 'H'),
        ('ℐ', 'I'),
        ('ℒ', 'L'),
        ('ℳ', 'M'),
        ('ℛ', 'R'),
        ('ℯ', 'e'),
        ('ℊ', 'g'),
        ('ℴ', 'o'),
        ('ℎ', 'h'),
        ('ℂ', 'C'),
        ('ℍ', 'H'),
        ('ℕ', 'N'),
        ('ℙ', 'P'),
        ('ℚ', 'Q'),
        ('ℝ', 'R'),
        ('ℤ', 'Z'),
        ('ℭ', 'C'),
        ('ℌ', 'H'),
        ('ℑ', 'I'),
        ('ℜ', 'R'),
        ('ℨ', 'Z'),
    ];
    // The Mathematical Alphanumeric Symbols block starts with styles of 52
    // Latin letters each, from bold `𝐀` to monospace `𝚣`.
    match c as u32 {
        cp @ 0x1D400..=0x1D6A3 => {
            let i = ((cp - 0x1D400) % 52) as u8;
            char::from(if i < 26 { b'A' + i } else { b'a' + i - 26 })
        }
        _ => LETTERLIKE
            .iter()
            .find(|(styled, _)| *styled == c)
            .map_or(c, |(_, plain)| *plain),
    }
}

/// Whether the node is a call, in code or in math.
fn is_call(node: &LinkedNode) -> bool {
    matches!(node.kind(), SyntaxKind::FuncCall | SyntaxKind::MathCall)
}

/// The call the identifier is the callee of.
fn callee_call<'s>(ident: &LinkedNode<'s>) -> Option<LinkedNode<'s>> {
    let parent = ident.parent()?;
    (is_call(parent)
        && parent
            .children()
            .next()
            .is_some_and(|first| first.range() == ident.range()))
    .then(|| parent.clone())
}

/// Finds the first node in `range` matching `pred`.
fn find_node<'s>(
    node: &LinkedNode<'s>,
    range: &Range<usize>,
    pred: &dyn Fn(&LinkedNode) -> bool,
    found: &mut Option<LinkedNode<'s>>,
) {
    for child in node.children() {
        if found.is_some() {
            return;
        }
        let child_range = child.range();
        if child_range.end <= range.start || child_range.start >= range.end {
            continue;
        }
        if range.contains(&child_range.start) && pred(&child) {
            *found = Some(child.clone());
            return;
        }
        find_node(&child, range, pred, found);
    }
}

/// Collects the identifiers in `range` that read a variable and match
/// `pred`.
fn collect_idents<'s>(
    node: &LinkedNode<'s>,
    range: Range<usize>,
    pred: &dyn Fn(&LinkedNode) -> bool,
    out: &mut Vec<LinkedNode<'s>>,
) {
    collect_nodes(node, range, &|node| is_use(node) && pred(node), out);
}

/// Collects the nodes in `range` matching `pred`, in source order.
fn collect_nodes<'s>(
    node: &LinkedNode<'s>,
    range: Range<usize>,
    pred: &dyn Fn(&LinkedNode) -> bool,
    out: &mut Vec<LinkedNode<'s>>,
) {
    for child in node.children() {
        let child_range = child.range();
        if child_range.end <= range.start || child_range.start >= range.end {
            continue;
        }
        if range.contains(&child_range.start) && pred(&child) {
            out.push(child.clone());
        }
        collect_nodes(&child, range.clone(), pred, out);
    }
}
