#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
use super::*;
use td_css::cascade::{Origin, StyleSet, HTML_UA_CSS};
use td_css::values::{Color, ComputedStyle, ComputedValue as V, Length, Property};
use td_html::document::mutable::Fuel;
fn subject<'t, 'd>(tree: &'t HtmlTree<'d>, id: &str) -> ElementRef<'t, 'd> {
    tree.elements()
        .find(|e| e.attribute("id") == Some(id))
        .unwrap()
}
fn indexed(live: &mut MutableDocument) -> LiveIndex {
    LiveIndex::new(live, &mut || false).unwrap().0
}
fn query<'q>(
    index: &'q mut LiveIndex,
    live: &'q MutableDocument,
    receiver: NodeId,
) -> Result<HtmlTree<'q>, Error> {
    index
        .query(live, receiver, &NO_STATE, &mut || false)
        .map(|(tree, _)| tree)
}
#[test]
fn many_icon_rules_test_the_same_ancestor_classes() {
    let memory = Budget::new(128 * 1024).unwrap();
    let mut css = td_alloc::BudgetString::new(&memory).unwrap();
    for _ in 0..1500 {
        css.try_push_str(".unrelated .icon { color: red }").unwrap();
    }
    css.try_push_str(".here .icon { color: blue } .hide .icon { color: red }")
        .unwrap();
    let sheet = StyleSet::new(&[(Origin::Author, &css)]).unwrap();
    for (classes, red) in [("here", 0), ("hide", 255)] {
        let mut html = td_alloc::BudgetString::copy(&memory, "<div class='").unwrap();
        for _ in 0..12 {
            html.try_push_str("long-class ").unwrap();
        }
        html.try_push_str(classes).unwrap();
        html.try_push_str("'><svg id=s class=icon></svg></div>")
            .unwrap();
        let doc = td_html::document::parse(&html).unwrap();
        let tree = HtmlTree::new(&doc).unwrap();
        let mut stats = td_css::ComputeStats::default();
        let icon = sheet
            .compute_with_stats(&subject(&tree, "s"), None, 16., "", &mut stats)
            .unwrap();
        assert_eq!(icon.color().red, red);
        assert_eq!(icon.color().blue, 255 - red);
        assert!(stats.match_steps < td_css::selectors::MAX_MATCH_STEPS / 2);
    }
}

#[test]
fn class_filters_do_not_survive_a_change_of_element_or_tree() {
    let css =
        ".absent .leaf { color: green } .outer .leaf { color: blue } .other .leaf { color: red }";
    let sheet = StyleSet::new(&[(Origin::Author, css)]).unwrap();
    let memory = Budget::new(16 << 10).unwrap();
    for (class, expected) in [("outer", (0, 255)), ("other", (255, 0))] {
        let mut html = td_alloc::BudgetString::copy(&memory, "<div class=").unwrap();
        html.try_push_str(class).unwrap();
        html.try_push_str(">").unwrap();
        // More ancestors than the filter holds. The last class test
        // must still compare words even when their filter bits agree.
        for _ in 0..80 {
            html.try_push_str("<div class=deep>").unwrap();
        }
        html.try_push_str("<span id=end class=leaf></span>")
            .unwrap();
        let doc = td_html::document::parse(&html).unwrap();
        let tree = HtmlTree::new(&doc).unwrap();
        let color = sheet
            .compute(&subject(&tree, "end"), None, 16., "")
            .unwrap()
            .color();
        assert_eq!((color.red, color.blue), expected);
    }
}

#[test]
fn relational_rules_cannot_read_private_defaults_from_the_render_tree() {
    let doc = td_html::document::parse(
        "<form id=f><input id=p type=PASSWORD value=secret>
         <input type=hidden value=secret><input autocomplete=cc-number value=secret>
         <input autocomplete=one-time-code value=secret></form>
         <form id=g><input type=search value=public><input type=checkbox value=yes></form>",
    )
    .unwrap();
    let sheet = StyleSet::new(&[(
        Origin::Author,
        "form, input {color:blue}
        input[value], form:has([VALUE^=Se i], [value$=ret]),
        form:not(:has(input:not([value]))) {color:red}",
    )])
    .unwrap();
    let tree = HtmlTree::new(&doc).unwrap();
    for (id, red) in [("f", 0), ("p", 0), ("g", 255)] {
        let style = sheet.compute(&subject(&tree, id), None, 16., "").unwrap();
        assert_eq!(style.color().red, red, "{id}");
    }
}

#[test]
fn document_navigation_filters_non_elements_and_detached_foreign_content() {
    let doc=td_html::document::parse("<div id=p> <!--x--> <span id=a></span>text<!--z--><i id=b></i><svg><foreignObject><p id=foreign></p></foreignObject></svg><template><p id=hidden></template><b id=c></b></div>").unwrap();
    let tree = HtmlTree::new(&doc).unwrap();
    let p = subject(&tree, "p");
    let a = subject(&tree, "a");
    let b = subject(&tree, "b");
    let c = subject(&tree, "c");
    assert_eq!(p.first_child().unwrap().node_id(), a.node_id());
    assert_eq!(a.next_sibling().unwrap().node_id(), b.node_id());
    assert_eq!(b.previous_sibling().unwrap().node_id(), a.node_id());
    assert_eq!(b.parent().unwrap().node_id(), p.node_id());
    assert_eq!(c.previous_sibling().unwrap().tag_name(), "template");
    assert!(p.has_text());
    assert!(!a.has_text());
    assert!(!tree
        .elements()
        .any(|e| matches!(e.attribute("id"), Some("foreign" | "hidden"))));
    let order = tree.elements().map(|e| e.node_id()).collect::<Vec<_>>();
    for e in tree.elements() {
        if let Some(parent) = e.parent() {
            assert!(
                order.iter().position(|id| *id == parent.node_id()).unwrap()
                    < order.iter().position(|id| *id == e.node_id()).unwrap()
            );
        }
    }
}
/// An inline drawing, an SVG `svg` whose parent is projected, is a leaf
/// subject among its HTML siblings: nothing it holds is, a nested `svg`,
/// a `foreignObject`'s HTML and one of those's own `svg` included; it is
/// `:empty` only when it holds no element and no text, and its text is
/// only text. An attribute selector matches its names as written, an HTML
/// element's folded.
#[test]
fn an_inline_drawing_is_a_leaf_subject() {
    let doc = td_html::document::parse(
        "<div id=p><svg id=s width=4 viewBox='0 0 4 4'><g id=g><rect id=r /></g>\
         <foreignObject><p id=f><svg id=fs></svg></p></foreignObject><svg id=n></svg></svg>\
         <p id=q></p><svg id=e><!--c--></svg><svg id=t>x</svg><svg id=h><g /></svg></div>",
    )
    .unwrap();
    let tree = HtmlTree::new(&doc).unwrap();
    let p = subject(&tree, "p");
    let s = subject(&tree, "s");
    let q = subject(&tree, "q");
    assert_eq!(s.tag_name(), "svg");
    assert_eq!(p.first_child().unwrap().node_id(), s.node_id());
    assert_eq!(s.parent().unwrap().node_id(), p.node_id());
    assert_eq!(s.next_sibling().unwrap().node_id(), q.node_id());
    assert_eq!(q.previous_sibling().unwrap().node_id(), s.node_id());
    assert!(s.first_child().is_none());
    let subjects = ["p", "s", "q", "e", "t", "h"].map(|id| subject(&tree, id).node_id());
    let named = tree.elements().filter(|e| e.attribute("id").is_some());
    assert!(named.map(|e| e.node_id()).eq(subjects));
    for (id, _) in doc.nodes() {
        let mut visits = 0;
        assert_eq!(
            projection_root(&doc, id, || visits += 1) == Some(doc.root()),
            tree.element(id).is_some()
        );
        assert!((1..=doc.len()).contains(&visits));
    }
    // `:empty`: holding elements or text, not; comments alone, so.
    // Which of p, s, q, e, t and h each selector matches.
    let matched = |selector: &str| {
        let list = td_css::selectors::SelectorList::parse(selector).unwrap();
        ["p", "s", "q", "e", "t", "h"].map(|id| {
            let e = subject(&tree, id);
            list.matching_specificity(&e).unwrap().is_some()
        })
    };
    let (no, yes) = (false, true);
    assert_eq!(matched(":empty"), [no, no, yes, yes, no, no]);
    let texts = ["s", "e", "t", "h"].map(|id| subject(&tree, id).has_text());
    assert_eq!(texts, [no, no, yes, no]);
    assert_eq!(matched("[viewBox]"), [no, yes, no, no, no, no]);
    assert_eq!(matched("[viewbox]"), [no; 6]);
    assert_eq!(matched("[ID=q]"), [no, no, yes, no, no, no]);
}
#[test]
fn repaired_parent_order_is_not_arena_order() {
    let doc = td_html::document::parse("<b id=b><div id=d>x</b>y").unwrap();
    let tree = HtmlTree::new(&doc).unwrap();
    let order = tree.elements().map(|e| e.node_id()).collect::<Vec<_>>();
    assert!(
        order
            .windows(2)
            .any(|pair| pair[0].index() > pair[1].index())
            || doc
                .nodes()
                .any(|(id, n)| n.parent().is_some_and(|p| p.index() > id.index()))
    );
    for e in tree.elements() {
        if let Some(parent) = e.parent() {
            assert!(
                order.iter().position(|id| *id == parent.node_id()).unwrap()
                    < order.iter().position(|id| *id == e.node_id()).unwrap()
            );
        }
    }
}
#[test]
fn parse_and_cascade_ua_author_inline_and_inheritance() {
    let document=td_html::document::parse("<!doctype html><html><body><main id=main><p class=lead id=first style='margin-left:2em'>a <a href=/ id=link>link</a></p><!--gap--><p id=second>b</p><ul><li id=item>c</li></ul></main></body></html>").unwrap();
    let tree = HtmlTree::new(&document).unwrap();
    let styles=StyleSet::new(&[(Origin::UserAgent,HTML_UA_CSS),(Origin::Author,"html{font-size:20px} main {color: red;--gap:3px} p.lead {font-size:150%;padding-left:calc(1em + var(--gap))} p + p {color:blue} a:link{color:inherit} a:visited {color:green}")]).unwrap();
    let mut computed = (0..document.len())
        .map(|_| None::<ComputedStyle>)
        .collect::<Vec<_>>();
    let mut root_size = 16.;
    for e in tree.elements() {
        let parent = e
            .parent()
            .and_then(|p| computed.get(p.node_id().index()))
            .and_then(Option::as_ref);
        let value = styles
            .compute(&e, parent, root_size, e.attribute("style").unwrap_or(""))
            .unwrap();
        if e.parent().is_none() {
            root_size = value.font_size();
        }
        computed[e.node_id().index()] = Some(value);
    }
    let value = |id: &str, p: Property| {
        computed[subject(&tree, id).node_id().index()]
            .as_ref()
            .unwrap()
            .get(p)
            .map(|value| value.try_clone().unwrap())
    };
    assert_eq!(value("first", Property::Display), Some(V::Keyword("block")));
    assert_eq!(
        value("first", Property::FontSize),
        Some(V::Length(Length::Px(30.)))
    );
    assert_eq!(
        value("first", Property::MarginLeft),
        Some(V::Length(Length::Px(60.)))
    );
    assert_eq!(
        value("first", Property::PaddingLeft),
        Some(V::Length(Length::Px(33.)))
    );
    assert_eq!(
        value("link", Property::Color),
        Some(V::Color(Color {
            red: 255,
            green: 0,
            blue: 0,
            alpha: 255
        }))
    );
    assert_eq!(
        value("second", Property::Color),
        Some(V::Color(Color {
            red: 0,
            green: 0,
            blue: 255,
            alpha: 255
        }))
    );
    assert_eq!(
        value("item", Property::Display),
        Some(V::Keyword("list-item"))
    );
}
/// An HTML `button` is laid as an inline-block where a page makes it
/// inline; nothing else is, an element of another namespace named
/// `button` neither.
#[test]
fn an_html_button_is_laid_inline_as_an_inline_block() {
    let doc = td_html::document::parse(
        "<button id=b>x</button><span id=s></span><svg><button id=v></button></svg>",
    )
    .unwrap();
    let tree = HtmlTree::new(&doc).unwrap();
    assert!(subject(&tree, "b").inline_as_block());
    assert!(!subject(&tree, "s").inline_as_block());
    let (id, node) = doc
        .nodes()
        .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some("v"))
        .unwrap();
    let element = node.element().unwrap();
    assert_eq!(
        (element.namespace, element.name.as_str()),
        (Namespace::Svg, "button")
    );
    let foreign = ElementRef {
        tree: &tree,
        id,
        element,
    };
    assert!(!foreign.inline_as_block());
}
#[test]
fn dynamic_states_are_caller_owned_and_visited_never_matches() {
    struct States {
        focus: NodeId,
        checked: NodeId,
    }
    impl StateProvider for States {
        fn state(&self, id: NodeId, state: State) -> bool {
            match state {
                State::Hover => true,
                State::Target
                | State::Active
                | State::FocusWithin
                | State::PlaceholderShown
                | State::PopoverOpen => false,
                State::Focus | State::FocusVisible => id == self.focus,
                State::Checked => id == self.checked,
            }
        }
    }
    let doc =
        td_html::document::parse("<a id=a href=''>x</a><input id=i checked><div id=d href='/'>")
            .unwrap();
    let plain = HtmlTree::new(&doc).unwrap();
    let a = subject(&plain, "a").node_id();
    let i = subject(&plain, "i").node_id();
    assert!(!subject(&plain, "i").state(State::Checked));
    assert!(!subject(&plain, "d").is_link());
    let state = States {
        focus: a,
        checked: i,
    };
    let tree = HtmlTree::with_state(&doc, &state).unwrap();
    let css = StyleSet::new(&[(
        Origin::Author,
        "a:hover:focus{color:red} input:checked{color:blue} a:visited{color:green!important}",
    )])
    .unwrap();
    let a = css.compute(&subject(&tree, "a"), None, 16., "").unwrap();
    assert_eq!(
        a.get(Property::Color),
        Some(&V::Color(Color {
            red: 255,
            green: 0,
            blue: 0,
            alpha: 255
        }))
    );
    let i = css.compute(&subject(&tree, "i"), None, 16., "").unwrap();
    assert_eq!(
        i.get(Property::Color),
        Some(&V::Color(Color {
            red: 0,
            green: 0,
            blue: 255,
            alpha: 255
        }))
    );
    drop(tree);
    drop(plain);
    let mut live = MutableDocument::new(doc, Default::default()).unwrap();
    let mut index = indexed(&mut live);
    let (query, _) = index
        .query(&live, state.checked, &state, &mut || false)
        .unwrap();
    assert!(subject(&query, "i").state(State::Checked));
    assert!(subject(&query, "i").is_scope());
    assert!(!subject(&query, "a").state(State::Checked));
    assert!(subject(&query, "a").state(State::Focus));
}
#[test]
fn index_budget_edges_and_dense_documents() {
    for count in [MAX_INDEX_NODES - 1, MAX_INDEX_NODES, MAX_INDEX_NODES + 1] {
        assert_eq!(
            check_size(count),
            if count > MAX_INDEX_NODES {
                Err(Error::Nodes)
            } else {
                Ok(())
            }
        );
    }
    let mut work = Work {
        left: 1,
        cancelled: &mut || false,
    };
    assert_eq!(work.step(), Ok(()));
    assert_eq!(work.step(), Err(Error::Work));
    let doc = td_html::document::parse(&"<br>".repeat(MAX_INDEX_NODES - 4)).unwrap();
    assert_eq!(doc.len(), MAX_INDEX_NODES);
    let tree = HtmlTree::new(&doc).unwrap();
    assert_eq!(tree.len(), MAX_INDEX_NODES - 1);
    assert!(tree.index_bytes() <= MAX_INDEX_BYTES);
    let doc = td_html::document::parse(&format!("<div id=p>{}<i id=i>", "<!--x-->".repeat(10_000)))
        .unwrap();
    let tree = HtmlTree::new(&doc).unwrap();
    assert_eq!(
        subject(&tree, "p").first_child().unwrap().node_id(),
        subject(&tree, "i").node_id()
    );
    assert!(!subject(&tree, "p").has_text());
}

#[test]
fn allocation_refusal_releases_partial_index() {
    let document = td_html::document::parse("<main><p>one</p><p>two</p></main>").unwrap();
    let parent = document.budget();
    let baseline = parent.used();
    let index = HtmlTree::new(&document).unwrap();
    assert_eq!(parent.used(), baseline + index.index_bytes());
    drop(index);
    for attempts in 0..=2 {
        let index = parent
            .child_with_reservation_limit(parent.limit(), attempts)
            .unwrap();
        {
            let result = HtmlTree::with_budget(&document, &index);
            if attempts < 2 {
                assert!(matches!(
                    result,
                    Err(Error::Memory(BudgetError::Allocation))
                ));
            } else {
                let tree = result.unwrap();
                assert_eq!(index.used(), Budget::metadata_bytes() + tree.index_bytes());
            }
        };
        assert_eq!(index.used(), Budget::metadata_bytes());
        drop(index);
        assert_eq!(parent.used(), baseline);
    }
}

#[test]
fn page_budget_keeps_overlapping_indexes_admitted() {
    let document = td_html::document::parse("<div><span>x</span><!--y--></div>").unwrap();
    let payload = document.len() * (std::mem::size_of::<Links>() + std::mem::size_of::<NodeId>());
    let metadata = Budget::metadata_bytes();
    let root = Budget::new(3 * metadata + 2 * payload).unwrap();
    let first_budget = root.child(metadata + payload).unwrap();
    let second_budget = root.child(metadata + 2 * payload).unwrap();
    let first = HtmlTree::with_budget(&document, &first_budget).unwrap();
    drop(first_budget);
    let second = HtmlTree::with_state_and_budget(&document, &NO_STATE, &second_budget).unwrap();
    assert_eq!(root.used(), root.limit());
    assert!(matches!(
        HtmlTree::with_budget(&document, &second_budget),
        Err(Error::Memory(BudgetError::Limit))
    ));
    drop(first);
    let replacement = HtmlTree::with_budget(&document, &second_budget).unwrap();
    assert_eq!(root.used(), 2 * metadata + 2 * payload);
    assert_eq!(
        replacement
            .elements()
            .map(|e| e.node_id())
            .collect::<Vec<_>>(),
        second.elements().map(|e| e.node_id()).collect::<Vec<_>>()
    );
    drop(second_budget);
    drop(second);
    drop(replacement);
    assert_eq!(root.used(), metadata);
}

#[test]
fn live_queries_keep_scope_separate_from_the_document_root() {
    let doc =
        td_html::document::parse("<main id=m><i></i><div id=d><b></b><p></p></div><a></a></main>")
            .unwrap();
    let tree = HtmlTree::new(&doc).unwrap();
    let main = subject(&tree, "m").node_id();
    let div = subject(&tree, "d").node_id();
    drop(tree);
    let mut live = MutableDocument::new(doc, Default::default()).unwrap();
    let baseline = live.document().budget().used();
    assert!(matches!(
        LiveIndex::new(&mut live, &mut || true),
        Err(Error::Work)
    ));
    assert_eq!(live.document().budget().used(), baseline);
    let mut fuel = Fuel::new(10000);
    for attached in [true, false] {
        let mut index = indexed(&mut live);
        let tree = query(&mut index, &live, div).unwrap();
        assert!(tree.element(div).unwrap().is_scope());
        assert!(!tree.element(main).unwrap().is_scope());
        assert!(tree
            .candidates()
            .map(|e| e.tag_name() == "b")
            .eq([true, false]));
        assert_eq!(tree.elements().any(|e| e.is_root()), attached);
        assert_eq!(
            tree.element(div)
                .unwrap()
                .previous_sibling()
                .unwrap()
                .tag_name(),
            "i"
        );
        drop(tree);
        if attached {
            let body = live.node(main).unwrap().parent().unwrap();
            live.remove_child(body, main, &mut fuel).unwrap();
        }
    }
    live.free(div).unwrap();
    let mut index = indexed(&mut live);
    assert!(matches!(
        query(&mut index, &live, div),
        Err(Error::InvalidTree)
    ));
}

#[test]
fn query_candidates_exclude_foreign_receivers() {
    let doc =
        td_html::document::parse("<p>text</p><math id=m></math><svg><g id=g></g></svg>").unwrap();
    let mut live = MutableDocument::new(doc, Default::default()).unwrap();
    let mut index = indexed(&mut live);
    for name in ["m", "g"] {
        let id = live
            .document()
            .nodes()
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(name))
            .unwrap()
            .0;
        let tree = query(&mut index, &live, id).unwrap();
        assert_eq!(tree.candidates().count(), 0, "{name}");
        assert!(tree.element(id).is_none());
    }
    let text = live
        .document()
        .nodes()
        .find(|(_, n)| n.text().is_some())
        .unwrap()
        .0;
    assert!(matches!(
        query(&mut index, &live, text),
        Err(Error::InvalidTree)
    ));
}

#[test]
fn a_template_fragment_is_its_own_query_tree() {
    let doc = td_html::document::parse(
        "<template id=t><b></b><i><a></a></i><template><u></u></template></template>",
    )
    .unwrap();
    let t = subject(&HtmlTree::new(&doc).unwrap(), "t").node_id();
    let fragment = doc
        .node(t)
        .unwrap()
        .element()
        .unwrap()
        .template_contents
        .unwrap();
    let b = doc.node(fragment).unwrap().first_child().unwrap();
    let mut live = MutableDocument::new(doc, Default::default()).unwrap();
    let mut index = indexed(&mut live);
    {
        let tree = query(&mut index, &live, fragment).unwrap();
        let mut candidates = tree.candidates();
        for tag in ["b", "i", "a", "template"] {
            assert_eq!(candidates.next().unwrap().tag_name(), tag);
        }
        assert!(candidates.next().is_none());
        assert!(tree.element(t).is_none());
    }
    let tree = query(&mut index, &live, b).unwrap();
    let first = tree.element(b).unwrap();
    assert!(first.is_scope() && !first.is_root() && first.parent().is_none());
    assert_eq!(first.next_sibling().unwrap().tag_name(), "i");
    assert_eq!(query(&mut index, &live, t).unwrap().candidates().count(), 0);
    let tree = query(&mut index, &live, live.document().root()).unwrap();
    assert!(tree.element(t).is_some());
    assert!(tree.element(b).is_none());
}

#[test]
fn ordinary_fragment_siblings_and_cancellation() {
    let doc = td_html::document::parse("<b id=b></b><i id=i><a></a></i>").unwrap();
    let tree = HtmlTree::new(&doc).unwrap();
    let b = subject(&tree, "b").node_id();
    let i = subject(&tree, "i").node_id();
    drop(tree);
    let mut live = MutableDocument::new(doc, Default::default()).unwrap();
    let mut fuel = Fuel::new(5000);
    let f = live.create_fragment(&mut fuel).unwrap();
    live.append_child(f, b, &mut fuel).unwrap();
    live.append_child(f, i, &mut fuel).unwrap();
    assert_eq!(projection_root(live.document(), i, || {}), Some(f));
    let detached = live
        .create_element("span", td_html::document::Namespace::Html, &mut fuel)
        .unwrap();
    assert_eq!(projection_root(live.document(), detached, || {}), None);
    let mut index = indexed(&mut live);
    assert!(matches!(
        index.query(&live, i, &NO_STATE, &mut || true),
        Err(Error::Work)
    ));
    let whole = query(&mut index, &live, f).unwrap();
    assert_eq!(whole.candidates().count(), 3);
    assert!(!whole.element(i).unwrap().is_scope());
    let query = query(&mut index, &live, i).unwrap();
    let first = query.element(b).unwrap();
    let second = query.element(i).unwrap();
    assert_eq!(first.next_sibling().unwrap().node_id(), i);
    assert_eq!(second.previous_sibling().unwrap().node_id(), b);
    assert!(first.parent().is_none() && !first.is_root());
    assert!(second.is_scope() && !second.is_root());
    assert_eq!(query.candidates().count(), 1);
}

mod live;
mod places;
