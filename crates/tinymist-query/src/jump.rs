//! Jumping from and to source and the rendered document.

use std::{num::NonZeroUsize, ops::Range};

use tinymist_project::LspWorld;
use tinymist_std::typst::{TypstDocument, TypstPagedDocument};
use tinymist_world::{debug_loc::SourceSpanOffset, vfs::WorkspaceResolver};
use typst::{
    World,
    introspection::PagedPosition as Position,
    layout::{Frame, FrameItem, Point, Size},
    syntax::{LinkedNode, Side, Source, Span, SyntaxKind},
    visualize::Geometry,
};

use use_site::UseSites;

mod use_site;

/// Finds a span range from a clicked physical position in a rendered paged
/// document.
///
/// Some hits can't be traced back to where the user wrote them: a glyph with a
/// detached span (e.g. `sym.arrow.r` wrapped in `math.class` inside a `#let`),
/// or a background drawn by a package (e.g. the frame of a theorem block).
/// Instead of falling through to whatever lies beneath such a hit, the click
/// snaps to the nearest glyph that can be traced, so that it lands in the
/// user's document rather than in a package's source.
///
/// Content a document pulls in from elsewhere, such as `$ind$` for
/// `#let ind = math.bold([1])` in a preamble, or `$Var$` for
/// `#let Var = math.op("Var")`, resolves to where the document uses it rather
/// than to where it is defined. See [`use_site`] for how the use is found.
pub fn jump_from_click(
    world: &LspWorld,
    frame: &Frame,
    click: Point,
) -> Option<(SourceSpanOffset, SourceSpanOffset)> {
    let sites = UseSites::new(world, frame);
    match click_hit(world, &sites, frame, Point::zero(), click) {
        ClickHit::Found(range) => Some(range),
        ClickHit::Untraceable | ClickHit::Missed => None,
    }
}

/// The outcome of hit-testing a click against a frame.
enum ClickHit {
    /// The click resolved to a span range.
    Found((SourceSpanOffset, SourceSpanOffset)),
    /// The click hit an item that can't be traced back to the user's source,
    /// and no traceable glyph was found nearby.
    Untraceable,
    /// The click hit nothing.
    Missed,
}

/// Hit-tests a click against a frame placed at `origin` on the page, with
/// `click` relative to the frame.
fn click_hit(
    world: &LspWorld,
    sites: &UseSites,
    frame: &Frame,
    origin: Point,
    click: Point,
) -> ClickHit {
    // Try to find a link first.
    for (pos, item) in frame.items() {
        if let FrameItem::Link(_dest, size) = item
            && is_in_rect(*pos, *size, click)
        {
            // todo: url reaction
            return ClickHit::Missed;
        }
    }

    // If there's no link, search for a jump target.
    for &(mut pos, ref item) in frame.items().rev() {
        match item {
            FrameItem::Group(group) => {
                // TODO: Handle transformation.
                match click_hit(world, sites, &group.frame, origin + pos, click - pos) {
                    ClickHit::Found(range) => return ClickHit::Found(range),
                    ClickHit::Untraceable => return snap_to_nearest_glyph(world, frame, click),
                    ClickHit::Missed => {}
                }
            }

            FrameItem::Text(text) => {
                for glyph in &text.glyphs {
                    let width = glyph.x_advance.at(text.size);
                    if is_in_rect(
                        Point::new(pos.x, pos.y - text.size),
                        Size::new(width, text.size),
                        click,
                    ) {
                        let (span, offset) = glyph.span;
                        let center =
                            origin + Point::new(pos.x + width / 2.0, pos.y - text.size / 2.0);
                        if let Some(site) = sites.of_glyph(span, offset, center) {
                            return ClickHit::Found((site, site));
                        }
                        if span.is_detached() {
                            return snap_to_nearest_glyph(world, frame, click);
                        }

                        let after = (click.x - pos.x) > width / 2.0;
                        let len = glyph.range().len();
                        return match glyph_span_offset(world, span, offset, len, after) {
                            Some(offset) => ClickHit::Found((offset, offset)),
                            None => ClickHit::Missed,
                        };
                    }

                    pos.x += width;
                }
            }

            FrameItem::Shape(shape, span) => {
                let Geometry::Rect(size) = shape.geometry else {
                    continue;
                };
                if is_in_rect(pos, size, click) {
                    let center = origin + pos + size.to_point() / 2.0;
                    if let Some(site) = sites.of_area(*span, center) {
                        return ClickHit::Found((site, site));
                    }
                    if !is_user_span(*span) {
                        return snap_to_nearest_glyph(world, frame, click);
                    }
                    let span = (*span).into();
                    return ClickHit::Found((span, span));
                }
            }

            FrameItem::Image(_, size, span) if is_in_rect(pos, *size, click) => {
                let center = origin + pos + size.to_point() / 2.0;
                if let Some(site) = sites.of_area(*span, center) {
                    return ClickHit::Found((site, site));
                }
                if !is_user_span(*span) {
                    return snap_to_nearest_glyph(world, frame, click);
                }
                let span = (*span).into();
                return ClickHit::Found((span, span));
            }

            _ => {}
        }
    }

    ClickHit::Missed
}

/// Whether the span points into a file of the user's project rather than into
/// a package or nowhere.
fn is_user_span(span: Span) -> bool {
    span.id()
        .is_some_and(|id| !WorkspaceResolver::is_package_file(id))
}

/// Resolves the position of a glyph in its source, placing the cursor after the
/// glyph if `after` is set and the glyph comes from literal text.
fn glyph_span_offset(
    world: &LspWorld,
    span: Span,
    offset: u16,
    len: usize,
    after: bool,
) -> Option<SourceSpanOffset> {
    let source = world.source(span.id()?).ok()?;
    let node = source.find(span)?;
    let mut offset = offset as usize;
    if after && matches!(node.kind(), SyntaxKind::Text | SyntaxKind::MathText) {
        offset += len;
    }

    Some(SourceSpanOffset { span, offset })
}

/// A traceable glyph near a click.
struct NearestGlyph {
    /// Whether the glyph comes from a package, which makes it a worse target
    /// than any glyph of the user's project.
    in_package: bool,
    /// The distance from the click to the glyph's box, in points.
    distance: f64,
    /// Whether the glyph lies left of the click.
    left_of_click: bool,
    span: Span,
    offset: u16,
    len: usize,
}

impl NearestGlyph {
    fn is_better_than(&self, other: &Self) -> bool {
        (self.in_package, self.distance) < (other.in_package, other.distance)
    }
}

/// Resolves the click to the traceable glyph in `frame` nearest to it,
/// preferring glyphs of the user's project over glyphs of packages.
fn snap_to_nearest_glyph(world: &LspWorld, frame: &Frame, click: Point) -> ClickHit {
    let mut nearest = None;
    find_nearest_glyph(frame, click, &mut nearest);

    let Some(glyph) = nearest else {
        return ClickHit::Untraceable;
    };
    let offset = glyph_span_offset(
        world,
        glyph.span,
        glyph.offset,
        glyph.len,
        glyph.left_of_click,
    );
    match offset {
        Some(offset) => ClickHit::Found((offset, offset)),
        None => ClickHit::Untraceable,
    }
}

fn find_nearest_glyph(frame: &Frame, click: Point, nearest: &mut Option<NearestGlyph>) {
    for &(mut pos, ref item) in frame.items() {
        match item {
            FrameItem::Group(group) => {
                // TODO: Handle transformation.
                find_nearest_glyph(&group.frame, click - pos, nearest);
            }
            FrameItem::Text(text) => {
                for glyph in &text.glyphs {
                    let width = glyph.x_advance.at(text.size);
                    let (span, offset) = glyph.span;
                    if let Some(id) = span.id() {
                        let (x0, x1) = (pos.x.to_pt(), (pos.x + width).to_pt());
                        let (y0, y1) = ((pos.y - text.size).to_pt(), pos.y.to_pt());
                        let (cx, cy) = (click.x.to_pt(), click.y.to_pt());
                        let dx = (x0 - cx).max(cx - x1).max(0.0);
                        let dy = (y0 - cy).max(cy - y1).max(0.0);

                        let candidate = NearestGlyph {
                            in_package: WorkspaceResolver::is_package_file(id),
                            distance: dx.hypot(dy),
                            left_of_click: x1 <= cx,
                            span,
                            offset,
                            len: glyph.range().len(),
                        };
                        if nearest
                            .as_ref()
                            .is_none_or(|best| candidate.is_better_than(best))
                        {
                            *nearest = Some(candidate);
                        }
                    }

                    pos.x += width;
                }
            }
            _ => {}
        }
    }
}

/// Finds the output location in the document for a cursor position.
pub fn jump_from_cursor(document: &TypstDocument, source: &Source, cursor: usize) -> Vec<Position> {
    jump_from_cursor_(document, source, cursor).unwrap_or_default()
}

/// Finds the output location in the document for a cursor position.
fn jump_from_cursor_(
    document: &TypstDocument,
    source: &Source,
    cursor: usize,
) -> Option<Vec<Position>> {
    let TypstDocument::Paged(paged_doc) = document else {
        return None;
    };

    let root = LinkedNode::new(source.root());
    let interesting_spans = source_interest_spans(&root, cursor)?;
    RenderedTarget::select_from_document(paged_doc, &interesting_spans).positions()
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum SearchDirection {
    Prev,
    Next,
}

struct LeafSearch<'a> {
    next: Option<LinkedNode<'a>>,
    direction: SearchDirection,
    equation_range: Range<usize>,
}

impl<'a> LeafSearch<'a> {
    fn from_neighbor(anchor: Option<&LinkedNode<'a>>, direction: SearchDirection) -> Option<Self> {
        let anchor = anchor?;
        let equation_range = equation_ancestor(anchor)?.range();
        Some(Self {
            next: neighbor_leaf(anchor, direction),
            direction,
            equation_range,
        })
    }

    fn next(&mut self) -> Option<LinkedNode<'a>> {
        let leaf = self.next.take()?;
        if !is_in_range(&leaf, &self.equation_range) {
            return None;
        }

        self.next = neighbor_leaf(&leaf, self.direction);
        Some(leaf)
    }
}

struct InterestSpans {
    // Sorted by span for lookup. The usize keeps the original search priority.
    lookup: Vec<(Span, usize)>,
}

impl InterestSpans {
    fn new(mut unsure: Vec<Span>, confident: Option<Span>) -> Option<Self> {
        if let Some(confident) = confident {
            unsure.push(confident);
        }

        let mut lookup = unsure
            .into_iter()
            .enumerate()
            .map(|(priority, span)| (span, priority))
            .collect::<Vec<_>>();

        if lookup.is_empty() {
            return None;
        }

        lookup.sort_by_key(|(span, priority)| (span.into_raw(), *priority));
        lookup.dedup_by(|(span, _), (previous, _)| *span == *previous);

        Some(Self { lookup })
    }

    fn priority_of(&self, span: Span) -> Option<usize> {
        let idx = self
            .lookup
            .binary_search_by_key(&span.into_raw(), |(interest, _)| interest.into_raw())
            .ok()?;
        let (interest, priority) = self.lookup[idx];
        (interest == span).then_some(priority)
    }
}

fn source_interest_spans(root: &LinkedNode, cursor: usize) -> Option<InterestSpans> {
    let mut collector = InterestCollector::default();

    let before = root.leaf_at(cursor, Side::Before);
    let after = root.leaf_at(cursor, Side::After);
    collector.search_outward(cursor, before.as_ref(), after.as_ref());

    collector.finish()
}

#[derive(Default)]
struct InterestCollector {
    unsure: Vec<Span>,
    confident: Option<Span>,
}

impl InterestCollector {
    fn visit(&mut self, node: &LinkedNode) {
        match source_target_class(node) {
            SourceTargetClass::Confident(span) => self.confident = Some(span),
            SourceTargetClass::Unsure(span) => self.unsure.push(span),
            SourceTargetClass::Impossible => {}
        }
    }

    fn search_outward<'a>(
        &mut self,
        cursor: usize,
        before: Option<&LinkedNode<'a>>,
        after: Option<&LinkedNode<'a>>,
    ) {
        // case: cursor is in the middle of a leaf, so both sides are the same leaf
        if same_leaf(before, after) {
            let Some(anchor) = before else {
                return;
            };
            self.visit(anchor);
            if self.is_done() {
                return;
            }

            let range = anchor.range();
            let midpoint = range.start + (range.len() / 2);
            let (first_direction, second_direction) = if cursor <= midpoint {
                (SearchDirection::Prev, SearchDirection::Next)
            } else {
                (SearchDirection::Next, SearchDirection::Prev)
            };

            let mut first_search = LeafSearch::from_neighbor(Some(anchor), first_direction);
            let mut second_search = LeafSearch::from_neighbor(Some(anchor), second_direction);
            self.search_alternating(&mut first_search, &mut second_search);
            return;
        }

        if let Some(before) = before {
            self.visit(before);
        }
        if self.is_done() {
            return;
        }

        if let Some(after) = after {
            self.visit(after);
        }
        if self.is_done() {
            return;
        }

        let mut prev_search = LeafSearch::from_neighbor(before.or(after), SearchDirection::Prev);
        let mut next_search = LeafSearch::from_neighbor(after.or(before), SearchDirection::Next);
        self.search_alternating(&mut prev_search, &mut next_search);
    }

    fn search_alternating(
        &mut self,
        first: &mut Option<LeafSearch<'_>>,
        second: &mut Option<LeafSearch<'_>>,
    ) {
        while !self.is_done() {
            let visited_first = self.visit_next(first);

            if self.is_done() {
                break;
            }

            let visited_second = self.visit_next(second);

            if !visited_first && !visited_second {
                break;
            }
        }
    }

    fn visit_next(&mut self, search: &mut Option<LeafSearch<'_>>) -> bool {
        if let Some(leaf) = search.as_mut().and_then(LeafSearch::next) {
            self.visit(&leaf);
            true
        } else {
            false
        }
    }

    fn is_done(&self) -> bool {
        self.confident.is_some()
    }

    fn finish(self) -> Option<InterestSpans> {
        InterestSpans::new(self.unsure, self.confident)
    }
}

enum SourceTargetClass {
    Confident(Span),
    Unsure(Span),
    Impossible,
}

fn source_target_class(node: &LinkedNode) -> SourceTargetClass {
    if node.kind() == SyntaxKind::Text {
        return SourceTargetClass::Confident(node.span());
    }

    let Some(equation) = equation_ancestor(node) else {
        return SourceTargetClass::Impossible;
    };

    if !is_in_range(node, &equation.range()) {
        return SourceTargetClass::Impossible;
    }

    if let Some(field_access) = math_field_access_ancestor(node) {
        return math_target_class(&field_access);
    }

    math_target_class(node)
}

fn math_target_class(node: &LinkedNode) -> SourceTargetClass {
    use SyntaxKind::*;

    match node.kind() {
        MathText | MathFieldAccess | MathShorthand | Escape | Plus | Minus | Star | Eq | EqEq
        | ExclEq | Lt | LtEq | Gt | GtEq | Dots | Arrow => {
            SourceTargetClass::Confident(node.span())
        }
        MathIdent | MathPrimes | Str | LeftParen | RightParen | LeftBrace | RightBrace => {
            SourceTargetClass::Unsure(node.span())
        }
        _ => SourceTargetClass::Impossible,
    }
}

fn equation_ancestor<'a>(node: &LinkedNode<'a>) -> Option<LinkedNode<'a>> {
    std::iter::successors(Some(node), |node| node.parent())
        .find(|node| node.kind() == SyntaxKind::Equation)
        .cloned()
}

fn math_field_access_ancestor<'a>(node: &LinkedNode<'a>) -> Option<LinkedNode<'a>> {
    std::iter::successors(Some(node), |node| node.parent())
        .take_while(|node| node.kind() != SyntaxKind::Equation)
        .filter(|node| node.kind() == SyntaxKind::MathFieldAccess)
        .last()
        .cloned()
}

fn is_in_range(node: &LinkedNode, range: &Range<usize>) -> bool {
    let node_range = node.range();
    range.start <= node_range.start && node_range.end <= range.end
}

fn same_leaf(left: Option<&LinkedNode>, right: Option<&LinkedNode>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.span() == right.span() && left.range() == right.range(),
        (None, None) => true,
        _ => false,
    }
}

fn neighbor_leaf<'a>(node: &LinkedNode<'a>, direction: SearchDirection) -> Option<LinkedNode<'a>> {
    match direction {
        SearchDirection::Prev => node.prev_leaf(),
        SearchDirection::Next => node.next_leaf(),
    }
}

#[derive(Default)]
struct RenderedTarget {
    span: Option<Span>,
    positions: Vec<Position>,
    priority: Option<usize>,
}

impl RenderedTarget {
    fn select_from_document(
        document: &TypstPagedDocument,
        interesting_spans: &InterestSpans,
    ) -> Self {
        let mut target = Self::default();

        for (idx, page) in document.pages().iter().enumerate() {
            let Some(page_no) = NonZeroUsize::new(idx + 1) else {
                continue;
            };
            target.select_in_frame(&page.frame, page_no, Point::default(), interesting_spans);
        }

        target
    }

    fn positions(self) -> Option<Vec<Position>> {
        self.span?;
        Some(self.positions)
    }

    fn select_in_frame(
        &mut self,
        frame: &Frame,
        page: NonZeroUsize,
        origin: Point,
        interesting_spans: &InterestSpans,
    ) {
        for &(mut pos, ref item) in frame.items() {
            if self.priority == Some(0)
                && self.positions.iter().any(|position| position.page == page)
            {
                break;
            }

            let item_origin = origin + pos;

            match item {
                FrameItem::Group(group) => {
                    // TODO: Handle transformation.
                    self.select_in_frame(&group.frame, page, item_origin, interesting_spans);
                }
                FrameItem::Text(text) => {
                    pos += origin;
                    for glyph in &text.glyphs {
                        let span = glyph.span.0;
                        let priority = if self.priority == Some(0) {
                            (self.span == Some(span)).then_some(0)
                        } else {
                            interesting_spans.priority_of(span)
                        };
                        if let Some(priority) = priority {
                            self.consider_hit(span, priority, Position { page, point: pos });
                            if self.priority == Some(0) {
                                break;
                            }
                        }
                        pos.x += glyph.x_advance.at(text.size);
                        pos.y += glyph.y_advance.at(text.size);
                    }
                }
                _ => {}
            }
        }
    }

    fn consider_hit(&mut self, span: Span, priority: usize, position: Position) {
        match self.priority {
            Some(target_priority) if priority > target_priority => {}
            Some(target_priority) if priority == target_priority => {
                if self.span != Some(span) {
                    return;
                }
                if self
                    .positions
                    .iter()
                    .all(|existing| existing.page != position.page)
                {
                    self.positions.push(position);
                }
            }
            _ => {
                self.span = Some(span);
                self.positions = vec![position];
                self.priority = Some(priority);
            }
        }
    }
}

/// Whether a rectangle with the given size at the given position contains the
/// click position.
fn is_in_rect(pos: Point, size: Size, click: Point) -> bool {
    pos.x <= click.x && pos.x + size.x >= click.x && pos.y <= click.y && pos.y + size.y >= click.y
}

#[cfg(test)]
mod tests {
    use itertools::Itertools;

    use super::*;
    use crate::tests::*;
    use typst::{layout::Abs, syntax::FileId};

    #[test]
    fn rendered_target_keeps_source_priority_order() {
        let source = Source::detached("$ a b $");
        let root = LinkedNode::new(source.root());
        let leaf_span = |text: &str| {
            let offset = source.text().find(text).unwrap();
            root.leaf_at(offset, Side::After).unwrap().span()
        };

        let confident = leaf_span("a");
        let unsure = leaf_span("b");
        let interesting_spans = InterestSpans::new(vec![unsure], Some(confident)).unwrap();
        assert_eq!(interesting_spans.priority_of(unsure), Some(0));
        assert_eq!(interesting_spans.priority_of(confident), Some(1));

        let page = NonZeroUsize::new(1).unwrap();
        let mut target = RenderedTarget::default();
        target.consider_hit(
            confident,
            interesting_spans.priority_of(confident).unwrap(),
            Position {
                page,
                point: Point::default(),
            },
        );
        target.consider_hit(
            unsure,
            interesting_spans.priority_of(unsure).unwrap(),
            Position {
                page,
                point: Point::default(),
            },
        );

        assert_eq!(target.span, Some(unsure));
        assert!(target.positions().is_some());
    }

    #[test]
    fn source_interest_spans_prefers_near_side_inside_unsure_leaf() {
        let source = Source::detached("$ a quad b $");
        let root = LinkedNode::new(source.root());
        let leaf_span = |text: &str| {
            let offset = source.text().find(text).unwrap();
            root.leaf_at(offset, Side::After).unwrap().span()
        };

        let a = leaf_span("a");
        let quad = leaf_span("quad");
        let b = leaf_span("b");
        let quad_start = source.text().find("quad").unwrap();

        let left = source_interest_spans(&root, quad_start + 1).unwrap();
        assert_eq!(left.priority_of(quad), Some(0));
        assert_eq!(left.priority_of(a), Some(1));
        assert_eq!(left.priority_of(b), None);

        let right = source_interest_spans(&root, quad_start + 3).unwrap();
        assert_eq!(right.priority_of(quad), Some(0));
        assert_eq!(right.priority_of(b), Some(1));
        assert_eq!(right.priority_of(a), None);
    }

    #[test]
    fn source_interest_spans_keeps_rendered_math_ident_before_later_arrow() {
        let source = Source::detached("$ HH -> K $");
        let root = LinkedNode::new(source.root());
        let leaf_span = |text: &str| {
            let offset = source.text().find(text).unwrap();
            root.leaf_at(offset, Side::After).unwrap().span()
        };

        let hh = leaf_span("HH");
        let arrow = leaf_span("->");
        let hh_start = source.text().find("HH").unwrap();

        let before_hh = source_interest_spans(&root, hh_start).unwrap();
        assert_eq!(before_hh.priority_of(hh), Some(0));
        assert_eq!(before_hh.priority_of(arrow), Some(1));

        let inside_hh = source_interest_spans(&root, hh_start + 1).unwrap();
        assert_eq!(inside_hh.priority_of(hh), Some(0));
        assert_eq!(inside_hh.priority_of(arrow), Some(1));
    }

    #[test]
    fn source_interest_spans_uses_outer_math_field_access() {
        let source = Source::detached("$ triangle.small.l $");
        let root = LinkedNode::new(source.root());
        let leaf = |text: &str| {
            let offset = source.text().find(text).unwrap();
            root.leaf_at(offset, Side::After).unwrap()
        };
        let outer = root
            .children()
            .find(|node| node.kind() == SyntaxKind::Equation)
            .unwrap()
            .children()
            .find(|node| node.kind() == SyntaxKind::Math)
            .unwrap()
            .children()
            .find(|node| node.kind() == SyntaxKind::MathFieldAccess)
            .unwrap();

        let triangle = leaf("triangle");
        let small = leaf("small");
        let l = leaf("l");

        assert_eq!(
            math_field_access_ancestor(&triangle).unwrap().span(),
            outer.span()
        );
        assert_eq!(
            math_field_access_ancestor(&small).unwrap().span(),
            outer.span()
        );
        assert_eq!(math_field_access_ancestor(&l).unwrap().span(), outer.span());

        let cursor = source.text().find("triangle").unwrap() + 1;
        let spans = source_interest_spans(&root, cursor).unwrap();
        assert_eq!(spans.priority_of(outer.span()), Some(0));
    }

    #[test]
    fn test() {
        snapshot_testing("jump_from_cursor", &|ctx, path| {
            let source = ctx.source_by_path(&path).unwrap();
            let document = ctx.success_doc().unwrap();

            let cursors = find_test_range_(&source);

            let results = cursors
                .map(|cursor| {
                    let points = jump_from_cursor(document, &source, cursor);

                    if points.is_empty() {
                        return "nothing".to_string();
                    }

                    points
                        .iter()
                        .map(|pos| {
                            let page = pos.page.get();
                            let point = pos.point;
                            format!("{page},{:.3}pt,{:.3}pt", point.x.to_pt(), point.y.to_pt())
                        })
                        .join(";")
                })
                .join("\n");

            with_settings!({
                description => format!("Jump cursor on {})", make_range_annotation(&source)),
            }, {
                assert_snapshot!(results);
            })
        });
    }

    #[test]
    fn click_on_foreign_content_jumps_to_its_use() {
        snapshot_testing("jump_from_click_use_site", &|ctx, path| {
            let source = ctx.source_by_path(&path).unwrap();
            let TypstDocument::Paged(doc) = ctx.success_doc().unwrap() else {
                panic!("expected a paged document");
            };
            let frame = &doc.pages()[0].frame;

            let mut clicks = vec![];
            foreign_items(frame, source.id(), Point::zero(), &mut clicks);
            let results = clicks
                .into_iter()
                .map(|(what, click)| {
                    let landing = jump_from_click(ctx.world(), frame, click)
                        .map(|(start, _)| describe_landing(ctx.world(), start))
                        .unwrap_or_else(|| "nothing".into());
                    format!("{what} -> {landing}")
                })
                .join("\n");

            assert_snapshot!(results);
        });
    }

    /// Collects the centers of the glyphs and shapes that don't come from
    /// `home`, labeled by what they show.
    fn foreign_items(frame: &Frame, home: FileId, origin: Point, out: &mut Vec<(String, Point)>) {
        for &(pos, ref item) in frame.items() {
            let mut pos = origin + pos;
            match item {
                FrameItem::Group(group) => foreign_items(&group.frame, home, pos, out),
                FrameItem::Text(text) => {
                    for glyph in &text.glyphs {
                        let width = glyph.x_advance.at(text.size);
                        if glyph.span.0.id() != Some(home) {
                            let shown = &text.text[glyph.range()];
                            let center = Point::new(pos.x + width / 2.0, pos.y - text.size / 2.0);
                            out.push((format!("glyph {shown:?}"), center));
                        }
                        pos.x += width;
                    }
                }
                FrameItem::Shape(shape, span) if span.id() != Some(home) => {
                    // Near the corner, since text may cover the center.
                    if let Geometry::Rect(size) = shape.geometry {
                        let inset =
                            Point::new(size.x.min(Abs::pt(1.0)), size.y.min(Abs::pt(1.0))) / 2.0;
                        out.push(("shape".into(), pos + inset));
                    }
                }
                _ => {}
            }
        }
    }

    /// Shows the line of the landing position, with `‸` marking the cursor.
    fn describe_landing(world: &LspWorld, at: SourceSpanOffset) -> String {
        let Some(id) = at.span.id() else {
            return "detached".into();
        };
        let source = world.source(id).unwrap();
        let cursor = source.find(at.span).unwrap().offset() + at.offset;
        let text = source.text();
        let start = text[..cursor].rfind('\n').map_or(0, |i| i + 1);
        let end = text[cursor..].find('\n').map_or(text.len(), |i| cursor + i);
        let path = id.vpath().get_with_slash();
        format!("{path}: {}‸{}", &text[start..cursor], &text[cursor..end])
    }

    /// Finds the center of the first glyph with a detached span.
    fn detached_glyph_center(frame: &Frame) -> Option<Point> {
        for &(mut pos, ref item) in frame.items() {
            match item {
                FrameItem::Group(group) => {
                    if let Some(center) = detached_glyph_center(&group.frame) {
                        return Some(center + pos);
                    }
                }
                FrameItem::Text(text) => {
                    for glyph in &text.glyphs {
                        let width = glyph.x_advance.at(text.size);
                        if glyph.span.0.is_detached() {
                            return Some(Point::new(pos.x + width / 2.0, pos.y - text.size / 2.0));
                        }
                        pos.x += width;
                    }
                }
                _ => {}
            }
        }
        None
    }

    #[test]
    fn click_on_untraceable_glyph_jumps_to_its_use() {
        snapshot_testing("jump_from_click", &|ctx, path| {
            let source = ctx.source_by_path(&path).unwrap();
            let TypstDocument::Paged(doc) = ctx.success_doc().unwrap() else {
                panic!("expected a paged document");
            };
            let frame = &doc.pages()[0].frame;

            let click = detached_glyph_center(frame).expect("a glyph with a detached span");
            let (start, _) = jump_from_click(ctx.world(), frame, click).expect("a jump target");

            assert_eq!(start.span.id(), Some(source.id()));
            let node = source.find(start.span).unwrap();
            assert_eq!(&source.text()[node.range()], "to");
        });
    }
}
