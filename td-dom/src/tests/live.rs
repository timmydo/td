use super::*;

/// What one tree says of every element of it.
fn described(tree: &HtmlTree<'_>) -> Vec<String> {
    let id = |e: Option<ElementRef<'_, '_>>| e.map(|e| e.node_id());
    tree.elements()
        .map(|e| {
            let places = [(false, false), (false, true), (true, false), (true, true)]
                .map(|(reverse, of_type)| e.place(reverse, of_type));
            format!(
                "{:?} {:?} {:?} {:?} {:?} {} {} {places:?}",
                e.node_id(),
                id(e.parent()),
                id(e.previous_sibling()),
                id(e.next_sibling()),
                id(e.first_child()),
                e.has_text(),
                e.empty(),
            )
        })
        .collect()
}

#[test]
fn every_edit_a_kept_index_would_show_ends_it_and_no_other_does() {
    let html = "<div id=a>x<i id=i></i><b id=b></b></div><p id=p></p>\
                <svg id=s><g id=g></g></svg><template id=t><u id=u></u></template>";
    // An edit, whether the document's index then still stands, and what it
    // does, given the document, a named node's id, a detached element
    // holding another, and an empty text in `p`.
    type Edit = fn(&mut MutableDocument, &dyn Fn(&str) -> NodeId, NodeId, NodeId, &mut Fuel);
    let edits: &[(&str, bool, Edit)] = &[
        ("append_child", false, |d, id, n, _, f| {
            d.append_child(id("b"), n, f).unwrap();
        }),
        ("insert_before", false, |d, id, n, _, f| {
            d.insert_before(id("a"), n, Some(id("i")), f).unwrap();
        }),
        ("a move within the document", false, |d, id, _, _, f| {
            d.append_child(id("p"), id("i"), f).unwrap();
        }),
        ("a move out of it", false, |d, id, n, _, f| {
            d.append_child(n, id("i"), f).unwrap();
        }),
        ("a fragment's insertion", false, |d, id, n, _, f| {
            let fragment = d.create_fragment(f).unwrap();
            d.append_child(fragment, n, f).unwrap();
            d.append_child(id("p"), fragment, f).unwrap();
        }),
        ("remove_child", false, |d, id, _, _, f| {
            d.remove_child(id("a"), id("i"), f).unwrap();
        }),
        ("replace_child", false, |d, id, n, _, f| {
            d.replace_child(id("a"), n, id("i"), f).unwrap();
        }),
        ("replace_children by a node", false, |d, id, n, _, f| {
            d.replace_children(id("a"), Some(n), f).unwrap();
        }),
        ("replace_children by none", false, |d, id, _, _, f| {
            d.replace_children(id("a"), None, f).unwrap();
        }),
        ("a new text", false, |d, id, _, _, f| {
            let text = d.create_text("new", f).unwrap();
            d.append_child(id("p"), text, f).unwrap();
        }),
        ("text filled", false, |d, _, _, text, f| {
            d.set_data(text, "full", f).unwrap();
        }),
        ("text emptied", false, |d, id, _, _, f| {
            let text = d.node(id("a")).unwrap().first_child().unwrap();
            d.set_data(text, "", f).unwrap();
        }),
        ("a drawing emptied", false, |d, id, _, _, f| {
            d.remove_child(id("s"), id("g"), f).unwrap();
        }),
        ("free", false, |d, id, _, _, _| d.free(id("a")).unwrap()),
        ("a child of the document", false, |d, _, _, _, f| {
            let root = d.root();
            let html = d.node(root).unwrap().first_child().unwrap();
            d.remove_child(root, html, f).unwrap();
        }),
        ("text changed", true, |d, id, _, _, f| {
            let text = d.node(id("a")).unwrap().first_child().unwrap();
            d.set_data(text, "y", f).unwrap();
        }),
        ("set_attribute", true, |d, id, _, _, f| {
            d.set_attribute(id("a"), "class", "c", f).unwrap();
        }),
        ("remove_attribute", true, |d, id, _, _, f| {
            d.remove_attribute(id("a"), "id", f).unwrap();
        }),
        ("a detached tree edited", true, |d, _, n, _, f| {
            let more = d.create_element("em", Namespace::Html, f).unwrap();
            d.append_child(n, more, f).unwrap();
            d.replace_children(n, None, f).unwrap();
            d.free(n).unwrap();
        }),
        ("within a drawing", true, |d, id, _, _, f| {
            let more = d.create_element("path", Namespace::Svg, f).unwrap();
            d.append_child(id("g"), more, f).unwrap();
        }),
        ("within a template's contents", true, |d, id, n, _, f| {
            d.append_child(id("u"), n, f).unwrap();
        }),
    ];
    for (name, stands, edit) in edits {
        let mut live = MutableDocument::new(
            td_html::document::parse(html).unwrap(),
            td_html::html5::ParseLimits::default(),
        )
        .unwrap();
        let ids: Vec<(String, NodeId)> = live
            .document()
            .nodes()
            .filter_map(|(id, n)| Some((n.element()?.attribute("id")?.to_owned(), id)))
            .collect();
        let id = |name: &str| ids.iter().find(|(n, _)| n == name).unwrap().1;
        let mut fuel = Fuel::new(100_000);
        let loose = live
            .create_element("em", Namespace::Html, &mut fuel)
            .unwrap();
        let inner = live
            .create_element("q", Namespace::Html, &mut fuel)
            .unwrap();
        live.append_child(loose, inner, &mut fuel).unwrap();
        let text = live.create_text("", &mut fuel).unwrap();
        live.append_child(id("p"), text, &mut fuel).unwrap();
        let mut index = indexed(&mut live);
        assert!(index.current(&live), "{name}");
        // A detached tree's query leaves the document's index as it was.
        assert_eq!(query(&mut index, &live, loose).unwrap().len(), 2);
        assert!(!index.contains(loose) && index.contains(id("a")));
        edit(&mut live, &id, loose, text, &mut fuel);
        assert_eq!(index.current(&live), *stands, "{name}");
        if !index.current(&live) {
            drop(index);
            index = indexed(&mut live);
            assert!(index.current(&live), "{name}");
        }
        let root = live.root();
        let kept = described(&query(&mut index, &live, root).unwrap());
        let fresh = described(&HtmlTree::new(live.document()).unwrap());
        assert_eq!(kept, fresh, "{name}");
        assert_eq!(index.elements().len(), fresh.len(), "{name}");
    }
}

#[test]
fn a_detached_tree_costs_its_own_size_and_is_forgotten_by_the_next_query() {
    let html = "<p></p>".repeat(20_000);
    let mut live = MutableDocument::new(
        td_html::document::parse(&html).unwrap(),
        td_html::html5::ParseLimits::default(),
    )
    .unwrap();
    let mut fuel = Fuel::new(100_000);
    let trees: Vec<NodeId> = (0..3)
        .map(|_| {
            let top = live
                .create_element("ul", Namespace::Html, &mut fuel)
                .unwrap();
            for _ in 0..4 {
                let item = live
                    .create_element("li", Namespace::Html, &mut fuel)
                    .unwrap();
                live.append_child(top, item, &mut fuel).unwrap();
            }
            top
        })
        .collect();
    let (mut index, built) = LiveIndex::new(&mut live, &mut || false).unwrap();
    assert!(built > 100_000, "{built}");
    let bytes = index.bytes();
    for _ in 0..2 {
        for &top in &trees {
            let (tree, steps) = index.query(&live, top, &NO_STATE, &mut || false).unwrap();
            assert!(steps <= 40, "{steps}");
            assert_eq!(tree.len(), 5);
            assert_eq!(tree.candidates().count(), 4);
        }
        let (tree, steps) = index
            .query(&live, live.root(), &NO_STATE, &mut || false)
            .unwrap();
        assert_eq!((tree.len(), steps), (20_003, 5));
        assert!(tree.element(trees[0]).is_none());
    }
    // Slots made since are taken in as they are queried.
    let top = live
        .create_element("div", Namespace::Html, &mut fuel)
        .unwrap();
    assert!(index.current(&live));
    assert_eq!(query(&mut index, &live, top).unwrap().len(), 1);
    assert!(index.bytes() >= bytes);
}

#[test]
fn a_detached_trees_query_knows_no_element_of_the_document() {
    let html = "<p id=a></p><p id=b></p><template><u></u></template>";
    let mut live = MutableDocument::new(
        td_html::document::parse(html).unwrap(),
        td_html::html5::ParseLimits::default(),
    )
    .unwrap();
    let mut fuel = Fuel::new(100);
    let loose = live
        .create_element("em", Namespace::Html, &mut fuel)
        .unwrap();
    let contents = live
        .document()
        .nodes()
        .find_map(|(_, n)| n.element()?.template_contents)
        .unwrap();
    let mut index = indexed(&mut live);
    let known = index.elements().to_vec();
    assert_eq!(known.len(), 6);
    for receiver in [loose, contents] {
        let tree = query(&mut index, &live, receiver).unwrap();
        assert_eq!(tree.element(loose).is_some(), receiver == loose);
        for &id in &known {
            assert!(tree.element(id).is_none(), "{id:?}");
        }
    }
    let root = live.root();
    let tree = query(&mut index, &live, root).unwrap();
    assert!(tree.element(loose).is_none());
    assert!(known.iter().all(|&id| tree.element(id).is_some()));
}
