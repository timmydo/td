//! Page scrolling by a script. Group pieces by containing block so an
//! inline interrupted by a block visits its border but none of its lines.
use super::*;

/// Containing geometry, enclosing element's rank, line and fragment.
/// Replaced fragments follow text, then the decorated inline rectangles.
/// NONE for a line denotes a block, with its geometry index instead.
pub(super) type Piece = (u32, u32, u32, u32);

pub(super) fn index(
    styled: &Styled,
    layout: &Layout,
    node_geometry: &[u32],
    parents: &[u32],
    memory: &Budget,
    cancel: &AtomicBool,
) -> Result<BudgetVec<Piece>, Error> {
    let tree = styled.tree();
    let mut pieces = BudgetVec::new(memory)?;
    if !tree.scripting {
        return Ok(pieces);
    }
    let mut steps = 0usize;
    let mut add = |flow: u32, node: NodeId, own: bool, line: u32, at: usize| -> Result<(), Error> {
        if steps.is_multiple_of(WALK_INTERVAL) && cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        steps += 1;
        let owner = if own {
            node
        } else if let Some(parent) = tree.document().node(node).and_then(|n| n.parent()) {
            parent
        } else {
            return Ok(());
        };
        // An enclosing block contributes its own border instead.
        if node_geometry.get(owner.index()) == Some(&NONE) {
            pieces.try_push((
                flow,
                tree.rank(owner),
                line,
                u32::try_from(at).unwrap_or(NONE),
            ))?;
        }
        Ok(())
    };
    for (at, g) in layout.boxes.iter().enumerate() {
        if !styled.styled().is_float(g)
            && !styled
                .style(g.style)
                .is_some_and(|s| matches!(keyword(s, Property::Position), "absolute" | "fixed"))
        {
            let flow = parents.get(at).copied().unwrap_or(NONE);
            add(flow, g.node, g.pseudo.is_some(), NONE, at)?;
        }
    }
    for (number, line) in layout.lines.iter().enumerate() {
        let block = line.block().and_then(|b| styled.node_of(b.index()));
        // A block pseudo-element contributes its border only. Its text
        // cannot itself be the target of a DOM scroll request.
        if block.is_some_and(|b| b.pseudo.is_some()) {
            continue;
        }
        let flow = block
            .and_then(|b| node_geometry.get(b.node.index()))
            .copied()
            .unwrap_or(NONE);
        let number = u32::try_from(number).unwrap_or(NONE);
        for (at, text) in line.fragments.iter().enumerate() {
            add(flow, text.node, text.generated, number, at)?;
        }
        for (at, item) in line.replaced.iter().enumerate() {
            if !item.atomic {
                add(flow, item.node, true, number, line.fragments.len() + at)?;
            }
        }
        let first = line.fragments.len() + line.replaced.len();
        for (at, piece) in line.inlines().iter().enumerate() {
            if let Some(b) = styled.styled().box_node(piece.id) {
                add(flow, b.node, true, number, first + at)?;
            }
        }
    }
    pieces.sort_unstable();
    Ok(pieces)
}

impl Laid {
    /// The page-relative border to reveal for a script. A fixed target
    /// stays in place unless this view scrolls fixed boxes too.
    pub fn scroll_target<E>(
        &self,
        node: NodeId,
        fixed_scrolls: bool,
        mut visit: impl FnMut() -> Result<(), E>,
    ) -> Result<Option<Rect>, E> {
        let stays = |at| !fixed_scrolls && self.pinned(at);
        let border = |at| {
            let mut rect = self.geometry(at)?.border;
            let (dx, dy) = self.border_motion(at);
            rect.x -= dx;
            rect.y -= dy;
            Some(rect)
        };
        if let Some(at) = self.geometry_of(node) {
            return Ok(if stays(at) { None } else { border(at) });
        }
        let tree = self.tree();
        if self.styled.box_of(node).is_none() {
            return Ok(None);
        }
        let start = tree.rank(node);
        let end = tree.rank(tree.last_within(node));
        // Walk at most the document depth, as for the subtree's end.
        let mut ancestor = node;
        let mut flow = None;
        while let Some(parent) = tree.document().node(ancestor).and_then(|n| n.parent()) {
            if let Some(at) = self.geometry_of(parent) {
                flow = Some(at);
                break;
            }
            ancestor = parent;
        }
        if flow.is_some_and(stays) {
            return Ok(None);
        }
        let (dx, dy) = self.motion(flow);
        let key = flow.unwrap_or(NONE);
        let pieces = &self.scroll_pieces;
        let first = pieces.partition_point(|&(block, rank, _, _)| (block, rank) < (key, start));
        let last = pieces.partition_point(|&(block, rank, _, _)| (block, rank) <= (key, end));
        let mut bounds = Bounds::default();
        for &(_, _, number, at) in pieces.get(first..last).unwrap_or_default() {
            visit()?;
            if number == NONE {
                if !stays(at) {
                    if let (Some(g), Some(rect)) = (self.geometry(at), border(at)) {
                        let order =
                            bounds.order(tree, (node, end), g.node, g.pseudo, &mut visit)?;
                        bounds.include(order, rect);
                    }
                }
                continue;
            }
            let Some(line) = self.lines().get(number as usize) else {
                continue;
            };
            let at = at as usize;
            let (order, rect) = if let Some(text) = line.fragments.get(at) {
                let styled = self.styled.styled();
                let pseudo = styled
                    .generated_box(text)
                    .and_then(|id| styled.box_node(id))
                    .and_then(|b| b.pseudo);
                (
                    bounds.order(tree, (node, end), text.node, pseudo, &mut visit)?,
                    Rect {
                        x: text.x - dx,
                        y: line.y - dy,
                        width: text.width,
                        height: line.height,
                    },
                )
            } else if let Some(item) = line.replaced.get(at.saturating_sub(line.fragments.len())) {
                (
                    (tree.rank(item.node), 0),
                    Rect {
                        x: item.x - dx,
                        y: item.y - dy,
                        width: item.width,
                        height: item.height,
                    },
                )
            } else {
                let first = line.fragments.len() + line.replaced.len();
                let Some(piece) = line.inlines().get(at.saturating_sub(first)) else {
                    continue;
                };
                let Some(b) = self.styled.styled().box_node(piece.id) else {
                    continue;
                };
                let mut rect = piece.border;
                rect.x -= dx;
                rect.y += line.y - dy;
                (
                    bounds.order(tree, (node, end), b.node, b.pseudo, &mut visit)?,
                    rect,
                )
            };
            bounds.include(order, rect);
        }
        Ok(bounds.first.map(|_| bounds.rect()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::page::tests::{laid_tree, WANT};
    use crate::pipeline::tests::measure;

    fn scripted(html: &str) -> Laid {
        let budget = Budget::new(64 << 20).unwrap();
        let doc = td_html::document::parse(html).unwrap();
        let tree = Tree::from_snapshot(doc, &budget).unwrap();
        laid_tree(
            (budget, tree),
            html.len(),
            WANT,
            &mut measure(WANT),
            |_, _| None,
            None,
            None,
        )
    }

    #[test]
    fn inline_edges_scroll_to_the_client_border_even_without_text() {
        for label in ["", "x"] {
            let page = scripted(&format!(
                "<span id=badge style='padding:3px 7px'>{label}</span>"
            ));
            let id = page.tree().target("badge").unwrap();
            let rect = page
                .client_box(id, (0., 0.), || Ok::<_, ()>(()))
                .unwrap()
                .border;
            assert!(rect.width >= 14.);
            assert_eq!(
                page.scroll_target(id, false, || Ok::<_, ()>(())).unwrap(),
                Some(rect)
            );
        }
    }

    #[test]
    fn an_empty_border_at_the_origin_is_distinct_from_no_box() {
        let laid = scripted(
            r#"<body style="margin:0"><div id=empty style="width:0;height:0"></div>
            <div id=hidden style="display:none"></div>"#,
        );
        let target = |id| {
            let node = laid.tree().target(id).unwrap();
            laid.scroll_target(node, false, || Ok::<_, ()>(())).unwrap()
        };
        assert_ne!(target("empty"), target("hidden"));
    }

    #[test]
    fn scripted_layout_bytes_include_retained_scroll_pieces() {
        let html = "<p><span>a<b>b</b>c</span></p>";
        let ordinary = crate::page::tests::laid(html);
        let indexed = scripted(html);
        assert!(ordinary.scroll_pieces.is_empty());
        assert!(indexed.scroll_pieces.capacity() > 0);
        assert_eq!(
            indexed.bytes(),
            ordinary.bytes() + indexed.scroll_pieces.capacity() * core::mem::size_of::<Piece>()
        );
    }

    #[test]
    fn interrupting_boxes_cost_one_visit_without_hiding_child_targets() {
        for (style, visits) in [
            ("display:block", 1),
            ("display:inline-block", 1),
            ("position:fixed", 0),
            ("position:absolute", 0),
            ("float:left", 0),
        ] {
            let laid = scripted(&format!(
                r#"<span id=outer><div style="{style};width:120px;height:30px"><i id=child>x</i>{}</div></span>"#,
                "<i>nested</i>".repeat(64),
            ));
            for (id, count) in [("outer", visits), ("child", 1)] {
                let node = laid.tree().target(id).unwrap();
                let expected = laid
                    .client_box(node, (0., 0.), || Ok::<_, ()>(()))
                    .unwrap()
                    .border;
                let mut used = 0;
                let result = laid.scroll_target(node, true, || {
                    used += 1;
                    if used > count {
                        Err(())
                    } else {
                        Ok(())
                    }
                });
                assert_eq!(
                    result,
                    Ok((count > 0).then_some(expected)),
                    "{id} in {style}"
                );
                assert_eq!(used, count, "{id} in {style}");
                if id == "child" {
                    assert!(expected.width > 0.);
                    if style == "position:fixed" {
                        assert_eq!(
                            laid.scroll_target(node, false, || Ok::<_, ()>(())).unwrap(),
                            None
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn only_the_targets_own_pieces_consume_visits() {
        let laid =
            scripted("<p><b>before</b><span id=t>x</span><i>after</i></p><p><b>next</b></p>");
        let target = laid.tree().target("t").unwrap();
        let mut visits = 0;
        let rect = laid
            .scroll_target(target, false, || {
                visits += 1;
                Ok::<_, ()>(())
            })
            .unwrap()
            .unwrap();
        assert_eq!(visits, 1);
        assert!(rect.width > 0.);
        assert_eq!(laid.scroll_target(target, false, || Err(42)), Err(42));
    }

    #[test]
    fn an_after_block_follows_the_first_empty_box() {
        let laid = scripted(
            r#"<style>a::after{display:block;content:'';width:29px;height:0}</style>
            <a id=a href=/><span><div style="width:17px;height:0"></div></span></a>"#,
        );
        let target = laid.tree().target("a").unwrap();
        let rect = laid
            .scroll_target(target, false, || Ok::<_, ()>(()))
            .unwrap()
            .unwrap();
        assert_eq!(rect.width, 17.);
    }

    #[test]
    fn inline_bounds_include_replaced_generated_and_interrupted_runs() {
        let laid = scripted(
            r#"<style>#g::after{content:'generated'}</style>
            <span id=m>x<br>z<img id=i width=20 height=50></span>
            <span id=g></span><span id=b>start<div style="height:75px"></div>end</span>
            <span id=h style="display:none">hidden</span>
            <div style="position:fixed;top:60px"><span id=f>fixed</span></div>"#,
        );
        for id in ["m", "i", "g", "b", "h", "f"] {
            let node = laid.tree().target(id).unwrap();
            let want = laid.client_box(node, (0., 0.), || Ok::<_, ()>(())).unwrap();
            let got = laid.scroll_target(node, true, || Ok::<_, ()>(())).unwrap();
            assert_eq!(got, (id != "h").then_some(want.border), "{id}");
            assert_eq!(got.is_some_and(|rect| rect.height > 0.), id != "h", "{id}");
        }
    }
}
