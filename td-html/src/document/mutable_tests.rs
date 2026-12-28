#![cfg(test)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
// Original fixtures for the DOM standard's tree mutation algorithms
// (https://dom.spec.whatwg.org/, "Mutation algorithms", "Interface
// Element", "Interface CharacterData", "Queuing a mutation record"), each
// citing the step it holds.
use super::*;
use crate::html5::MAX_DEPTH;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn open(html: &str) -> MutableDocument {
    MutableDocument::new(parse(html).unwrap(), ParseLimits::default()).unwrap()
}
pub(super) fn plenty() -> Fuel {
    Fuel::new(usize::MAX)
}
pub(super) fn by_id(d: &MutableDocument, id: &str) -> NodeId {
    d.document()
        .nodes()
        .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(id))
        .map(|(id, _)| id)
        .unwrap()
}
pub(super) fn body(d: &MutableDocument) -> NodeId {
    d.document()
        .nodes()
        .find(|(_, n)| n.element().is_some_and(|e| e.name == "body"))
        .map(|(id, _)| id)
        .unwrap()
}
pub(super) fn kids(d: &MutableDocument, id: NodeId) -> Vec<NodeId> {
    d.children(id).map(|(id, _)| id).collect()
}
fn serialize(d: &Document, id: NodeId, out: &mut String) {
    let n = d.node(id).unwrap();
    match n.kind() {
        NodeKind::Element(e) => {
            out.push('<');
            out.push_str(&e.name);
            for a in &e.attributes {
                out.push(' ');
                if let Some(p) = a.prefix {
                    out.push_str(p.as_str());
                    out.push(':');
                }
                out.push_str(&a.name);
                out.push('=');
                out.push_str(&a.value);
            }
            out.push('>');
            if let Some(f) = e.template_contents {
                out.push('[');
                serialize(d, f, out);
                out.push(']');
            }
        }
        NodeKind::Text(s) => {
            out.push('"');
            out.push_str(s);
            out.push('"');
        }
        NodeKind::Comment(s) => {
            out.push_str("<!--");
            out.push_str(s);
            out.push_str("-->");
        }
        NodeKind::Doctype(_) => out.push_str("<!doctype>"),
        NodeKind::Document => out.push('#'),
        NodeKind::DocumentFragment => out.push('&'),
    }
    let children: Vec<_> = d.children(id).map(|(id, _)| id).collect();
    if !children.is_empty() {
        out.push('(');
        for c in children {
            serialize(d, c, out);
        }
        out.push(')');
    }
}
// Every node's shape, attached or not, keyed by id, with the counts and
// queued records: what a refused edit must leave as it was.
pub(super) fn state(d: &MutableDocument) -> String {
    let mut out = String::new();
    for (id, n) in d.document().nodes() {
        if n.parent().is_none() {
            out.push_str(&format!("{}.{}=", id.index(), id.generation()));
            serialize(d.document(), id, &mut out);
            out.push('\n');
        }
    }
    out.push_str(&format!(
        "{} {} {} {} {}",
        d.live_nodes(),
        d.live_attributes(),
        d.live_bytes(),
        d.records().count(),
        d.dropped_records()
    ));
    out
}
fn refused(
    d: &mut MutableDocument,
    error: MutationError,
    edit: impl FnOnce(&mut MutableDocument) -> Result<(), MutationError>,
) {
    let before = state(d);
    assert_eq!(edit(d), Err(error));
    assert_eq!(state(d), before);
    invariants(d);
}

// What the charge model counts, recounted independently of the document.
fn recount(d: &MutableDocument) -> (usize, usize, usize) {
    let mut nodes = 0;
    let mut attributes = 0;
    let mut bytes = 0;
    for (_, n) in d.document().nodes() {
        nodes += 1;
        bytes += NODE_CHARGE;
        match n.kind() {
            NodeKind::Element(e) => {
                bytes += 2 * e.name.len();
                for a in &e.attributes {
                    attributes += 1;
                    bytes += ATTRIBUTE_CHARGE + 2 * (a.name.len() + a.value.len());
                }
            }
            NodeKind::Text(s) | NodeKind::Comment(s) => bytes += 2 * s.len(),
            NodeKind::Doctype(t) => {
                bytes += 2
                    * (t.name.len()
                        + t.public_id.as_ref().map_or(0, |s| s.len())
                        + t.system_id.as_ref().map_or(0, |s| s.len()))
            }
            _ => {}
        }
    }
    (nodes, attributes, bytes)
}
pub(super) fn invariants(d: &MutableDocument) {
    let doc = d.document();
    assert_eq!(doc.node(doc.root()).unwrap().parent(), None);
    let live: BTreeSet<NodeId> = doc.nodes().map(|(id, _)| id).collect();
    let mut seen = BTreeSet::new();
    for &root in live
        .iter()
        .filter(|id| doc.node(**id).unwrap().parent().is_none())
    {
        let mut todo = vec![(root, 0usize)];
        while let Some((parent, depth)) = todo.pop() {
            assert!(seen.insert(parent), "reached twice");
            assert!(depth <= d.limits().depth, "past the depth limit");
            let children = kids(d, parent);
            let n = doc.node(parent).unwrap();
            assert_eq!(n.first_child(), children.first().copied());
            assert_eq!(n.last_child(), children.last().copied());
            for (i, &id) in children.iter().enumerate() {
                let c = doc.node(id).unwrap();
                assert_eq!(c.parent(), Some(parent));
                assert_eq!(c.previous_sibling(), i.checked_sub(1).map(|i| children[i]));
                assert_eq!(c.next_sibling(), children.get(i + 1).copied());
                todo.push((id, depth + 1));
            }
        }
    }
    assert_eq!(seen, live, "every node reached once from a root");
    assert_eq!(
        recount(d),
        (d.live_nodes(), d.live_attributes(), d.live_bytes())
    );
    assert!(d.live_nodes() <= d.limits().nodes);
    assert!(d.live_attributes() <= d.limits().attributes);
    assert!(d.live_bytes() <= d.limits().bytes);
    assert_eq!(
        d.record_bytes,
        d.records().filter_map(|r| r.old_value).map(str::len).sum(),
        "old values counted"
    );
    // Slots: live, on the free list oldest first, or retired.
    let mut free = Vec::new();
    let mut next = d.free_head;
    while next != NO_SLOT {
        free.push(next as usize);
        next = d.slots[next as usize].next_free;
    }
    assert_eq!(free.len(), d.free);
    assert_eq!(d.free_tail, free.last().map_or(NO_SLOT, |i| *i as u32));
    assert_eq!(
        live.len() + d.free + d.retired,
        doc.len(),
        "slots accounted"
    );
    for index in free {
        let word = doc.generations[index];
        assert_eq!(word & (VACANT | RETIRED), VACANT);
        assert!(NodeId::from_parts(index, word & GENERATION_MASK)
            .is_some_and(|id| doc.node(id).is_none()));
    }
    for (id, n) in doc.nodes() {
        if let Some(f) = n.element().and_then(|e| e.template_contents) {
            let contents = doc.node(f).unwrap();
            assert!(matches!(contents.kind(), NodeKind::DocumentFragment));
            assert_eq!(contents.parent(), None);
            assert_eq!(d.slots[f.index()].host, Some(id));
        }
    }
}

// Ids: a parse's are generation 0 and its index plus one, as before.
#[test]
fn parse_ids_keep_their_values() {
    let d = parse("<!doctype html><p id=a>x<template><b></b></template>").unwrap();
    for (i, (id, _)) in d.nodes().enumerate() {
        assert_eq!(id.index(), i);
        assert_eq!(id.generation(), 0);
        assert_eq!(id, NodeId::new(i).unwrap());
        assert_eq!(id.0.get() as usize, i + 1);
    }
    assert_eq!(d.nodes().count(), d.len());
    let later = NodeId::from_parts(1, 1).unwrap();
    assert!(d.node(later).is_none());
}
#[test]
fn id_packing_round_trips_at_its_edges() {
    let last = (1usize << INDEX_BITS) - 1;
    for (index, generation) in [
        (0, 0),
        (0, MAX_GENERATION),
        (last, 0),
        (last, MAX_GENERATION),
        (12345, 777),
    ] {
        let id = NodeId::from_parts(index, generation).unwrap();
        assert_eq!((id.index(), id.generation()), (index, generation));
    }
    assert!(NodeId::from_parts(last + 1, 0).is_none());
    assert!(NodeId::from_parts(0, MAX_GENERATION + 1).is_none());
    assert_eq!(MAX_GENERATION, 16_382);
    assert!(html5::MAX_NODES <= last + 1);
    assert_ne!(
        NodeId::from_parts(1, 1).unwrap(),
        NodeId::from_parts(1 << (INDEX_BITS - 1), 0).unwrap()
    );
}

// Generations (td-html/DESIGN.md, "Mutable document"): a freed node's id
// names nothing, never the node that reuses its slot.
#[test]
fn a_stale_id_never_names_the_slot_reused() {
    let mut d = open("<p id=p>");
    let p = by_id(&d, "p");
    let f = &mut plenty();
    let a = d.create_element("a", Namespace::Html, f).unwrap();
    d.append_child(p, a, f).unwrap();
    d.remove_child(p, a, f).unwrap();
    d.free(a).unwrap();
    assert!(d.node(a).is_none());
    let b = d.create_element("b", Namespace::Html, f).unwrap();
    assert_eq!(b.index(), a.index());
    assert_eq!(b.generation(), a.generation() + 1);
    assert!(d.node(a).is_none());
    assert_eq!(d.node(b).unwrap().element().unwrap().name, "b");
    refused(&mut d, MutationError::Stale, |d| {
        d.append_child(p, a, &mut plenty())
    });
    refused(&mut d, MutationError::Stale, |d| {
        d.append_child(a, b, &mut plenty())
    });
    refused(&mut d, MutationError::Stale, |d| {
        d.set_attribute(a, "x", "y", &mut plenty())
    });
    refused(&mut d, MutationError::Stale, |d| d.free(a));
    let snapshot = d.snapshot(d.budget()).unwrap();
    assert!(snapshot.node(a).is_none());
    assert!(snapshot.node(b).is_some());
    assert!(snapshot.children(a).next().is_none());
    invariants(&d);
}
#[test]
fn freed_slots_are_reused_oldest_first() {
    let mut d = open("");
    let f = &mut plenty();
    let made: Vec<_> = (0..3).map(|_| d.create_text("t", f).unwrap()).collect();
    for id in [made[1], made[0], made[2]] {
        d.free(id).unwrap();
    }
    let again: Vec<_> = (0..3).map(|_| d.create_text("u", f).unwrap()).collect();
    assert_eq!(
        again.iter().map(|id| id.index()).collect::<Vec<_>>(),
        [made[1].index(), made[0].index(), made[2].index()]
    );
    invariants(&d);
}
#[test]
fn a_slot_at_the_last_generation_is_retired() {
    let mut d = open("");
    let f = &mut plenty();
    let mut ids = BTreeSet::new();
    let first = d.create_comment("", f).unwrap();
    let index = first.index();
    let mut id = first;
    loop {
        assert!(ids.insert(id));
        d.free(id).unwrap();
        id = d.create_comment("", f).unwrap();
        if id.index() != index {
            break;
        }
    }
    // Every generation the id holds was used once, the last included.
    assert_eq!(ids.len(), usize::from(MAX_GENERATION) + 1);
    assert!(ids.iter().any(|i| i.generation() == MAX_GENERATION));
    assert_eq!(d.retired_slots(), 1);
    assert!(ids.iter().all(|i| d.node(*i).is_none()));
    assert_eq!(id.generation(), 0);
    invariants(&d);
    // A snapshot carries the retirement back into a mutable document.
    let snapshot = d.snapshot(d.budget()).unwrap();
    let mut again = MutableDocument::new(snapshot, ParseLimits::default()).unwrap();
    assert_eq!(again.retired_slots(), 1);
    invariants(&again);
    let next = again.create_text("x", &mut plenty()).unwrap();
    assert_ne!(next.index(), index);
}

// Freeing is the holder's call and never recursive.
#[test]
fn freeing_unlinks_and_orphans_without_a_record() {
    let mut d = open("<div id=d><p id=p><i id=i></i><b id=b></b></p><s id=s></s></div>");
    let (div, p, i, b, s) = (
        by_id(&d, "d"),
        by_id(&d, "p"),
        by_id(&d, "i"),
        by_id(&d, "b"),
        by_id(&d, "s"),
    );
    let before = d.live_bytes();
    let p_bytes = node_bytes(d.node(p).unwrap().kind());
    d.free(p).unwrap();
    assert_eq!(kids(&d, div), [s]);
    assert_eq!(d.node(s).unwrap().previous_sibling(), None);
    for c in [i, b] {
        let n = d.node(c).unwrap();
        assert_eq!(
            (n.parent(), n.previous_sibling(), n.next_sibling()),
            (None, None, None)
        );
    }
    assert_eq!(d.records().count(), 0);
    assert_eq!(d.live_bytes(), before - p_bytes);
    invariants(&d);
    let root = d.root();
    refused(&mut d, MutationError::HierarchyRequest, |d| d.free(root));
}
// HTML: a template element's contents is a DocumentFragment whose host
// is the template (https://html.spec.whatwg.org/multipage/scripting.html#template-contents).
#[test]
fn a_template_is_made_with_its_contents_and_freed_apart() {
    let mut d = open("");
    let f = &mut plenty();
    let t = d.create_element("template", Namespace::Html, f).unwrap();
    let contents = d
        .node(t)
        .unwrap()
        .element()
        .unwrap()
        .template_contents
        .unwrap();
    assert!(matches!(
        d.node(contents).unwrap().kind(),
        NodeKind::DocumentFragment
    ));
    assert_eq!(d.live_nodes(), recount(&d).0);
    invariants(&d);
    let other = d.create_element("template", Namespace::Svg, f).unwrap();
    assert_eq!(
        d.node(other).unwrap().element().unwrap().template_contents,
        None
    );
    d.free(contents).unwrap();
    assert_eq!(
        d.node(t).unwrap().element().unwrap().template_contents,
        None
    );
    invariants(&d);
    let t2 = d.create_element("template", Namespace::Html, f).unwrap();
    let c2 = d
        .node(t2)
        .unwrap()
        .element()
        .unwrap()
        .template_contents
        .unwrap();
    d.free(t2).unwrap();
    assert_eq!(d.slots[c2.index()].host, None);
    // With no host, the fragment's contents may hold the freed host's kin.
    let x = d.create_element("x", Namespace::Html, f).unwrap();
    d.append_child(c2, x, f).unwrap();
    invariants(&d);
}

// "Ensure pre-insertion validity" step 1: a parent that is not a
// Document, DocumentFragment or Element.
#[test]
fn hierarchy_parent_must_hold_children() {
    let mut d = open("<!doctype html><p id=p>text<!--c-->");
    let p = by_id(&d, "p");
    let text = kids(&d, p)[0];
    let comment = kids(&d, p)[1];
    let doctype = kids(&d, d.root())[0];
    let n = d
        .create_element("i", Namespace::Html, &mut plenty())
        .unwrap();
    for parent in [text, comment, doctype] {
        refused(&mut d, MutationError::HierarchyRequest, |d| {
            d.append_child(parent, n, &mut plenty())
        });
        refused(&mut d, MutationError::HierarchyRequest, |d| {
            d.replace_children(parent, None, &mut plenty())
        });
    }
}
// Step 2: node a host-including inclusive ancestor of parent.
#[test]
fn hierarchy_node_may_not_hold_its_parent() {
    let mut d = open("<div id=d><p id=p><b id=b></b></p></div><template id=t><i></i></template>");
    let (div, p, b, t) = (
        by_id(&d, "d"),
        by_id(&d, "p"),
        by_id(&d, "b"),
        by_id(&d, "t"),
    );
    let contents = d
        .node(t)
        .unwrap()
        .element()
        .unwrap()
        .template_contents
        .unwrap();
    let i = kids(&d, contents)[0];
    for (parent, node) in [(div, div), (b, div), (b, p), (contents, t), (i, t)] {
        refused(&mut d, MutationError::HierarchyRequest, |d| {
            d.append_child(parent, node, &mut plenty())
        });
    }
    let bd = body(&d);
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.append_child(i, bd, &mut plenty())
    });
    // Step 2 is checked before step 3's reference child.
    let stray = d.create_text("x", &mut plenty()).unwrap();
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.insert_before(b, div, Some(stray), &mut plenty())
    });
    // The replace algorithm's step 2 too.
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.replace_child(p, div, b, &mut plenty())
    });
}
// Step 3: a reference child whose parent is not parent; pre-remove's
// NotFoundError; the replace algorithm's step 3.
#[test]
fn hierarchy_reference_child_must_be_the_parents() {
    let mut d = open("<div id=d><p id=p></p></div><s id=s></s>");
    let (div, p, s) = (by_id(&d, "d"), by_id(&d, "p"), by_id(&d, "s"));
    let n = d
        .create_element("i", Namespace::Html, &mut plenty())
        .unwrap();
    refused(&mut d, MutationError::NotFound, |d| {
        d.insert_before(div, n, Some(s), &mut plenty())
    });
    refused(&mut d, MutationError::NotFound, |d| {
        d.replace_child(div, n, s, &mut plenty())
    });
    refused(&mut d, MutationError::NotFound, |d| {
        d.remove_child(div, s, &mut plenty())
    });
    refused(&mut d, MutationError::NotFound, |d| {
        d.remove_child(p, n, &mut plenty())
    });
}
// Step 4: a Document node is never inserted; step 5: Text under a
// document, a doctype under anything else.
#[test]
fn hierarchy_node_kinds_and_their_parents() {
    let mut d = open("<!doctype html><p id=p>");
    let p = by_id(&d, "p");
    let root = d.root();
    let doctype = kids(&d, root)[0];
    let f = &mut plenty();
    let text = d.create_text("x", f).unwrap();
    let fragment = d.create_fragment(f).unwrap();
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.append_child(p, root, &mut plenty())
    });
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.append_child(fragment, root, &mut plenty())
    });
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.append_child(root, text, &mut plenty())
    });
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.append_child(p, doctype, &mut plenty())
    });
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.append_child(fragment, doctype, &mut plenty())
    });
    // A comment goes anywhere a document holds.
    let comment = d.create_comment("c", f).unwrap();
    d.append_child(root, comment, f).unwrap();
    invariants(&d);
}
// Step 6, a document parent: at most one element and one doctype, the
// doctype before the element.
#[test]
fn hierarchy_document_holds_one_element_after_its_doctype() {
    let mut d = open("<!doctype html><!--c--><html>");
    let root = d.root();
    let (doctype, comment, html) = (kids(&d, root)[0], kids(&d, root)[1], kids(&d, root)[2]);
    let f = &mut plenty();
    let element = d.create_element("x", Namespace::Html, f).unwrap();
    let two = d.create_fragment(f).unwrap();
    for _ in 0..2 {
        let e = d.create_element("y", Namespace::Html, f).unwrap();
        d.append_child(two, e, f).unwrap();
    }
    let texty = d.create_fragment(f).unwrap();
    let t = d.create_text("t", f).unwrap();
    d.append_child(texty, t, f).unwrap();
    let one = d.create_fragment(f).unwrap();
    let e = d.create_element("z", Namespace::Html, f).unwrap();
    d.append_child(one, e, f).unwrap();
    // Fragment: more than one element child, or a Text child.
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.append_child(root, two, &mut plenty())
    });
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.append_child(root, texty, &mut plenty())
    });
    // One element child, and parent has an element child.
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.append_child(root, one, &mut plenty())
    });
    // Element: parent has an element child.
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.append_child(root, element, &mut plenty())
    });
    d.remove_child(root, html, f).unwrap();
    // Element: child is a doctype; a doctype is following child.
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.insert_before(root, element, Some(doctype), &mut plenty())
    });
    d.remove_child(root, doctype, f).unwrap();
    d.insert_before(root, doctype, None, f).unwrap();
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.insert_before(root, element, Some(comment), &mut plenty())
    });
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.insert_before(root, one, Some(comment), &mut plenty())
    });
    // Element after the doctype, alone: allowed.
    d.append_child(root, element, f).unwrap();
    invariants(&d);
    // Doctype: parent has a doctype child.
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.insert_before(root, doctype, Some(comment), &mut plenty())
    });
    d.remove_child(root, doctype, f).unwrap();
    // Doctype: an element is preceding child; child is null and parent
    // has an element child.
    let last = d.create_comment("end", f).unwrap();
    d.append_child(root, last, f).unwrap();
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.insert_before(root, doctype, Some(last), &mut plenty())
    });
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.append_child(root, doctype, &mut plenty())
    });
    // Before the element: allowed.
    d.insert_before(root, doctype, Some(element), f).unwrap();
    invariants(&d);
    // A fragment of comments goes anywhere in a document.
    let quiet = d.create_fragment(f).unwrap();
    let c = d.create_comment("q", f).unwrap();
    d.append_child(quiet, c, f).unwrap();
    d.insert_before(root, quiet, Some(doctype), f).unwrap();
    invariants(&d);
}
// The replace algorithm's step 6: the replaced child does not count.
// Each refusal below breaks one of the step's rules alone.
#[test]
fn hierarchy_replace_discounts_the_child_replaced() {
    let mut d = open("<!doctype html><!--c--><html></html><!--after-->");
    let root = d.root();
    let k = kids(&d, root);
    let (doctype, before, html, after) = (k[0], k[1], k[2], k[3]);
    let f = &mut plenty();
    let element = d.create_element("x", Namespace::Html, f).unwrap();
    // Element: an element child that is not child, no doctype following.
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.replace_child(root, element, after, &mut plenty())
    });
    // The document element replaced: allowed.
    d.replace_child(root, element, html, f).unwrap();
    invariants(&d);
    // Element: a doctype following child, no other element child.
    d.remove_child(root, element, f).unwrap();
    d.remove_child(root, doctype, f).unwrap();
    d.insert_before(root, doctype, Some(after), f).unwrap();
    assert_eq!(kids(&d, root), [before, doctype, after]);
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.replace_child(root, element, before, &mut plenty())
    });
    // The doctype itself replaced: allowed.
    d.replace_child(root, element, doctype, f).unwrap();
    assert_eq!(kids(&d, root), [before, element, after]);
    // Doctype: an element preceding child, no doctype child.
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.replace_child(root, doctype, after, &mut plenty())
    });
    // Doctype: a doctype child that is not child, no element child.
    d.remove_child(root, element, f).unwrap();
    d.insert_before(root, doctype, Some(after), f).unwrap();
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.replace_child(root, doctype, after, &mut plenty())
    });
    d.replace_child(root, doctype, doctype, f).unwrap();
    d.remove_child(root, doctype, f).unwrap();
    d.replace_child(root, doctype, before, f).unwrap();
    assert_eq!(kids(&d, root), [doctype, after]);
    invariants(&d);
}

// Pre-insertion refuses an element before a doctype ("child is a
// doctype"); replacing that doctype by the element has no such rule.
#[test]
fn hierarchy_replace_a_doctype_by_the_element() {
    let mut d = open("<!doctype html>");
    let root = d.root();
    let (doctype, html) = (kids(&d, root)[0], kids(&d, root)[1]);
    let f = &mut plenty();
    d.remove_child(root, html, f).unwrap();
    refused(&mut d, MutationError::HierarchyRequest, |d| {
        d.insert_before(root, html, Some(doctype), &mut plenty())
    });
    d.replace_child(root, html, doctype, f).unwrap();
    assert_eq!(kids(&d, root), [html]);
    invariants(&d);
}

// The depth limit (td-html/DESIGN.md, "Mutable document"): an edit that
// would take a node past it is refused, never flattened.
fn chain(d: &mut MutableDocument, height: usize) -> (NodeId, NodeId) {
    let f = &mut plenty();
    let top = d.create_element("c", Namespace::Html, f).unwrap();
    let mut leaf = top;
    for _ in 0..height {
        let next = d.create_element("c", Namespace::Html, f).unwrap();
        d.append_child(leaf, next, f).unwrap();
        leaf = next;
    }
    (top, leaf)
}
#[test]
fn depth_past_the_limit_is_refused() {
    let mut d = open("");
    let body = body(&d);
    // body is at depth 2: the chain's leaf lands at 3 + height.
    let (top, leaf) = chain(&mut d, MAX_DEPTH - 3);
    d.append_child(body, top, &mut plenty()).unwrap();
    invariants(&d);
    let extra = d
        .create_element("x", Namespace::Html, &mut plenty())
        .unwrap();
    refused(&mut d, MutationError::Depth, |d| {
        d.append_child(leaf, extra, &mut plenty())
    });
    // Moving the chain one deeper is refused; as deep, or shallower, not.
    let sibling = d
        .create_element("s", Namespace::Html, &mut plenty())
        .unwrap();
    d.append_child(body, sibling, &mut plenty()).unwrap();
    refused(&mut d, MutationError::Depth, |d| {
        d.append_child(sibling, top, &mut plenty())
    });
    d.insert_before(body, top, Some(sibling), &mut plenty())
        .unwrap();
    let html = d.node(body).unwrap().parent().unwrap();
    d.append_child(html, top, &mut plenty()).unwrap();
    invariants(&d);
    // A fragment's children land at the parent's depth plus one.
    let fragment = d.create_fragment(&mut plenty()).unwrap();
    d.append_child(fragment, top, &mut plenty()).unwrap();
    // Under body's child the leaf would land at 257, under body at 256.
    refused(&mut d, MutationError::Depth, |d| {
        d.append_child(sibling, fragment, &mut plenty())
    });
    refused(&mut d, MutationError::Depth, |d| {
        d.replace_children(sibling, Some(fragment), &mut plenty())
    });
    let shallow = d
        .create_element("e", Namespace::Html, &mut plenty())
        .unwrap();
    d.append_child(body, shallow, &mut plenty()).unwrap();
    d.replace_child(body, fragment, shallow, &mut plenty())
        .unwrap();
    invariants(&d);
}
// A detached tree counts its depth from its own root, as a parse's
// template contents do; a document already past the limit is refused.
#[test]
fn depth_counts_from_a_detached_root() {
    let limits = ParseLimits {
        depth: 6,
        ..ParseLimits::default()
    };
    let mut d = MutableDocument::new(parse("").unwrap(), limits).unwrap();
    let (top, leaf) = chain(&mut d, 6);
    let x = d.create_text("x", &mut plenty()).unwrap();
    refused(&mut d, MutationError::Depth, |d| {
        d.append_child(leaf, x, &mut plenty())
    });
    let inner = d.node(top).unwrap().first_child().unwrap();
    d.append_child(inner, x, &mut plenty()).unwrap();
    let shallower = ParseLimits {
        depth: 5,
        ..ParseLimits::default()
    };
    let snapshot = d.snapshot(d.budget()).unwrap();
    assert_eq!(
        MutableDocument::new(snapshot, shallower).err(),
        Some(MutationError::Depth)
    );
    let snapshot = d.snapshot(d.budget()).unwrap();
    assert!(MutableDocument::new(snapshot, limits).is_ok());
}

// Live counts (td-html/DESIGN.md, "Mutable document"): a freed node and
// a replaced string leave the counts, so a page is held to what it holds.
#[test]
fn counts_are_live_not_cumulative() {
    let parsed = open("<p id=p>");
    let base = parsed.live_nodes();
    let limits = ParseLimits {
        nodes: base + 1,
        ..ParseLimits::default()
    };
    let mut d = MutableDocument::new(parse("<p id=p>").unwrap(), limits).unwrap();
    let p = by_id(&d, "p");
    for _ in 0..1000 {
        let f = &mut plenty();
        let n = d.create_text("abc", f).unwrap();
        refused(&mut d, MutationError::Nodes, |d| {
            d.create_text("x", &mut plenty()).map(|_| ())
        });
        d.append_child(p, n, f).unwrap();
        d.set_data(n, "abcdef", f).unwrap();
        d.remove_child(p, n, f).unwrap();
        d.free(n).unwrap();
        d.clear_records();
    }
    assert_eq!(d.live_nodes(), base);
    invariants(&d);
    // A template is two nodes.
    refused(&mut d, MutationError::Nodes, |d| {
        d.create_element("template", Namespace::Html, &mut plenty())
            .map(|_| ())
    });
}
#[test]
fn byte_limit_below_at_and_above() {
    let probe = open("<p id=p>");
    let base = probe.live_bytes();
    let text = NODE_CHARGE + 2 * 4;
    for (room, ok) in [(text - 1, false), (text, true), (text + 1, true)] {
        let limits = ParseLimits {
            bytes: base + room,
            ..ParseLimits::default()
        };
        let mut d = MutableDocument::new(parse("<p id=p>").unwrap(), limits).unwrap();
        let made = d.create_text("abcd", &mut plenty());
        assert_eq!(made.is_ok(), ok, "{room}");
        if let Ok(t) = made {
            assert_eq!(d.live_bytes(), base + text);
            // Growing the data past the limit is refused; shrinking frees.
            let grow = if room == text { "abcde" } else { "abcdef" };
            refused(&mut d, MutationError::Bytes, |d| {
                d.set_data(t, grow, &mut plenty())
            });
            d.set_data(t, "a", &mut plenty()).unwrap();
            assert_eq!(d.live_bytes(), base + NODE_CHARGE + 2);
            invariants(&d);
        } else {
            assert_eq!(made, Err(MutationError::Bytes));
            invariants(&d);
        }
    }
    let limits = ParseLimits {
        bytes: base - 1,
        ..ParseLimits::default()
    };
    assert_eq!(
        MutableDocument::new(parse("<p id=p>").unwrap(), limits).err(),
        Some(MutationError::Bytes)
    );
}
#[test]
fn attribute_bounds_below_at_and_above() {
    let probe = open("<p id=p>");
    let attributes = probe.live_attributes();
    let limits = ParseLimits {
        attributes: attributes + 2,
        attributes_per_tag: 2,
        name_bytes: 4,
        attribute_bytes: 3,
        ..ParseLimits::default()
    };
    let mut d = MutableDocument::new(parse("<p id=p>").unwrap(), limits).unwrap();
    let p = by_id(&d, "p");
    let f = &mut plenty();
    refused(&mut d, MutationError::Name, |d| {
        d.set_attribute(p, "", "v", &mut plenty())
    });
    refused(&mut d, MutationError::NameBytes, |d| {
        d.set_attribute(p, "abcde", "v", &mut plenty())
    });
    refused(&mut d, MutationError::AttributeBytes, |d| {
        d.set_attribute(p, "abcd", "vvvv", &mut plenty())
    });
    d.set_attribute(p, "abcd", "vvv", f).unwrap();
    refused(&mut d, MutationError::AttributesPerTag, |d| {
        d.set_attribute(p, "e", "", &mut plenty())
    });
    // Replacing a value adds no attribute.
    d.set_attribute(p, "id", "q", f).unwrap();
    let q = d.create_element("q", Namespace::Html, f).unwrap();
    d.set_attribute(q, "a", "", f).unwrap();
    refused(&mut d, MutationError::Attributes, |d| {
        d.set_attribute(q, "b", "", &mut plenty())
    });
    assert!(d.remove_attribute(p, "abcd", f).unwrap());
    d.set_attribute(q, "b", "", f).unwrap();
    assert_eq!(d.live_attributes(), attributes + 2);
    refused(&mut d, MutationError::NameBytes, |d| {
        d.create_element("abcde", Namespace::Html, &mut plenty())
            .map(|_| ())
    });
    refused(&mut d, MutationError::Name, |d| {
        d.create_element("", Namespace::Html, &mut plenty())
            .map(|_| ())
    });
    refused(&mut d, MutationError::Kind, |d| {
        let t = d.root();
        d.set_data(t, "x", &mut plenty())
    });
    invariants(&d);
}

pub(super) fn record(d: &MutableDocument, index: usize) -> MutationRecord<'_> {
    assert_eq!(d.records().count(), d.record_count());
    assert!(d.record(d.record_count()).is_none());
    d.record(index).unwrap()
}
pub(super) fn tree(
    r: MutationRecord<'_>,
) -> (
    NodeId,
    Vec<NodeId>,
    Vec<NodeId>,
    Option<NodeId>,
    Option<NodeId>,
) {
    assert_eq!(r.kind, RecordKind::ChildList);
    assert_eq!((r.attribute_name, r.old_value), (None, None));
    (
        r.target,
        r.added.to_vec(),
        r.removed.to_vec(),
        r.previous_sibling,
        r.next_sibling,
    )
}
// "Insert", step 6 and 8: previousSibling is read before the node is
// adopted, so appending the last child again names itself.
#[test]
fn records_for_insertion() {
    let mut d = open("<div id=d><i id=i></i><b id=b></b></div><s id=s></s>");
    let (div, i, b, s) = (
        by_id(&d, "d"),
        by_id(&d, "i"),
        by_id(&d, "b"),
        by_id(&d, "s"),
    );
    let f = &mut plenty();
    let n = d.create_text("n", f).unwrap();
    d.insert_before(div, n, Some(b), f).unwrap();
    assert_eq!(record(&d, 0).kind, RecordKind::ChildList);
    assert_eq!(
        tree(record(&d, 0)),
        (div, vec![n], vec![], Some(i), Some(b))
    );
    d.clear_records();
    // Moving: "adopt" removes it from its old parent first, recorded.
    d.append_child(div, s, f).unwrap();
    let bd = body(&d);
    assert_eq!(tree(record(&d, 0)), (bd, vec![], vec![s], Some(div), None));
    assert_eq!(tree(record(&d, 1)), (div, vec![s], vec![], Some(b), None));
    d.clear_records();
    d.append_child(div, s, f).unwrap();
    assert_eq!(tree(record(&d, 0)), (div, vec![], vec![s], Some(b), None));
    assert_eq!(tree(record(&d, 1)), (div, vec![s], vec![], Some(s), None));
    assert_eq!(kids(&d, div), [i, n, b, s]);
    d.clear_records();
    // Pre-insert: a reference child that is node becomes its next sibling.
    d.insert_before(div, n, Some(n), f).unwrap();
    assert_eq!(kids(&d, div), [i, n, b, s]);
    assert_eq!(
        tree(record(&d, 1)),
        (div, vec![n], vec![], Some(n), Some(b))
    );
    d.clear_records();
    // A fragment: its children leave it in one record, then arrive.
    let fragment = d.create_fragment(f).unwrap();
    let x = d.create_text("x", f).unwrap();
    let y = d.create_comment("y", f).unwrap();
    d.append_child(fragment, x, f).unwrap();
    d.append_child(fragment, y, f).unwrap();
    d.clear_records();
    d.insert_before(div, fragment, Some(i), f).unwrap();
    assert_eq!(d.records().count(), 2);
    assert_eq!(
        tree(record(&d, 0)),
        (fragment, vec![], vec![x, y], None, None)
    );
    assert_eq!(
        tree(record(&d, 1)),
        (div, vec![x, y], vec![], None, Some(i))
    );
    assert_eq!(kids(&d, div), [x, y, i, n, b, s]);
    assert_eq!(kids(&d, fragment), []);
    d.clear_records();
    // "Insert" step 3: an empty fragment changes and records nothing.
    d.append_child(div, fragment, f).unwrap();
    assert_eq!(d.records().count(), 0);
    invariants(&d);
}
// "Remove" step 13 and "replace" step 13.
#[test]
fn records_for_removal_and_replacement() {
    let mut d = open("<div id=d><i id=i></i><b id=b></b><u id=u></u></div>");
    let (div, i, b, u) = (
        by_id(&d, "d"),
        by_id(&d, "i"),
        by_id(&d, "b"),
        by_id(&d, "u"),
    );
    let f = &mut plenty();
    d.remove_child(div, b, f).unwrap();
    assert_eq!(
        tree(record(&d, 0)),
        (div, vec![], vec![b], Some(i), Some(u))
    );
    assert!(d.node(b).is_some(), "removed, not freed");
    d.clear_records();
    let n = d.create_text("n", f).unwrap();
    d.replace_child(div, n, i, f).unwrap();
    assert_eq!(tree(record(&d, 0)), (div, vec![n], vec![i], None, Some(u)));
    assert_eq!(kids(&d, div), [n, u]);
    d.clear_records();
    // "Replace" step 6 adopts node before step 7 removes child: a node
    // replacing itself is recorded leaving, then arriving, removing none.
    d.replace_child(div, n, n, f).unwrap();
    assert_eq!(d.records().count(), 2);
    assert_eq!(tree(record(&d, 0)), (div, vec![], vec![n], None, Some(u)));
    assert_eq!(tree(record(&d, 1)), (div, vec![n], vec![], None, Some(u)));
    assert_eq!(kids(&d, div), [n, u]);
    d.clear_records();
    // The next sibling replacing its previous: step 3 skips it as the
    // reference, and its leaving is recorded with child still beside it.
    d.replace_child(div, u, n, f).unwrap();
    assert_eq!(kids(&d, div), [u]);
    assert_eq!(tree(record(&d, 0)), (div, vec![], vec![u], Some(n), None));
    assert_eq!(tree(record(&d, 1)), (div, vec![u], vec![n], None, None));
    d.clear_records();
    // The previous sibling replacing its next: step 4's previousSibling is
    // child's, node itself.
    let x = d.create_text("x", f).unwrap();
    let y = d.create_text("y", f).unwrap();
    d.append_child(div, x, f).unwrap();
    d.append_child(div, y, f).unwrap();
    d.clear_records();
    d.replace_child(div, x, y, f).unwrap();
    assert_eq!(kids(&d, div), [u, x]);
    assert_eq!(
        tree(record(&d, 0)),
        (div, vec![], vec![x], Some(u), Some(y))
    );
    assert_eq!(tree(record(&d, 1)), (div, vec![x], vec![y], Some(x), None));
    d.clear_records();
    // An empty fragment: added nothing, no record of the fragment.
    let fragment = d.create_fragment(f).unwrap();
    d.replace_child(div, fragment, u, f).unwrap();
    assert_eq!(d.records().count(), 1);
    assert_eq!(tree(record(&d, 0)), (div, vec![], vec![u], None, Some(x)));
    assert_eq!(kids(&d, div), [x]);
    invariants(&d);
}
// "Replace all", step 6, through replaceChildren.
#[test]
fn records_for_replacing_all() {
    let mut d = open("<div id=d><i id=i></i><b id=b></b></div><s id=s></s>");
    let (div, i, b, s) = (
        by_id(&d, "d"),
        by_id(&d, "i"),
        by_id(&d, "b"),
        by_id(&d, "s"),
    );
    let f = &mut plenty();
    // A child of the parent: removed with the rest, no record of its own.
    d.replace_children(div, Some(b), f).unwrap();
    assert_eq!(d.records().count(), 1);
    assert_eq!(tree(record(&d, 0)), (div, vec![b], vec![i, b], None, None));
    d.clear_records();
    // A node from elsewhere: its old parent records its leaving first.
    d.replace_children(div, Some(s), f).unwrap();
    let bd = body(&d);
    assert_eq!(tree(record(&d, 0)), (bd, vec![], vec![s], Some(div), None));
    assert_eq!(tree(record(&d, 1)), (div, vec![s], vec![b], None, None));
    d.clear_records();
    d.replace_children(div, None, f).unwrap();
    assert_eq!(tree(record(&d, 0)), (div, vec![], vec![s], None, None));
    d.clear_records();
    // Nothing removed, nothing added: no record.
    d.replace_children(div, None, f).unwrap();
    assert_eq!(d.records().count(), 0);
    let fragment = d.create_fragment(f).unwrap();
    d.append_child(fragment, i, f).unwrap();
    d.clear_records();
    d.replace_children(div, Some(fragment), f).unwrap();
    assert_eq!(tree(record(&d, 0)), (fragment, vec![], vec![i], None, None));
    assert_eq!(tree(record(&d, 1)), (div, vec![i], vec![], None, None));
    invariants(&d);
}
// "Change", "append" and "remove" an attribute queue an attributes
// record with the old value (https://dom.spec.whatwg.org/#concept-element-attributes-change).
#[test]
fn records_for_attributes() {
    let mut d = open("<p id=p class=a><svg id=s xlink:href=h></svg>");
    let (p, s) = (by_id(&d, "p"), by_id(&d, "s"));
    let f = &mut plenty();
    d.set_attribute(p, "class", "b", f).unwrap();
    d.set_attribute(p, "class", "b", f).unwrap();
    d.set_attribute(p, "title", "t", f).unwrap();
    assert!(d.remove_attribute(p, "class", f).unwrap());
    assert!(!d.remove_attribute(p, "class", f).unwrap());
    let seen: Vec<_> = d
        .records()
        .map(|r| (r.kind, r.target, r.attribute_name, r.old_value))
        .collect();
    let kind = RecordKind::Attributes;
    assert_eq!(
        seen,
        [
            (kind, p, Some("class"), Some("a")),
            (kind, p, Some("class"), Some("b")),
            (kind, p, Some("title"), None),
            (kind, p, Some("class"), Some("b")),
        ]
    );
    assert!(d
        .records()
        .all(|r| r.added.is_empty() && r.removed.is_empty()));
    d.clear_records();
    // A namespaced attribute matches by its qualified name.
    d.set_attribute(s, "xlink:href", "g", f).unwrap();
    let r = record(&d, 0);
    assert_eq!(
        (r.attribute_name, r.attribute_namespace, r.old_value),
        (Some("href"), AttributeNamespace::XLink, Some("h"))
    );
    assert!(!d.remove_attribute(s, "href", f).unwrap());
    assert!(d.remove_attribute(s, "xlink:href", f).unwrap());
    let n = d.node(p).unwrap().element().unwrap();
    assert_eq!(n.attribute("title"), Some("t"));
    assert_eq!(n.attribute("class"), None);
    let text = d.create_text("x", f).unwrap();
    refused(&mut d, MutationError::Kind, |d| {
        d.set_attribute(text, "a", "b", &mut plenty())
    });
    invariants(&d);
}
// CharacterData's "replace data" queues a characterData record with the
// old data (https://dom.spec.whatwg.org/#concept-cd-replace).
#[test]
fn records_for_character_data() {
    let mut d = open("<p id=p>old<!--c-->");
    let p = by_id(&d, "p");
    let (text, comment) = (kids(&d, p)[0], kids(&d, p)[1]);
    let f = &mut plenty();
    d.set_data(text, "new", f).unwrap();
    d.set_data(comment, "d", f).unwrap();
    let seen: Vec<_> = d
        .records()
        .map(|r| (r.kind, r.target, r.old_value, r.attribute_name))
        .collect();
    let kind = RecordKind::CharacterData;
    assert_eq!(
        seen,
        [
            (kind, text, Some("old"), None),
            (kind, comment, Some("c"), None)
        ]
    );
    assert_eq!(d.node(text).unwrap().text(), Some("new"));
    refused(&mut d, MutationError::Kind, |d| {
        d.set_data(p, "x", &mut plenty())
    });
    invariants(&d);
}
// The queue holds MAX_RECORDS; past it every record is dropped, counted,
// until the caller drains it.
#[test]
fn records_past_the_queue_are_dropped() {
    let mut d = open("<p id=p><i id=i></i></p><b id=b></b>");
    let (p, i, b) = (by_id(&d, "p"), by_id(&d, "i"), by_id(&d, "b"));
    let f = &mut plenty();
    for n in 0..MAX_RECORDS - 1 {
        d.set_attribute(p, "n", if n % 2 == 0 { "a" } else { "b" }, f)
            .unwrap();
    }
    // A move's two records: the first fits, the second is dropped.
    d.append_child(b, i, f).unwrap();
    assert_eq!(d.records().count(), MAX_RECORDS);
    assert_eq!(d.dropped_records(), 1);
    assert_eq!(
        kids(&d, b),
        [i],
        "a dropped record does not refuse the edit"
    );
    let t = d.create_text("t", f).unwrap();
    d.set_data(t, "u", f).unwrap();
    assert_eq!(d.dropped_records(), 2);
    d.clear_records();
    assert_eq!((d.records().count(), d.dropped_records()), (0, 0));
    // A queue exactly full drops the next record.
    for _ in 0..MAX_RECORDS {
        d.set_attribute(p, "n", "c", f).unwrap();
    }
    assert_eq!((d.records().count(), d.dropped_records()), (MAX_RECORDS, 0));
    d.set_attribute(p, "n", "d", f).unwrap();
    assert_eq!((d.records().count(), d.dropped_records()), (MAX_RECORDS, 1));
    d.clear_records();
    d.remove_child(b, i, f).unwrap();
    assert_eq!(tree(record(&d, 0)), (b, vec![], vec![i], None, None));
    d.clear_records();
    // The node lists are bounded too: a record whose nodes do not fit is
    // dropped, and so is every later one, even one that would fit.
    for _ in 0..MAX_RECORD_NODES - 1 {
        d.record_nodes.try_push(p).unwrap();
    }
    d.append_child(b, i, f).unwrap();
    assert_eq!((d.records().count(), d.dropped_records()), (1, 0));
    d.clear_records();
    for _ in 0..MAX_RECORD_NODES - 1 {
        d.record_nodes.try_push(p).unwrap();
    }
    let n = d.create_text("n", f).unwrap();
    d.replace_child(b, n, i, f).unwrap();
    assert_eq!((d.records().count(), d.dropped_records()), (0, 1));
    d.remove_child(b, n, f).unwrap();
    assert_eq!((d.records().count(), d.dropped_records()), (0, 2));
    d.set_attribute(p, "m", "x", f).unwrap();
    assert_eq!((d.records().count(), d.dropped_records()), (0, 3));
    d.clear_records();
    invariants(&d);
}

// The snapshot (td-js/DESIGN.md, "Rendering updates"): an immutable copy
// holding the same ids, untouched by later edits.
#[test]
fn a_snapshot_holds_the_same_ids() {
    let mut d = open("<!doctype html><p id=p class=c>text<template><b></b></template>");
    let p = by_id(&d, "p");
    let f = &mut plenty();
    let gone = d.create_text("gone", f).unwrap();
    d.free(gone).unwrap();
    let n = d.create_element("span", Namespace::Html, f).unwrap();
    d.append_child(p, n, f).unwrap();
    let memory = td_alloc::Budget::new(1 << 24).unwrap();
    let snapshot = d.snapshot(&memory).unwrap();
    assert!(memory.used() > 0);
    assert!(snapshot.budget().ptr_eq(&memory));
    let mut live = String::new();
    let mut copy = String::new();
    serialize(d.document(), d.root(), &mut live);
    serialize(&snapshot, snapshot.root(), &mut copy);
    assert_eq!(live, copy);
    assert_eq!(snapshot.charged_bytes(), d.live_bytes());
    assert_eq!(
        snapshot.nodes().map(|(id, _)| id).collect::<Vec<_>>(),
        d.document().nodes().map(|(id, _)| id).collect::<Vec<_>>()
    );
    assert_eq!(snapshot.node(n).unwrap().parent(), Some(p));
    d.set_attribute(p, "class", "changed", f).unwrap();
    d.remove_child(p, n, f).unwrap();
    d.free(n).unwrap();
    assert!(snapshot.node(n).is_some());
    assert_eq!(
        snapshot
            .node(p)
            .unwrap()
            .element()
            .unwrap()
            .attribute("class"),
        Some("c")
    );
    let mut later = String::new();
    serialize(&snapshot, snapshot.root(), &mut later);
    assert_eq!(later, copy);
    // Dropping it returns its storage.
    drop(snapshot);
    assert_eq!(memory.used(), td_alloc::Budget::metadata_bytes());
}

// Fuel: every step is paid before the edit changes anything, so too
// little refuses with the document as it was.
#[test]
fn too_little_fuel_changes_nothing() {
    type Edit = fn(&mut MutableDocument, &mut Fuel) -> Result<(), MutationError>;
    let edits: [Edit; 7] = [
        |d, f| d.create_element("template", Namespace::Html, f).map(|_| ()),
        |d, f| {
            let (p, s) = (by_id(d, "p"), by_id(d, "s"));
            d.insert_before(p, s, None, f)
        },
        |d, f| {
            let (p, s) = (by_id(d, "p"), by_id(d, "s"));
            let first = kids(d, p)[0];
            d.replace_child(p, s, first, f)
        },
        |d, f| {
            let p = by_id(d, "p");
            d.replace_children(p, None, f)
        },
        |d, f| {
            let p = by_id(d, "p");
            d.set_attribute(p, "title", "long value", f)
        },
        |d, f| {
            let p = by_id(d, "p");
            d.remove_attribute(p, "class", f).map(|_| ())
        },
        |d, f| {
            let p = by_id(d, "p");
            let first = kids(d, p)[0];
            d.set_data(first, "replacement", f)
        },
    ];
    for edit in edits {
        let mut steps = 0;
        loop {
            let mut d = open("<p id=p class=c>x<i></i><b></b></p><s id=s><u></u></s>");
            let before = state(&d);
            let mut fuel = Fuel::new(steps);
            match edit(&mut d, &mut fuel) {
                Ok(()) => break,
                Err(error) => {
                    assert_eq!(error, MutationError::Work);
                    assert_eq!(state(&d), before);
                    invariants(&d);
                }
            }
            steps += 1;
            assert!(steps < 1000);
        }
        assert!(steps > 0);
    }
}
#[test]
fn a_refused_edit_after_some_fuel_leaves_the_tree() {
    let mut d = open("<p id=p class=c>x</p><s id=s><u></u></s>");
    let (p, s) = (by_id(&d, "p"), by_id(&d, "s"));
    for steps in 0..4 {
        refused(&mut d, MutationError::Work, |d| {
            d.append_child(p, s, &mut Fuel::new(steps))
        });
    }
}

// td-alloc refusal: with the budget stepped up from too little, each
// refused edit returns its resource error and leaves the document as it
// was, and a later edit with room succeeds (td-alloc/DESIGN.md,
// "Reservation admission and failure tests").
#[test]
fn allocation_refusal_changes_nothing() {
    let input = "<p id=p>x</p>";
    let mut extra = 0;
    let mut refusals = 0;
    loop {
        let memory = td_alloc::Budget::new(1 << 20).unwrap();
        let parsed = parse_with_budget(input, ParseLimits::default(), &memory).unwrap();
        let mut d = MutableDocument::new(parsed, ParseLimits::default()).unwrap();
        let p = by_id(&d, "p");
        let text = kids(&d, p)[0];
        let room = memory.limit() - memory.used();
        // Hold all but `extra` bytes of the budget, then try each edit.
        let hold = memory.charge(room.saturating_sub(extra)).unwrap();
        let mut all = true;
        for edit in 0..8 {
            let before = state(&d);
            let f = &mut plenty();
            let result = match edit {
                0 => d.set_attribute(p, "data-long", "a long attribute value", f),
                1 => d.set_attribute(p, "id", "a longer id value", f),
                2 => d.set_data(text, "a much longer piece of text", f),
                3 => d.create_element("template", Namespace::Html, f).map(|_| ()),
                4 => d.append_child(p, text, f),
                5 => d.remove_attribute(p, "id", f).map(|_| ()),
                6 => d.create_comment("comment data", f).map(|_| ()),
                _ => d.snapshot(&memory).map(drop),
            };
            match result {
                Ok(()) => {}
                Err(MutationError::Bytes | MutationError::Allocation) => {
                    all = false;
                    refusals += 1;
                    assert_eq!(state(&d), before, "edit {edit} with {extra}");
                    invariants(&d);
                }
                Err(other) => panic!("{other:?}"),
            }
        }
        drop(hold);
        if all {
            break;
        }
        extra += 16;
        assert!(extra < 1 << 16);
    }
    assert!(refusals > 10);
}
// HTML integration points stay cached as the parser keeps them.
#[test]
fn integration_points_follow_edits() {
    let mut d = open("");
    let f = &mut plenty();
    let object = d
        .create_element("foreignObject", Namespace::Svg, f)
        .unwrap();
    assert!(d.node(object).unwrap().element().unwrap().html_integration);
    let a = d
        .create_element("annotation-xml", Namespace::MathMl, f)
        .unwrap();
    let integration = |d: &MutableDocument| d.node(a).unwrap().element().unwrap().html_integration;
    assert!(!integration(&d));
    d.set_attribute(a, "encoding", "TEXT/HTML", f).unwrap();
    assert!(integration(&d));
    d.set_attribute(a, "encoding", "x", f).unwrap();
    assert!(!integration(&d));
    d.set_attribute(a, "encoding", "application/xhtml+xml", f)
        .unwrap();
    assert!(integration(&d));
    d.remove_attribute(a, "encoding", f).unwrap();
    assert!(!integration(&d));
}

// A seeded run of random edits, valid and not, against a model of each
// parent's children: after every step the links agree with the model and
// with each other, depth and counts hold, and a refused edit changed
// nothing.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}
type Model = BTreeMap<NodeId, Vec<NodeId>>;
fn model_of(d: &MutableDocument) -> Model {
    d.document()
        .nodes()
        .map(|(id, _)| (id, kids(d, id)))
        .collect()
}
fn model_parent(m: &Model, id: NodeId) -> Option<NodeId> {
    m.iter()
        .find(|(_, children)| children.contains(&id))
        .map(|(p, _)| *p)
}
fn model_detach(m: &mut Model, id: NodeId) {
    if let Some(p) = model_parent(m, id) {
        m.get_mut(&p).unwrap().retain(|c| *c != id);
    }
}
fn model_insert(
    m: &mut Model,
    fragment: bool,
    node: NodeId,
    parent: NodeId,
    before: Option<NodeId>,
) {
    let moving = if fragment {
        std::mem::take(m.get_mut(&node).unwrap())
    } else {
        model_detach(m, node);
        vec![node]
    };
    let list = m.get_mut(&parent).unwrap();
    let at = before.map_or(list.len(), |b| list.iter().position(|c| *c == b).unwrap());
    list.splice(at..at, moving);
}
fn model_depth(m: &Model) -> usize {
    let parents: BTreeMap<NodeId, NodeId> = m
        .iter()
        .flat_map(|(p, cs)| cs.iter().map(move |c| (*c, *p)))
        .collect();
    m.keys()
        .map(|id| {
            let mut depth = 0;
            let mut at = *id;
            while let Some(p) = parents.get(&at) {
                depth += 1;
                at = *p;
            }
            depth
        })
        .max()
        .unwrap_or(0)
}
fn next_sibling(m: &Model, id: NodeId) -> Option<NodeId> {
    let p = model_parent(m, id)?;
    let list = &m[&p];
    let at = list.iter().position(|c| *c == id)?;
    list.get(at + 1).copied()
}
// Fragments the random edits set as a node's inner HTML: tables,
// templates, foreign content, nesting past the depth limit.
const MARKUPS: &[&str] = &[
    "",
    "text",
    "<p>a<b>b</b></p>",
    "<td>cell<tr><td>",
    "<template><i>t</i></template>",
    "<div><div><div><div><div>deep",
    "<svg><g><path/></g></svg><math><mi>x",
    "<!--c--><select><option>o",
    "<table><tr><td>x</table>y",
    "<noscript><p>n</p></noscript>",
];
// Where the inner HTML of `id` lands: a template's contents, else it.
fn inner_target(d: &MutableDocument, id: NodeId) -> NodeId {
    match d.node(id).and_then(|n| n.element()) {
        Some(e) if e.namespace == Namespace::Html && e.name == "template" => {
            e.template_contents.unwrap()
        }
        _ => id,
    }
}
// Whether `target` is an ancestor of `id`, through templates' hosts.
fn under(d: &MutableDocument, id: NodeId, target: NodeId) -> bool {
    let mut at = id;
    loop {
        if at == target {
            return true;
        }
        at = match d.node(at).unwrap().parent() {
            Some(parent) => parent,
            None => match d.slots[at.index()].host {
                Some(host) => host,
                None => return false,
            },
        };
    }
}
#[test]
fn random_edits_keep_the_tree_whole() {
    for seed in [1u64, 2, 3, 0x5eed, 0xdead_beef] {
        let limits = ParseLimits {
            depth: 7,
            nodes: 90,
            attributes: 40,
            attributes_per_tag: 4,
            ..ParseLimits::default()
        };
        let input = "<!doctype html><div id=a class=x><p>one<b>two</b></p><!--c--></div><template><i>t</i></template><ul><li>1<li>2</ul>";
        let mut d =
            MutableDocument::new(parse_with_limits(input, limits).unwrap(), limits).unwrap();
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut freed: Vec<NodeId> = Vec::new();
        let mut successes = BTreeMap::<&str, usize>::new();
        for step in 0..4000 {
            let live: Vec<NodeId> = d.document().nodes().map(|(id, _)| id).collect();
            let pick = |rng: &mut Rng| -> NodeId {
                if !freed.is_empty() && rng.below(20) == 0 {
                    freed[rng.below(freed.len())]
                } else {
                    live[rng.below(live.len())]
                }
            };
            let (mut a, b, mut c) = (pick(&mut rng), pick(&mut rng), pick(&mut rng));
            let mut markup = "";
            let mut options = ParseOptions::default();
            let before = state(&d);
            let mut model = model_of(&d);
            // Mostly a reference child that is the parent's, and a parent
            // that is the removed node's, so edits often succeed.
            if rng.below(4) != 0 {
                if let Some(children) = model.get(&a).filter(|k| !k.is_empty()) {
                    c = children[rng.below(children.len())];
                }
            }
            let op = rng.below(13);
            if op == 5 && rng.below(4) != 0 {
                if let Some(p) = model_parent(&model, b) {
                    a = p;
                }
            }
            // Mostly an element to set the inner HTML of.
            if op == 12 && rng.below(4) != 0 {
                let elements: Vec<NodeId> = live
                    .iter()
                    .copied()
                    .filter(|id| d.node(*id).is_some_and(|n| n.element().is_some()))
                    .collect();
                if !elements.is_empty() {
                    a = elements[rng.below(elements.len())];
                }
            }
            let maybe = if rng.below(3) == 0 { None } else { Some(c) };
            let fragment = d
                .node(b)
                .is_some_and(|n| matches!(n.kind(), NodeKind::DocumentFragment));
            let mut fuel = if rng.below(40) == 0 {
                Fuel::new(rng.below(6))
            } else {
                plenty()
            };
            let f = &mut fuel;
            let (name, result) = match op {
                0 => ("create_element", {
                    let name = ["div", "span", "template", "p"][rng.below(4)];
                    d.create_element(name, Namespace::Html, f).map(|id| {
                        model = model_of(&d);
                        let _ = id;
                    })
                }),
                1 => (
                    "create_text",
                    d.create_text("text", f).map(|_| model = model_of(&d)),
                ),
                2 => (
                    "create_fragment",
                    d.create_fragment(f).map(|_| model = model_of(&d)),
                ),
                3 | 4 => ("insert_before", {
                    let reference = if maybe == Some(b) {
                        next_sibling(&model, b)
                    } else {
                        maybe
                    };
                    let r = d.insert_before(a, b, maybe, f);
                    if r.is_ok() {
                        model_insert(&mut model, fragment, b, a, reference);
                    }
                    r
                }),
                5 => ("remove_child", {
                    let r = d.remove_child(a, b, f);
                    if r.is_ok() {
                        model_detach(&mut model, b);
                    }
                    r
                }),
                6 => ("replace_child", {
                    let mut reference = next_sibling(&model, c);
                    if reference == Some(b) {
                        reference = next_sibling(&model, b);
                    }
                    let r = d.replace_child(a, b, c, f);
                    if r.is_ok() {
                        model_detach(&mut model, c);
                        model_insert(&mut model, fragment, b, a, reference);
                    }
                    r
                }),
                7 => ("replace_children", {
                    let node = if rng.below(4) == 0 { None } else { Some(b) };
                    let r = d.replace_children(a, node, f);
                    if r.is_ok() {
                        for child in std::mem::take(model.get_mut(&a).unwrap()) {
                            let _ = child;
                        }
                        if let Some(node) = node {
                            model_insert(&mut model, fragment, node, a, None);
                        }
                    }
                    r
                }),
                8 => ("set_attribute", {
                    let name = ["class", "id", "x", "y", "z"][rng.below(5)];
                    d.set_attribute(a, name, "v", f)
                }),
                9 => (
                    "remove_attribute",
                    d.remove_attribute(a, "class", f).map(|_| ()),
                ),
                10 => (
                    "set_data",
                    d.set_data(a, ["", "data", "longer data"][rng.below(3)], f),
                ),
                11 => ("free", {
                    let r = d.free(a);
                    if r.is_ok() {
                        model_detach(&mut model, a);
                        model.remove(&a);
                        freed.push(a);
                    }
                    r
                }),
                _ => ("set_inner_html", {
                    markup = MARKUPS[rng.below(MARKUPS.len())];
                    options.scripting = rng.below(2) == 0;
                    let r = d.set_inner_html(a, markup, options, f);
                    if r.is_ok() {
                        // Every node kept keeps its children, but the
                        // target's are new, and every new node lies under
                        // the target, through templates' contents.
                        let target = inner_target(&d, a);
                        let after = model_of(&d);
                        for (id, children) in &model {
                            if *id != target {
                                assert_eq!(
                                    after.get(id),
                                    Some(children),
                                    "seed {seed} step {step}"
                                );
                            }
                        }
                        for id in after.keys().filter(|id| !model.contains_key(id)) {
                            assert!(under(&d, *id, target), "seed {seed} step {step}");
                        }
                        for id in &after[&target] {
                            assert!(!model.contains_key(id));
                        }
                        model = after;
                    }
                    r
                }),
            };
            invariants(&d);
            match result {
                Ok(()) => {
                    *successes.entry(name).or_default() += 1;
                    assert_eq!(model_of(&d), model, "seed {seed} step {step} {name}");
                }
                Err(error) => {
                    assert_eq!(
                        state(&d),
                        before,
                        "seed {seed} step {step} {name} {error:?}"
                    );
                    if error == MutationError::Depth {
                        // Refused only when the edit would pass the limit.
                        let mut deeper = model.clone();
                        match name {
                            "insert_before" => {
                                let reference = if maybe == Some(b) {
                                    next_sibling(&deeper, b)
                                } else {
                                    maybe
                                };
                                model_insert(&mut deeper, fragment, b, a, reference);
                            }
                            "replace_child" => {
                                let mut reference = next_sibling(&deeper, c);
                                if reference == Some(b) {
                                    reference = next_sibling(&deeper, b);
                                }
                                model_detach(&mut deeper, c);
                                model_insert(&mut deeper, fragment, b, a, reference);
                            }
                            "replace_children" => {
                                deeper.get_mut(&a).unwrap().clear();
                                model_insert(&mut deeper, fragment, b, a, None);
                            }
                            "set_inner_html" => {
                                // The same edit with no depth limit.
                                let copy = d.snapshot(d.budget()).unwrap();
                                let mut wide =
                                    MutableDocument::new(copy, ParseLimits::default()).unwrap();
                                wide.set_inner_html(a, markup, options, &mut plenty())
                                    .unwrap();
                                deeper = model_of(&wide);
                            }
                            _ => panic!("{name} refused for depth"),
                        }
                        assert!(
                            model_depth(&deeper) > limits.depth,
                            "seed {seed} step {step}"
                        );
                    }
                }
            }
            if step % 64 == 0 {
                d.clear_records();
            }
        }
        for name in [
            "create_element",
            "insert_before",
            "remove_child",
            "replace_child",
            "replace_children",
            "set_attribute",
            "set_data",
            "free",
            "set_inner_html",
        ] {
            assert!(
                successes.get(name).is_some_and(|n| *n > 5),
                "seed {seed}: {name} {successes:?}"
            );
        }
    }
}

// "Insert" step 3: an empty fragment inserts nothing, so even at the
// depth limit it is no refusal and no record; "replace all" with it
// records only what it removed.
#[test]
fn an_empty_fragment_is_no_deeper() {
    let limits = ParseLimits {
        depth: 4,
        ..ParseLimits::default()
    };
    let mut d = MutableDocument::new(parse("").unwrap(), limits).unwrap();
    let (_, leaf) = chain(&mut d, 4);
    let f = &mut plenty();
    let empty = d.create_fragment(f).unwrap();
    d.clear_records();
    d.append_child(leaf, empty, f).unwrap();
    d.replace_children(leaf, Some(empty), f).unwrap();
    assert_eq!(d.records().count(), 0);
    let x = d.create_text("x", f).unwrap();
    d.append_child(empty, x, f).unwrap();
    refused(&mut d, MutationError::Depth, |d| {
        d.append_child(leaf, empty, &mut plenty())
    });
    invariants(&d);
}
// A document taken under limits lower than its parse's is held to each
// per-item bound too.
#[test]
fn a_document_past_lower_item_limits_is_refused() {
    let input = "<p id=abcdef title=long-value class=a>";
    for (limits, error) in [
        (
            ParseLimits {
                name_bytes: 4,
                ..ParseLimits::default()
            },
            MutationError::NameBytes,
        ),
        (
            ParseLimits {
                attribute_bytes: 5,
                ..ParseLimits::default()
            },
            MutationError::AttributeBytes,
        ),
        (
            ParseLimits {
                attributes_per_tag: 2,
                ..ParseLimits::default()
            },
            MutationError::AttributesPerTag,
        ),
    ] {
        assert_eq!(
            MutableDocument::new(parse(input).unwrap(), limits).err(),
            Some(error)
        );
    }
    let fits = ParseLimits {
        name_bytes: 5,
        attribute_bytes: 10,
        attributes_per_tag: 3,
        ..ParseLimits::default()
    };
    assert!(MutableDocument::new(parse(input).unwrap(), fits).is_ok());
}
// The old values the queue holds are bounded: one past MAX_RECORD_BYTES
// drops its record, and every later one, until the queue is drained.
#[test]
fn old_values_past_the_byte_bound_are_dropped() {
    let mut d = open("<p id=p>x");
    let p = by_id(&d, "p");
    let text = kids(&d, p)[0];
    let f = &mut plenty();
    let half = "a".repeat(MAX_RECORD_BYTES / 2);
    // Old values "x", half less a byte and half: exactly the bound, kept.
    d.set_data(text, &half[1..], f).unwrap();
    d.set_data(text, &half, f).unwrap();
    d.set_data(text, "c", f).unwrap();
    assert_eq!((d.records().count(), d.dropped_records()), (3, 0));
    // One byte more is dropped, and so is every later record.
    d.set_data(text, "d", f).unwrap();
    assert_eq!((d.records().count(), d.dropped_records()), (3, 1));
    d.set_attribute(p, "id", "q", f).unwrap();
    assert_eq!((d.records().count(), d.dropped_records()), (3, 2));
    d.clear_records();
    d.set_data(text, &half, f).unwrap();
    d.set_data(text, "y", f).unwrap();
    assert_eq!(record(&d, 1).old_value.map(str::len), Some(half.len()));
    invariants(&d);
}
// Fuel: a lookup spends a step an attribute and a byte of the name it
// compares, as written with its prefix, and a removal a step for each
// attribute shifted down a place, as a parse charges its own.
#[test]
fn attribute_lookups_spend_the_bytes_compared() {
    let mut name = [b'a'; 101];
    let long = std::str::from_utf8(&name[..100]).unwrap();
    let mut d = open("<p id=p><svg id=s xlink:href=x>");
    let (p, s) = (by_id(&d, "p"), by_id(&d, "s"));
    for (name, value) in [(long, "1"), ("b", "2"), ("c", "3")] {
        d.set_attribute(p, name, value, &mut plenty()).unwrap();
    }
    // A miss sharing the long name's bytes: id 2, the long name 100, b
    // and c 1 each, and a step for each of the four.
    name[100] = b'x';
    let miss = std::str::from_utf8(&name).unwrap();
    let mut f = Fuel::new(1000);
    assert!(!d.remove_attribute(p, miss, &mut f).unwrap());
    assert_eq!(f.left(), 1000 - (1 + 3 + 101 + 2 + 2));
    let long = std::str::from_utf8(&name[..100]).unwrap();
    let mut f = Fuel::new(1000);
    d.set_attribute(p, long, "v", &mut f).unwrap();
    assert_eq!(f.left(), 1000 - (1 + 3 + 101 + 100 + 1));
    // The first of four removed shifts the other three.
    let mut f = Fuel::new(1000);
    assert!(d.remove_attribute(p, "id", &mut f).unwrap());
    assert_eq!(f.left(), 1000 - (1 + 3 + 3));
    let mut f = Fuel::new(1000);
    assert!(d.remove_attribute(s, "xlink:href", &mut f).unwrap());
    assert_eq!(f.left(), 1000 - (1 + 3 + 11));
    invariants(&d);
}
// A drain keeps a small queue's storage for the next task and returns
// a burst's to the budget.
#[test]
fn draining_a_burst_returns_its_storage() {
    let memory = td_alloc::Budget::new(1 << 24).unwrap();
    let input = "<p id=p><i id=i></i></p>";
    let parsed = parse_with_budget(input, ParseLimits::default(), &memory).unwrap();
    let mut d = MutableDocument::new(parsed, ParseLimits::default()).unwrap();
    let (p, i) = (by_id(&d, "p"), by_id(&d, "i"));
    let f = &mut plenty();
    for _ in 0..8 {
        d.append_child(p, i, f).unwrap();
    }
    d.clear_records();
    assert!((16..=KEPT_RECORDS).contains(&d.records.capacity()));
    assert!((16..=KEPT_RECORD_NODES).contains(&d.record_nodes.capacity()));
    for n in 0..1000 {
        d.set_attribute(p, "n", if n % 2 == 0 { "a" } else { "b" }, f)
            .unwrap();
        d.append_child(p, i, f).unwrap();
    }
    assert!(d.records.capacity() > KEPT_RECORDS);
    assert!(d.record_nodes.capacity() > KEPT_RECORD_NODES);
    let busy = memory.used();
    d.clear_records();
    assert_eq!((d.records.capacity(), d.record_nodes.capacity()), (0, 0));
    assert!(memory.used() < busy);
    d.set_attribute(p, "n", "c", f).unwrap();
    assert_eq!(record(&d, 0).old_value, Some("b"));
    invariants(&d);
}
// An edit whose record its old value's size drops reserves no queue
// storage for it, so a tight budget cannot refuse the edit for it.
#[test]
fn a_record_dropped_for_its_bytes_takes_no_storage() {
    let mut d = open("<p id=p>x");
    let p = by_id(&d, "p");
    let text = kids(&d, p)[0];
    let f = &mut plenty();
    let memory = td_alloc::Budget::new(1 << 24).unwrap();
    let bytes = td_alloc::BudgetVec::filled(&memory, MAX_RECORD_BYTES / 2 + 1, b'a').unwrap();
    let half = std::str::from_utf8(&bytes).unwrap();
    d.set_data(text, half, f).unwrap();
    d.set_data(text, "y", f).unwrap();
    d.set_data(text, half, f).unwrap();
    while d.records.len() < d.records.capacity() {
        d.set_attribute(p, "n", "a", f).unwrap();
    }
    let capacity = d.records.capacity();
    // Old values past the bound with this one: dropped, nothing grown.
    d.set_data(text, "z", f).unwrap();
    assert_eq!(d.dropped_records(), 1);
    assert_eq!(d.records.capacity(), capacity);
    invariants(&d);
}
// A refusal checked in constant time comes before the bytes are paid,
// so one step of fuel reaches it; an edit made pays them all.
#[test]
fn constant_checks_come_before_the_copy_is_paid() {
    let probe = open("<p id=p>x");
    let limits = ParseLimits {
        nodes: probe.live_nodes(),
        attributes: probe.live_attributes(),
        attributes_per_tag: 1,
        bytes: probe.live_bytes() + 8,
        ..ParseLimits::default()
    };
    let mut d = MutableDocument::new(parse("<p id=p>x").unwrap(), limits).unwrap();
    let p = by_id(&d, "p");
    let text = kids(&d, p)[0];
    let bd = body(&d);
    // An attribute edit on `p` walks its one attribute, `id`, first: a
    // step and the two bytes compared.
    for (error, steps, edit) in [
        (MutationError::Kind, 1, 0),
        (MutationError::Bytes, 1, 1),
        (MutationError::Nodes, 1, 2),
        (MutationError::Nodes, 1, 3),
        (MutationError::Nodes, 1, 4),
        (MutationError::AttributesPerTag, 4, 5),
        (MutationError::Attributes, 1, 6),
        (MutationError::Bytes, 4, 7),
    ] {
        let mut fuel = Fuel::new(steps);
        refused(&mut d, error, |d| match edit {
            0 => d.set_data(p, "long data", &mut fuel),
            1 => d.set_data(text, "much longer data", &mut fuel),
            2 => d.create_text("long data", &mut fuel).map(|_| ()),
            3 => d.create_comment("long data", &mut fuel).map(|_| ()),
            4 => d
                .create_element("section", Namespace::Html, &mut fuel)
                .map(|_| ()),
            5 => d.set_attribute(p, "title", "long value", &mut fuel),
            6 => d.set_attribute(bd, "title", "long value", &mut fuel),
            _ => d.set_attribute(p, "id", "a much longer value", &mut fuel),
        });
        assert_eq!(fuel.left(), 0, "{edit}");
    }
    let mut fuel = Fuel::new(4);
    d.set_data(text, "abc", &mut fuel).unwrap();
    assert_eq!(fuel.left(), 0);
    refused(&mut d, MutationError::Work, |d| {
        d.set_data(text, "abcd", &mut Fuel::new(4))
    });
}
// A prefixed attribute is held to the name bound as markup wrote it,
// by the parse, a document taken and an edit alike.
#[test]
fn a_prefixed_name_counts_its_prefix() {
    let input = "<svg id=s xlink:href=x></svg>";
    let short = ParseLimits {
        name_bytes: 6,
        ..ParseLimits::default()
    };
    assert_eq!(
        parse_with_limits(input, short).err(),
        Some(ParseError::NameBytes)
    );
    assert_eq!(
        MutableDocument::new(parse(input).unwrap(), short).err(),
        Some(MutationError::NameBytes)
    );
    let fits = ParseLimits {
        name_bytes: 10,
        ..ParseLimits::default()
    };
    let mut d = MutableDocument::new(parse(input).unwrap(), fits).unwrap();
    let s = by_id(&d, "s");
    d.set_attribute(s, "xlink:href", "y", &mut plenty())
        .unwrap();
    assert_eq!(record(&d, 0).old_value, Some("x"));
    invariants(&d);
}
// Live, free and retired slots never pass MAX_NODES: with one slot
// retired and the rest live, a node that needs a new slot is refused in
// admission, its copy unpaid, though the live count is under its limit.
#[test]
fn retired_slots_refuse_before_the_copy_is_paid() {
    let mut d = open("");
    let f = &mut plenty();
    let first = d.create_comment("", f).unwrap();
    let mut id = first;
    while id.index() == first.index() {
        d.free(id).unwrap();
        id = d.create_comment("", f).unwrap();
    }
    assert_eq!(d.retired_slots(), 1);
    while d.doc.nodes.len() < MAX_NODES {
        d.create_comment("", f).unwrap();
    }
    assert!(d.live_nodes() < d.limits().nodes);
    let mut fuel = Fuel::new(1);
    refused(&mut d, MutationError::Nodes, |d| {
        d.create_comment("long data", &mut fuel).map(|_| ())
    });
    assert_eq!(fuel.left(), 0);
    let mut fuel = Fuel::new(1);
    refused(&mut d, MutationError::Nodes, |d| {
        d.create_element("section", Namespace::Html, &mut fuel)
            .map(|_| ())
    });
    assert_eq!(fuel.left(), 0);
    // A freed slot is reused, so one more node fits again.
    d.free(id).unwrap();
    d.create_comment("long data", f).unwrap();
    invariants(&d);
}

#[test]
fn an_edit_of_a_watched_node_is_told_until_all_are_unwatched() {
    let f = &mut plenty();
    let html = "<p id=p>one<i id=i></i></p><b id=b>two</b>";
    type Edit = fn(&mut MutableDocument, NodeId, &mut Fuel) -> Result<(), MutationError>;
    let edits: &[(&str, bool, Edit)] = &[
        ("append", true, |d, p, f| {
            d.append_child(p, by_id(d, "b"), f)
        }),
        ("remove", true, |d, p, f| {
            d.remove_child(p, kids(d, p)[1], f)
        }),
        ("move out", true, |d, p, f| {
            d.append_child(body(d), kids(d, p)[0], f)
        }),
        ("empty", true, |d, p, f| d.set_data(kids(d, p)[0], "", f)),
        ("free a child", true, |d, p, _| d.free(kids(d, p)[1])),
        // Alone, no parent of it is watched.
        ("free", true, |d, p, _| d.free(p)),
        ("text", false, |d, p, f| d.set_data(kids(d, p)[0], "2", f)),
        ("attribute", false, |d, p, f| {
            d.set_attribute(p, "id", "q", f).map(|_| ())
        }),
        ("under a child", false, |d, p, f| {
            d.append_child(kids(d, p)[1], by_id(d, "b"), f)
        }),
        ("elsewhere", false, |d, _, f| {
            d.remove_child(body(d), by_id(d, "b"), f)
        }),
    ];
    for (name, seen, edit) in edits {
        for detached in [false, true] {
            let mut d = open(html);
            let p = by_id(&d, "p");
            if detached {
                d.remove_child(body(&d), p, f).unwrap();
            }
            d.watch(p).unwrap();
            assert!(!d.watched_edit());
            edit(&mut d, p, f).unwrap();
            assert_eq!(d.watched_edit(), *seen, "{name} {detached}");
            invariants(&d);
            d.unwatch();
            assert!(!d.watched_edit());
            d.append_child(body(&d), by_id(&d, "b"), f).unwrap();
            assert!(!d.watched_edit(), "{name} {detached}: watched yet");
        }
    }
}

#[test]
fn script_attributes_respect_explicit_smaller_caller_counts() {
    for (per, total, error) in [
        (1, 2, MutationError::AttributesPerTag),
        (2, 1, MutationError::Attributes),
    ] {
        let limits = ParseLimits {
            attributes_per_tag: per,
            attributes: total,
            ..ParseLimits::default()
        };
        let mut d = MutableDocument::for_script(parse("<body>").unwrap(), limits).unwrap();
        let id = body(&d);
        d.set_attribute(id, "a", "", &mut plenty()).unwrap();
        refused(&mut d, error, |d| {
            d.set_attribute(id, "b", "", &mut plenty())
        });
    }
}

// DOM setAttribute in a page. The tag ceiling belongs to parsing.
// A wide live element still pays for each name compared and stored.
#[test]
fn script_attributes_pay_for_each_edit_after_the_parser_limit() {
    let memory = td_alloc::Budget::new(1 << 20).unwrap();
    let limits = ParseLimits::default();
    let parsed = parse_with_budget("<p>", limits, &memory).unwrap();
    let mut d = MutableDocument::for_script(parsed, limits).unwrap();
    let p = kids(&d, body(&d))[0];
    let mut markup = td_alloc::BudgetString::copy(&memory, "<div").unwrap();
    for n in 0..=limits.attributes_per_tag {
        let mut storage = [0; 24];
        let name = td_alloc::format_into(&mut storage, format_args!("inert-{n}")).unwrap();
        d.set_attribute(p, name, "ok", &mut plenty()).unwrap();
        markup.try_push_str(" ").unwrap();
        markup.try_push_str(name).unwrap();
    }
    markup.try_push_str(">").unwrap();
    assert_eq!(d.live_attributes(), 257);
    let before = state(&d);
    assert_eq!(
        d.set_attribute(p, "next", "v", &mut Fuel::new(256)),
        Err(MutationError::Work)
    );
    let hold = memory.charge(memory.limit() - memory.used()).unwrap();
    assert!(matches!(
        d.set_attribute(p, "next", "v", &mut plenty()),
        Err(MutationError::Bytes | MutationError::Allocation)
    ));
    drop(hold);
    assert_eq!(state(&d), before);
    d.set_attribute(p, "next", "v", &mut plenty()).unwrap();
    let copy = d
        .snapshot_with_fragments(&memory, &[], None, &mut plenty())
        .unwrap();
    assert_eq!(
        copy.node(p).unwrap().element().unwrap().attribute("next"),
        Some("v")
    );
    assert!(matches!(
        d.parse_fragment(p, &markup, ParseOptions::default(), &mut plenty()),
        Err(MutationError::AttributesPerTag)
    ));
}

// Link edits belong to the element across publication, never its slot.
#[test]
fn anchor_links_keep_edits_in_blocks_and_projections_until_freed() {
    let memory = td_alloc::Budget::new(1 << 20).unwrap();
    let mut d = open("<div id=h></div><a id=a href=x></a><a id=b href=x></a>");
    let a = by_id(&d, "a");
    let b = by_id(&d, "b");
    let host = by_id(&d, "h");
    let fuel = &mut plenty();
    let first = d.snapshot_over(&memory, None).unwrap();
    d.set_attribute(a, "href", "y", fuel).unwrap();
    d.set_attribute(a, "href", "x", fuel).unwrap();
    let after = d.snapshot_over(&memory, Some(&first)).unwrap();
    assert!(!first.edited_link(a));
    assert!(after.edited_link(a));
    assert!(!after.edited_link(b));

    let fragment = d.create_hosted_fragment(host, fuel).unwrap();
    d.append_child(fragment, a, fuel).unwrap();
    let project = |d: &MutableDocument| {
        d.snapshot_with_fragments(&memory, &[(host, fragment)], None, &mut plenty())
            .unwrap()
    };
    let snapshot = project(&d);
    assert!(snapshot.in_shadow_tree(a) && snapshot.edited_link(a));
    assert!(!snapshot.edited_link(b));
    d.remove_child(fragment, a, fuel).unwrap();
    d.free(a).unwrap();
    let new = d.create_element("div", Namespace::Html, fuel).unwrap();
    assert_eq!(new.index(), a.index());
    assert_ne!(new, a);
    assert!(!d.document().edited_link(new));
    assert!(snapshot.edited_link(a));

    d.mark_base_edited();
    assert!(project(&d).edited_link(b));
    assert!(d
        .snapshot_over(&memory, Some(&after))
        .unwrap()
        .edited_link(b));
    assert!(!after.edited_link(b));
}
