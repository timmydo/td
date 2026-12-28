#![cfg(test)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
// Original fixtures for HTML's fragment parsing algorithm
// (https://html.spec.whatwg.org/multipage/parsing.html#parsing-html-fragments),
// adapted from html5lib-tests' "#document-fragment" cases (tests4.dat,
// tests6.dat, tests7.dat, tests9.dat, tests10.dat, tests12.dat,
// template.dat, math.dat, svg.dat), each citing the step it holds.
use super::super::tests::{body, by_id, invariants, kids, open, plenty, record, state, tree};
use super::*;

#[test]
fn copy_review_clearing_a_template_omits_its_contents() {
    let mut d = open("<body><template><b>text</b></template>");
    let source = kids(&d, body(&d))[0];
    let pairs = d
        .copy_subtree(source, true, &mut plenty(), |id, _| {
            if id == source {
                CopyMode::Clear
            } else {
                CopyMode::Keep
            }
        })
        .unwrap();
    assert_eq!(pairs.len(), 2);
    assert_eq!(d.template_of(pairs[1].1), Some(pairs[0].1));
    assert!(kids(&d, pairs[1].1).is_empty());
    invariants(&d);
}

#[test]
fn copied_anchors_have_script_creation_provenance_even_from_parsed_markup() {
    let mut d = open("<body><a href=next>text</a>");
    let a = kids(&d, body(&d))[0];
    let made = d
        .create_element("a", Namespace::Html, &mut plenty())
        .unwrap();
    d.set_attribute(made, "href", "next", &mut plenty())
        .unwrap();
    let records = d.record_count();
    let copies = d
        .copy_subtree(a, true, &mut plenty(), |_, _| CopyMode::Keep)
        .unwrap();
    let copy = copies[0].1;
    // Element equality includes the navigation provenance.
    assert_eq!(
        d.node(copy).unwrap().element(),
        d.node(made).unwrap().element()
    );
    assert_eq!(d.record_count(), records);
    assert_eq!(d.node(copy).unwrap().parent(), None);
    invariants(&d);
}

#[test]
fn copied_templates_reclaim_reused_slots_on_every_fuel_refusal() {
    let mut d = open("<body><template><i title=x>text</i></template>");
    let root = body(&d);
    let slots: [_; 6] = core::array::from_fn(|_| d.create_text("old", &mut plenty()).unwrap());
    for id in slots {
        d.free(id).unwrap();
    }
    let before = state(&d);
    let moves = d.moves();
    for steps in 0..250 {
        match d.copy_subtree(root, true, &mut Fuel::new(steps), |_, _| CopyMode::Keep) {
            Ok(copies) => {
                assert_eq!(copies.len(), 5);
                assert_eq!(d.template_of(copies[2].1), Some(copies[1].1));
                assert_eq!(d.record_count(), 0);
                invariants(&d);
                return;
            }
            Err(e) => {
                assert_eq!(e, MutationError::Work);
                assert_eq!(state(&d), before);
                assert_eq!(d.moves(), moves);
                invariants(&d);
            }
        }
    }
    panic!("copy never completed");
}

// Text as markup would write it, so text is never mistaken for tags.
fn text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
// The nodes as markup: namespaces as `svg:` and `math:`, attributes with
// their prefixes, a template's contents in `<content>`, every element
// closed, text escaped.
fn dump(d: &Document, id: NodeId, out: &mut String) {
    let n = d.node(id).unwrap();
    match n.kind() {
        NodeKind::Element(e) => {
            let ns = match e.namespace {
                Namespace::Html => "",
                Namespace::Svg => "svg:",
                Namespace::MathMl => "math:",
            };
            out.push('<');
            out.push_str(ns);
            out.push_str(&e.name);
            for a in &e.attributes {
                out.push(' ');
                if let Some(p) = a.prefix {
                    out.push_str(p.as_str());
                    out.push(':');
                }
                out.push_str(&a.name);
                out.push_str("=\"");
                out.push_str(&a.value);
                out.push('"');
            }
            out.push('>');
            if let Some(f) = e.template_contents {
                out.push_str("<content>");
                for (c, _) in d.children(f) {
                    dump(d, c, out);
                }
                out.push_str("</content>");
            }
            for (c, _) in d.children(id) {
                dump(d, c, out);
            }
            out.push_str("</");
            out.push_str(ns);
            out.push_str(&e.name);
            out.push('>');
        }
        NodeKind::Text(s) => out.push_str(&text(s)),
        NodeKind::Comment(s) => {
            out.push_str("<!--");
            out.push_str(s);
            out.push_str("-->");
        }
        NodeKind::Doctype(_) => out.push_str("<!doctype>"),
        NodeKind::Document | NodeKind::DocumentFragment => {
            for (c, _) in d.children(id) {
                dump(d, c, out);
            }
        }
    }
}
// Where `innerHTML` puts the result: a template's contents, else the
// element.
fn target(d: &MutableDocument, context: NodeId) -> NodeId {
    let e = d.node(context).unwrap().element().unwrap();
    if e.namespace == Namespace::Html && e.name == "template" {
        e.template_contents.unwrap()
    } else {
        context
    }
}
fn children(d: &MutableDocument, id: NodeId) -> String {
    let mut out = String::new();
    for c in kids(d, id) {
        dump(d.document(), c, &mut out);
    }
    out
}
fn set(d: &mut MutableDocument, context: NodeId, markup: &str, scripting: bool) -> String {
    d.set_inner_html(context, markup, ParseOptions { scripting }, &mut plenty())
        .unwrap();
    invariants(d);
    children(d, target(d, context))
}
// The result for a context element made alone, in a no-quirks document.
fn inner(name: &str, namespace: Namespace, markup: &str) -> String {
    let mut d = open("<!doctype html>");
    let context = d.create_element(name, namespace, &mut plenty()).unwrap();
    set(&mut d, context, markup, false)
}
fn html(name: &str, markup: &str) -> String {
    inner(name, Namespace::Html, markup)
}
// The result for the element with id `c` in `doc`.
fn within(doc: &str, markup: &str) -> String {
    let mut d = open(doc);
    let context = by_id(&d, "c");
    set(&mut d, context, markup, false)
}

// Step 4: the tokenizer starts in the state the context element's
// contents use. No start tag has been emitted, so no end tag is
// appropriate and the context's own end tag is text (tests4.dat).
#[test]
fn the_context_sets_the_tokenizer_state() {
    // RCDATA: references decode, tags do not open.
    for name in ["title", "textarea"] {
        assert_eq!(
            html(name, "<b>&amp;</b></title></textarea>x"),
            text("<b>&</b></title></textarea>x")
        );
    }
    // A textarea's first newline is the start tag's to drop, not the
    // fragment's.
    assert_eq!(html("textarea", "\nx"), "\nx");
    // RAWTEXT: neither references nor tags.
    for name in ["style", "xmp", "iframe", "noembed", "noframes"] {
        let raw = format!("<b>&amp;</{name}>x");
        assert_eq!(html(name, &raw), text(&raw));
    }
    // Script data, with its escapes.
    let script = "<!--<script></script>--></script>&amp;";
    assert_eq!(html("script", script), text(script));
    // PLAINTEXT: everything is text, NUL replaced.
    assert_eq!(
        html("plaintext", "</plaintext><b>\0"),
        text("</plaintext><b>\u{fffd}")
    );
    // Data, for any other element: an element b holding "&".
    assert_eq!(html("div", "<b>&amp;</b>"), "<b>&amp;</b>");
    // The cases name HTML elements: an SVG title is in data state, and an
    // HTML integration point, so its markup is HTML's.
    assert_eq!(
        inner("title", Namespace::Svg, "<b>&amp;</b>"),
        "<b>&amp;</b>"
    );
    // NUL in RCDATA and RAWTEXT is replaced, not dropped as in data.
    assert_eq!(html("title", "a\0b"), "a\u{fffd}b");
    assert_eq!(html("style", "a\0b"), "a\u{fffd}b");
    assert_eq!(html("div", "a\0b"), "ab");
}

// Step 4's noscript case follows the scripting flag: RAWTEXT when it is
// on, data when it is off (tests_innerHTML_1.dat).
#[test]
fn a_noscript_context_follows_the_scripting_flag() {
    let mut d = open("<!doctype html>");
    let context = d
        .create_element("noscript", Namespace::Html, &mut plenty())
        .unwrap();
    assert_eq!(set(&mut d, context, "<b>&amp;</b>", false), "<b>&amp;</b>");
    assert_eq!(
        set(&mut d, context, "<b>&amp;</b></noscript>", true),
        text("<b>&amp;</b></noscript>")
    );
}

// Step 10: the insertion mode is reset with the context element standing
// for the root, so a table context starts in "in table" and a cell's in
// "in body" (tests_innerHTML_1.dat).
#[test]
fn table_contexts_start_in_their_modes() {
    // "In table": rows get their implied body; text outside a cell has
    // no table to be fostered before, so it lands in the root.
    assert_eq!(
        html("table", "<tr><td>x"),
        "<tbody><tr><td>x</td></tr></tbody>"
    );
    assert_eq!(
        html("table", "a<td>b"),
        "a<tbody><tr><td>b</td></tr></tbody>"
    );
    assert_eq!(html("table", "<caption>c"), "<caption>c</caption>");
    assert_eq!(html("table", "<col>"), "<colgroup><col></col></colgroup>");
    // No table in table scope: a table start or end tag is ignored.
    assert_eq!(html("table", "</table><table>x"), "x");
    // "In table body".
    assert_eq!(html("tbody", "<tr><td>x"), "<tr><td>x</td></tr>");
    assert_eq!(html("thead", "<td>x"), "<tr><td>x</td></tr>");
    assert_eq!(html("tfoot", "</tbody></tfoot>x"), "x");
    // "In row": no tr in table scope, so its end tag is ignored.
    assert_eq!(html("tr", "<td>a<td>b"), "<td>a</td><td>b</td>");
    assert_eq!(html("tr", "</tr><th>x"), "<th>x</th>");
    // A cell context is "in body": last is set at the context, and a
    // td or th there does not select "in cell".
    assert_eq!(html("td", "<td>x</td>y"), "xy");
    assert_eq!(html("th", "<p>a<tr>b"), "<p>ab</p>");
    // So a select there is "in select", not "in select in table", and a
    // cell start tag inside it is ignored rather than closing it.
    assert_eq!(
        html("td", "<select><option>a<td>b"),
        "<select><option>ab</option></select>"
    );
    // "In caption": no caption in table scope.
    assert_eq!(html("caption", "<b>x</caption><td>y"), "<b>xy</b>");
    // "In column group": the current node is never a colgroup, so other
    // tokens are ignored.
    assert_eq!(
        html("colgroup", "<col>x<col></colgroup><col>"),
        "<col></col><col></col><col></col>"
    );
}

// Step 10 for select, html and head contexts.
#[test]
fn select_html_and_head_contexts() {
    // "In select": no select in select scope, so an input or its end tag
    // is ignored.
    assert_eq!(
        html("select", "<option>a<option>b<optgroup>c"),
        "<option>a</option><option>b</option><optgroup>c</optgroup>"
    );
    assert_eq!(html("select", "<input></select>x"), "x");
    // A select in a table cell inside the fragment still finds its table.
    assert_eq!(
        html("table", "<td><select><option>a<tr>b"),
        "<tbody><tr><td><select><option>a</option></select></td></tr><tr></tr></tbody>b"
    );
    // An html context starts "before head", the head pointer being null.
    assert_eq!(html("html", "x"), "<head></head><body>x</body>");
    assert_eq!(
        html("html", "<title>t</title>"),
        "<head><title>t</title></head><body></body>"
    );
    // After body, a comment goes to the root, whose children are the
    // result; </html> is ignored there in the fragment case.
    assert_eq!(
        html("html", "<body></html><!--c-->"),
        "<head></head><body></body><!--c-->"
    );
    assert_eq!(
        html("html", "</body><!--c--></html><!--d-->"),
        "<head></head><body></body><!--c--><!--d-->"
    );
    // A head context is "in body": last is set at it.
    assert_eq!(
        html("head", "<title>t</title><p>x"),
        "<title>t</title><p>x</p>"
    );
    // A frameset context parses as "in body", frameset being excluded:
    // td's departure, where HTML gives "in frameset" and a frame.
    assert_eq!(html("frameset", "<frame>x"), "x");
}

// Step 8: a template context pushes "in template" onto the template
// insertion modes, with no template element open (template.dat).
#[test]
fn template_contexts_parse_as_template_contents() {
    let t = |markup| html("template", markup);
    assert_eq!(t("<td>x</td><td>y"), "<td>x</td><td>y</td>");
    assert_eq!(t("<tr><td>x"), "<tr><td>x</td></tr>");
    assert_eq!(t("<col>"), "<col></col>");
    assert_eq!(
        t("<caption>c</caption><tbody>"),
        "<caption>c</caption><tbody></tbody>"
    );
    assert_eq!(t("<div>a"), "<div>a</div>");
    // No template element is open: its end tag is ignored, and the end
    // of input stops the parse.
    assert_eq!(t("<div>a</template>b"), "<div>ab</div>");
    assert_eq!(t("</template>"), "");
    assert_eq!(
        t("<template>x</template>y"),
        "<template><content>x</content></template>y"
    );
    // The result is the template's contents; its children are untouched.
    let mut d = open("<!doctype html><template id=c>old</template>");
    let context = by_id(&d, "c");
    set(&mut d, context, "<td>new", false);
    assert_eq!(kids(&d, context), []);
    assert_eq!(children(&d, target(&d, context)), "<td>new</td>");
}

// Foreign contexts: the context is the adjusted current node while only
// the root is open, so tokens are SVG's or MathML's (svg.dat, math.dat).
#[test]
fn foreign_contexts_take_their_namespace() {
    let svg = |markup| inner("svg", Namespace::Svg, markup);
    let math = |markup| inner("math", Namespace::MathMl, markup);
    assert_eq!(
        svg("<path viewbox=\"0\"/><lineargradient>x"),
        "<svg:path viewBox=\"0\"></svg:path><svg:linearGradient>x</svg:linearGradient>"
    );
    assert_eq!(svg("<a xlink:href=h>"), "<svg:a xlink:href=\"h\"></svg:a>");
    // CDATA sections open from the first token.
    assert_eq!(svg("<![CDATA[a<b]]>"), text("a<b"));
    // A breakout tag leaves foreign content: with only the root open
    // there is nothing to pop.
    assert_eq!(svg("<div>x"), "<div>x</div>");
    // An end tag at the topmost open element is ignored, not given to
    // "in body": a form end tag there leaves the form pointer set.
    assert_eq!(svg("</svg>x"), "x");
    assert_eq!(
        within(
            "<!doctype html><form><svg id=c></svg></form>",
            "</form><div><form>x"
        ),
        "<div>x</div>"
    );
    assert_eq!(svg("<g></svg>x"), "<svg:g>x</svg:g>");
    assert_eq!(svg("<g></g>x"), "<svg:g></svg:g>x");
    // Text needs no formatting reconstruction in foreign content.
    assert_eq!(svg("a\0b"), "a\u{fffd}b");
    assert_eq!(
        math("<mi>x</mi><definitionurl definitionurl=u>"),
        "<math:mi>x</math:mi><math:definitionurl definitionURL=\"u\"></math:definitionurl>"
    );
    // A MathML text integration point: text and tags are HTML's, but
    // mglyph and malignmark stay MathML.
    let mi = |markup| inner("mi", Namespace::MathMl, markup);
    assert_eq!(mi("<b>x</b>"), "<b>x</b>");
    assert_eq!(mi("<mglyph>"), "<math:mglyph></math:mglyph>");
    // annotation-xml: svg is SVG; it is an HTML integration point only
    // with an HTML encoding.
    let annotation = |encoding: Option<&str>, markup: &str| {
        let mut d = open("<!doctype html>");
        let f = &mut plenty();
        let context = d
            .create_element("annotation-xml", Namespace::MathMl, f)
            .unwrap();
        if let Some(encoding) = encoding {
            d.set_attribute(context, "encoding", encoding, f).unwrap();
        }
        set(&mut d, context, markup, false)
    };
    assert_eq!(annotation(None, "<svg>"), "<svg:svg></svg:svg>");
    assert_eq!(annotation(None, "<foo>"), "<math:foo></math:foo>");
    assert_eq!(annotation(Some("text/html"), "<foo>"), "<foo></foo>");
    assert_eq!(
        inner("foreignObject", Namespace::Svg, "<foo><![CDATA[x]]>"),
        "<foo><!--[CDATA[x]]--></foo>"
    );
    // An HTML context: CDATA is a bogus comment until foreign content.
    assert_eq!(
        html("div", "<svg><![CDATA[x]]></svg><![CDATA[y]]>"),
        "<svg:svg>x</svg:svg><!--[CDATA[y]]-->"
    );
}

// Step 11: the form element pointer is the nearest form at or above the
// context, so a form start tag is ignored under one (tests9.dat).
#[test]
fn the_form_pointer_comes_from_the_context() {
    assert_eq!(
        within(
            "<!doctype html><form><div id=c></div></form>",
            "<form><input>"
        ),
        "<input></input>"
    );
    assert_eq!(within("<!doctype html><form id=c></form>", "<form>x"), "x");
    assert_eq!(
        within("<!doctype html><div id=c></div>", "<form><input>"),
        "<form><input></input></form>"
    );
    // In table, a form is inserted only while the pointer is null.
    assert_eq!(
        within("<!doctype html><form><table id=c></table></form>", "<form>"),
        ""
    );
    assert_eq!(
        within("<!doctype html><table id=c></table>", "<form>"),
        "<form></form>"
    );
    // A form end tag clears the pointer though its form is not open, so
    // a later form start tag is taken.
    assert_eq!(
        within("<!doctype html><form><p id=c></p></form>", "</form><form>x"),
        "<form>x</form>"
    );
    // A template context under a form has the pointer too, and no
    // template element open to make it moot.
    assert_eq!(
        within(
            "<!doctype html><form><template id=c></template></form>",
            "<form>a"
        ),
        "a"
    );
    // The ancestor chain is followed straight up, so it ends at a
    // template's contents, not at its host.
    assert_eq!(
        within(
            "<!doctype html><form><template><div id=c></div></template></form>",
            "<form>a"
        ),
        "<form>a</form>"
    );
    // Inside a template element the pointer is not consulted.
    assert_eq!(
        within(
            "<!doctype html><form><div id=c></div></form>",
            "<template><form>a</form></template>"
        ),
        "<template><content><form>a</form></content></template>"
    );
}

// Step 2: the result is parsed in the context's document's quirks mode,
// which decides whether a table closes an open p.
#[test]
fn the_quirks_mode_is_the_documents() {
    let mut quirky = open("<div id=c></div>");
    let context = by_id(&quirky, "c");
    assert_eq!(
        set(&mut quirky, context, "<p><table>", false),
        "<p><table></table></p>"
    );
    assert_eq!(
        within("<!doctype html><div id=c></div>", "<p><table>"),
        "<p></p><table></table>"
    );
}

// The scripting flag in whole-document parsing (HTML's "in head", "in
// body"): off by default, as every consumer has it, so noscript holds
// markup; on, it holds raw text.
#[test]
fn documents_parse_noscript_by_the_scripting_flag() {
    let shape = |input: &str, scripting: bool| {
        let memory = td_alloc::Budget::new(html5::MAX_TREE_BYTES).unwrap();
        let (parsed, work) = parse_with_options(
            input,
            ParseLimits::default(),
            &memory,
            ParseOptions { scripting },
        );
        let d = parsed.unwrap();
        assert_eq!(d.work(), work);
        let mut out = String::new();
        dump(&d, d.root(), &mut out);
        out
    };
    let head = "<!doctype html><noscript><p>&amp;</p></noscript>";
    assert_eq!(
        shape(head, false),
        "<!doctype><html><head><noscript></noscript></head><body><p>&amp;</p></body></html>"
    );
    assert_eq!(
        shape(head, true),
        format!(
            "<!doctype><html><head><noscript>{}</noscript></head><body></body></html>",
            text("<p>&amp;</p>")
        )
    );
    let body = "<!doctype html><body><noscript><b>x</b></noscript>y";
    assert_eq!(
        shape(body, false),
        "<!doctype><html><head></head><body><noscript><b>x</b></noscript>y</body></html>"
    );
    assert_eq!(
        shape(body, true),
        format!(
            "<!doctype><html><head></head><body><noscript>{}</noscript>y</body></html>",
            text("<b>x</b>")
        )
    );
    // The default is off: parse is byte-identical to the flag off.
    for input in [head, body, "<noscript><noscript>x</noscript>"] {
        let mut out = String::new();
        let d = parse(input).unwrap();
        dump(&d, d.root(), &mut out);
        assert_eq!(out, shape(input, false));
    }
}

// The result replaces the children in one "replace all": a record for
// the fragment's children leaving it, then one for the context, and the
// emptied fragment is freed.
#[test]
fn inner_html_replaces_all_and_records_it() {
    let mut d = open("<!doctype html><div id=c><i></i><b></b></div>");
    let context = by_id(&d, "c");
    let old = kids(&d, context);
    let before = d.live_nodes();
    set(&mut d, context, "<p>x</p>y", false);
    let new = kids(&d, context);
    assert_eq!(new.len(), 2);
    // p, its text and the text y: three more, the fragment gone.
    assert_eq!(d.live_nodes(), before + 3);
    assert_eq!(d.records().count(), 2);
    let (fragment, added, removed, previous, next) = tree(record(&d, 0));
    assert_eq!(
        (added, removed, previous, next),
        (vec![], new.clone(), None, None)
    );
    assert!(d.node(fragment).is_none());
    assert_eq!(tree(record(&d, 1)), (context, new, old.clone(), None, None));
    // The old children stay allocated, parentless, for their holder.
    for id in old {
        assert_eq!(d.node(id).unwrap().parent(), None);
    }
    // Nothing to remove and nothing made: no record.
    let empty = d
        .create_element("div", Namespace::Html, &mut plenty())
        .unwrap();
    d.clear_records();
    set(&mut d, empty, "", false);
    assert_eq!(d.records().count(), 0);
}

// parse_fragment leaves the result in a new fragment in no tree, for
// insertAdjacentHTML and its kin to insert.
#[test]
fn parse_fragment_makes_a_detached_fragment() {
    let mut d = open("<!doctype html><table id=c></table>");
    let context = by_id(&d, "c");
    let records = d.records().count();
    let f = d
        .parse_fragment(
            context,
            "<tr><td><template>t</template>",
            ParseOptions::default(),
            &mut plenty(),
        )
        .unwrap();
    invariants(&d);
    assert!(matches!(
        d.node(f).unwrap().kind(),
        NodeKind::DocumentFragment
    ));
    assert_eq!(d.node(f).unwrap().parent(), None);
    assert_eq!(d.records().count(), records);
    assert_eq!(
        children(&d, f),
        "<tbody><tr><td><template><content>t</content></template></td></tr></tbody>"
    );
    assert_eq!(kids(&d, context), []);
    d.append_child(context, f, &mut plenty()).unwrap();
    invariants(&d);
    // A context must be an element.
    let text = d.create_text("t", &mut plenty()).unwrap();
    let before = state(&d);
    assert_eq!(
        d.parse_fragment(text, "x", ParseOptions::default(), &mut plenty()),
        Err(MutationError::Kind)
    );
    assert_eq!(
        d.set_inner_html(text, "x", ParseOptions::default(), &mut plenty()),
        Err(MutationError::Kind)
    );
    assert_eq!(state(&d), before);
}

// A document with freed slots, so a fragment reuses some and pushes
// others; and the id the next node gets, which an undone fragment must
// leave as it was.
fn worn(limits: ParseLimits) -> (MutableDocument, NodeId) {
    worn_with(limits, 2)
}
fn worn_with(limits: ParseLimits, spares: usize) -> (MutableDocument, NodeId) {
    let input = "<!doctype html><div id=c class=x title=y><i>old</i></div>";
    let mut d = MutableDocument::new(parse(input).unwrap(), limits).unwrap();
    let f = &mut plenty();
    for _ in 0..3 {
        let x = d.create_element("x", Namespace::Html, f).unwrap();
        d.free(x).unwrap();
    }
    let made: Vec<NodeId> = (0..spares)
        .map(|_| d.create_element("a", Namespace::Html, f).unwrap())
        .collect();
    for id in made {
        d.free(id).unwrap();
    }
    let c = by_id(&d, "c");
    (d, c)
}
// The ids the next nodes take: the free list, in order, then new slots.
fn next_id(d: &mut MutableDocument) -> Vec<NodeId> {
    (0..50)
        .map_while(|_| d.create_text("probe", &mut plenty()).ok())
        .collect()
}
const MARKUP: &str = "<p class=a>one<b>two</b></p><template><td>t</template><!--c-->";

// Fuel stepped from none to enough: each refusal is Work and leaves the
// tree, counts, records and free list as they were, whether the parse,
// the move or the replacement ran out.
#[test]
fn too_little_fuel_changes_nothing() {
    // More spare slots than the result takes, and fewer.
    let mut needed = 0;
    for spares in [40, 2] {
        let mut steps = 0;
        loop {
            let (mut d, c) = worn_with(ParseLimits::default(), spares);
            let before = state(&d);
            let mut fuel = Fuel::new(steps);
            match d.set_inner_html(c, MARKUP, ParseOptions::default(), &mut fuel) {
                Ok(()) => break,
                Err(error) => {
                    assert_eq!(error, MutationError::Work, "{steps}");
                    assert_eq!(state(&d), before, "{steps}");
                    invariants(&d);
                    let (mut fresh, _) = worn_with(ParseLimits::default(), spares);
                    assert_eq!(next_id(&mut d), next_id(&mut fresh), "{steps}");
                }
            }
            steps += 1;
            assert!(steps < 100_000);
        }
        assert!(steps > 100);
        needed = steps;
    }
    let steps = needed;
    // One step short, the result is made before the replacement runs
    // out, so the refusal above at that step was an undo.
    let (mut d, c) = worn(ParseLimits::default());
    let live = d.live_nodes();
    d.parse_fragment(
        c,
        MARKUP,
        ParseOptions::default(),
        &mut Fuel::new(steps - 1),
    )
    .unwrap();
    assert!(d.live_nodes() > live);
    // With exactly enough, it succeeds; fuel spent is what it took.
    let (mut d, c) = worn(ParseLimits::default());
    let mut fuel = Fuel::new(steps);
    d.set_inner_html(c, MARKUP, ParseOptions::default(), &mut fuel)
        .unwrap();
    assert_eq!(fuel.left(), 0);
    invariants(&d);
}

// The live limits: nodes, attributes, bytes and depth each below, at and
// above what the result takes, a refusal changing nothing.
#[test]
fn the_result_fits_the_live_limits() {
    let (base, c) = worn(ParseLimits::default());
    let (nodes, attributes, bytes) = (base.live_nodes(), base.live_attributes(), base.live_bytes());
    let mut d = base;
    set(&mut d, c, MARKUP, false);
    // Old children stay; the result adds what it holds.
    let added = (
        d.live_nodes() - nodes,
        d.live_attributes() - attributes,
        d.live_bytes() - bytes,
    );
    // Its fragment counts while it is made: one node more.
    let peak_nodes = nodes + added.0 + 1;
    let peak_bytes = bytes + added.2 + NODE_CHARGE;
    for (limits, error) in [
        (
            ParseLimits {
                nodes: peak_nodes,
                ..Default::default()
            },
            None,
        ),
        (
            ParseLimits {
                nodes: peak_nodes - 1,
                ..Default::default()
            },
            Some(MutationError::Nodes),
        ),
        (
            ParseLimits {
                attributes: attributes + added.1,
                ..Default::default()
            },
            None,
        ),
        (
            ParseLimits {
                attributes: attributes + added.1 - 1,
                ..Default::default()
            },
            Some(MutationError::Attributes),
        ),
        (
            ParseLimits {
                bytes: peak_bytes,
                ..Default::default()
            },
            None,
        ),
        (
            ParseLimits {
                bytes: peak_bytes - 1,
                ..Default::default()
            },
            Some(MutationError::Bytes),
        ),
        (
            ParseLimits {
                input: MARKUP.len(),
                ..Default::default()
            },
            None,
        ),
        (
            ParseLimits {
                input: MARKUP.len() - 1,
                ..Default::default()
            },
            Some(MutationError::Input),
        ),
    ] {
        let (mut d, c) = worn(limits);
        let before = state(&d);
        let result = d.set_inner_html(c, MARKUP, ParseOptions::default(), &mut plenty());
        assert_eq!(result.err(), error, "{limits:?}");
        invariants(&d);
        if error.is_some() {
            assert_eq!(state(&d), before);
            let (mut fresh, _) = worn(limits);
            assert_eq!(next_id(&mut d), next_id(&mut fresh));
        }
    }
}

// Depth: the result's deepest node lands at the context's depth plus its
// own; at the limit it fits, one past it is refused, never flattened.
#[test]
fn a_result_past_the_depth_limit_is_refused() {
    let limits = ParseLimits {
        depth: 6,
        ..Default::default()
    };
    // c is at depth 3 (html, body, c): its children at 4.
    let mut d = MutableDocument::new(
        parse_with_limits("<!doctype html><div id=c></div>", limits).unwrap(),
        limits,
    )
    .unwrap();
    let c = by_id(&d, "c");
    let before = state(&d);
    assert_eq!(
        d.set_inner_html(c, "<i><b><u>x", ParseOptions::default(), &mut plenty()),
        Err(MutationError::Depth)
    );
    assert_eq!(state(&d), before);
    set(&mut d, c, "<i><b>x", false);
    // A template's contents is a root of its own.
    set(
        &mut d,
        c,
        "<template><i><b><u><s>x</s></u></b></i></template>",
        false,
    );
    // Detached, the fragment holds the result one level down.
    let f = d
        .parse_fragment(
            c,
            "<i><b><u><s><a>x",
            ParseOptions::default(),
            &mut plenty(),
        )
        .unwrap();
    assert_eq!(children(&d, f), "<i><b><u><s><a>x</a></s></u></b></i>");
    invariants(&d);
    // The parse's own bound is the fragment's: an open element at the
    // limit fits, as appending it would; one past it, or text below it,
    // is refused by the parse itself.
    let f = d
        .parse_fragment(
            c,
            "<i><b><u><s><a><q></q>",
            ParseOptions::default(),
            &mut plenty(),
        )
        .unwrap();
    assert_eq!(
        children(&d, f),
        "<i><b><u><s><a><q></q></a></s></u></b></i>"
    );
    for markup in ["<i><b><u><s><a><q><em></em>", "<i><b><u><s><a><q>x"] {
        let before = state(&d);
        assert_eq!(
            d.parse_fragment(c, markup, ParseOptions::default(), &mut plenty()),
            Err(MutationError::Depth)
        );
        assert_eq!(state(&d), before);
    }
}

// The parse's work is the fuel's: refused for fuel, it has spent what
// it took, not the steps before it alone.
#[test]
fn a_refused_parse_spends_its_fuel() {
    let markup = "<p>".repeat(64);
    for steps in [40, 100, 400] {
        let (mut d, c) = worn(ParseLimits::default());
        let mut fuel = Fuel::new(steps);
        assert_eq!(
            d.set_inner_html(c, &markup, ParseOptions::default(), &mut fuel),
            Err(MutationError::Work)
        );
        assert!(fuel.left() < steps / 4, "{steps}: {}", fuel.left());
    }
}

// td-alloc refusal stepped up from too little room: each refusal is a
// resource error that leaves everything as it was, the free list
// included, until the edit fits (td-alloc/DESIGN.md, "Reservation
// admission and failure tests").
#[test]
fn allocation_refusal_changes_nothing() {
    let input = "<!doctype html><div id=c><i>old</i></div>";
    let mut extra = 0;
    let mut refusals = 0;
    loop {
        let memory = td_alloc::Budget::new(1 << 20).unwrap();
        let make = |memory: &td_alloc::Budget| {
            let parsed = parse_with_budget(input, ParseLimits::default(), memory).unwrap();
            let mut d = MutableDocument::new(parsed, ParseLimits::default()).unwrap();
            let f = &mut plenty();
            let x = d.create_element("x", Namespace::Html, f).unwrap();
            d.free(x).unwrap();
            d
        };
        let mut d = make(&memory);
        let c = by_id(&d, "c");
        let room = memory.limit() - memory.used();
        let hold = memory.charge(room.saturating_sub(extra)).unwrap();
        let before = state(&d);
        let result = d.set_inner_html(c, MARKUP, ParseOptions::default(), &mut plenty());
        drop(hold);
        match result {
            Ok(()) => break,
            Err(MutationError::Bytes | MutationError::Allocation) => {
                refusals += 1;
                assert_eq!(state(&d), before, "{extra}");
                invariants(&d);
                let mut fresh = make(&memory);
                assert_eq!(next_id(&mut d), next_id(&mut fresh), "{extra}");
            }
            Err(other) => panic!("{other:?}"),
        }
        extra += 8;
        assert!(extra < 1 << 20);
    }
    assert!(refusals > 10);
}

// The adoption agency's reinsertion holds the fragment's bound as an
// open element's push does, the root uncounted: a repaired tree at the
// limit fits.
#[test]
fn adoption_at_the_depth_limit_fits() {
    let limits = ParseLimits {
        depth: 6,
        ..Default::default()
    };
    let mut d = MutableDocument::new(
        parse_with_limits("<!doctype html><div id=c></div>", limits).unwrap(),
        limits,
    )
    .unwrap();
    let c = by_id(&d, "c");
    let f = d
        .parse_fragment(
            c,
            "<b><div><u><s><a><q></b>",
            ParseOptions::default(),
            &mut plenty(),
        )
        .unwrap();
    assert_eq!(
        children(&d, f),
        "<b></b><div><b><u><s><a><q></q></a></s></u></b></div>"
    );
    invariants(&d);
}

// The fragment's root is at depth 0, so an empty result fits a depth
// bound of 0, as replacing the children with none does.
#[test]
fn an_empty_result_fits_a_depth_limit_of_zero() {
    let mut worn = open("");
    let root = worn.root();
    loop {
        let next = worn
            .document()
            .nodes()
            .map(|(id, _)| id)
            .find(|id| *id != root);
        let Some(id) = next else { break };
        worn.free(id).unwrap();
    }
    let memory = td_alloc::Budget::new(1 << 20).unwrap();
    let limits = ParseLimits {
        depth: 0,
        ..Default::default()
    };
    let mut d = MutableDocument::new(worn.snapshot(&memory).unwrap(), limits).unwrap();
    let div = d
        .create_element("div", Namespace::Html, &mut plenty())
        .unwrap();
    let f = d
        .parse_fragment(div, "", ParseOptions::default(), &mut plenty())
        .unwrap();
    assert_eq!(children(&d, f), "");
    d.set_inner_html(div, "", ParseOptions::default(), &mut plenty())
        .unwrap();
    let before = state(&d);
    assert_eq!(
        d.set_inner_html(div, "x", ParseOptions::default(), &mut plenty()),
        Err(MutationError::Depth)
    );
    assert_eq!(state(&d), before);
    invariants(&d);
}

// A template whose contents were freed has nowhere for the result to
// go: refused with State, the tree as it was.
#[test]
fn a_template_without_its_contents_refuses_inner_html() {
    let mut d = open("<template id=c><b></b></template>");
    let c = by_id(&d, "c");
    let contents = d
        .node(c)
        .unwrap()
        .element()
        .unwrap()
        .template_contents
        .unwrap();
    d.free(contents).unwrap();
    let before = state(&d);
    assert_eq!(
        d.set_inner_html(c, "<i>", ParseOptions::default(), &mut plenty()),
        Err(MutationError::State)
    );
    assert_eq!(state(&d), before);
    invariants(&d);
}

// The setter's refusals before any parse (a context that is no element,
// a stale id, a template without its contents) cost one step, as every
// edit's constant checks do (td-html/DESIGN.md, "Mutable document").
#[test]
fn inner_html_refusals_cost_a_step() {
    let mut d = open("<p id=p>x</p><template id=t></template><s id=s></s>");
    let (p, t, s) = (by_id(&d, "p"), by_id(&d, "t"), by_id(&d, "s"));
    let text = kids(&d, p)[0];
    let contents = d
        .node(t)
        .unwrap()
        .element()
        .unwrap()
        .template_contents
        .unwrap();
    d.free(contents).unwrap();
    let parent = d.node(s).unwrap().parent.unwrap();
    d.remove_child(parent, s, &mut plenty()).unwrap();
    d.free(s).unwrap();
    for (context, error) in [
        (text, MutationError::Kind),
        (s, MutationError::Stale),
        (t, MutationError::State),
    ] {
        let before = state(&d);
        let mut fuel = Fuel::new(1);
        assert_eq!(
            d.set_inner_html(context, "<i>", ParseOptions::default(), &mut fuel),
            Err(error)
        );
        assert_eq!(fuel.left(), 0, "{error:?}");
        assert_eq!(
            d.set_inner_html(context, "<i>", ParseOptions::default(), &mut Fuel::new(0)),
            Err(MutationError::Work)
        );
        assert_eq!(state(&d), before);
    }
    invariants(&d);
}

// The markup is a string, not bytes to decode, so a leading U+FEFF is
// text, unlike a document's input, whose initial byte order mark is
// ignored ("Parsing HTML fragments" takes the string as it is).
#[test]
fn a_leading_feff_is_text_in_a_fragment() {
    assert_eq!(html("div", "\u{feff}x"), "\u{feff}x");
    assert_eq!(html("div", "\u{feff}<b>y</b>"), "\u{feff}<b>y</b>");
    assert_eq!(html("title", "\u{feff}x"), "\u{feff}x");
    let mut d = open("<p id=p></p>");
    let p = by_id(&d, "p");
    let fragment = d
        .parse_fragment(p, "\u{feff}", ParseOptions::default(), &mut plenty())
        .unwrap();
    assert_eq!(children(&d, fragment), "\u{feff}");
    // A document still ignores its initial one.
    let parsed = open("\u{feff}<p id=p>x</p>");
    assert_eq!(children(&parsed, body(&parsed)), "<p id=\"p\">x</p>");
}

#[test]
fn inner_text_rolls_back_partial_free_slot_reuse_and_only_reports_the_replacement() {
    let mut d = open("<body>old");
    let target = body(&d);
    let slots: [_; 8] = core::array::from_fn(|_| d.create_text("old", &mut plenty()).unwrap());
    for id in slots {
        d.free(id).unwrap();
    }
    let before = state(&d);
    let moves = d.moves();
    let mut complete = false;
    for steps in 0..100 {
        match d.set_inner_text(target, "a\r\nb\n\rc", &mut Fuel::new(steps)) {
            Ok(()) => {
                complete = true;
                break;
            }
            Err(e) => {
                assert_eq!(e, MutationError::Work);
                assert_eq!(state(&d), before);
                assert_eq!(d.moves(), moves);
                invariants(&d);
            }
        }
    }
    assert!(complete);
    assert_eq!(d.record_count(), 1);
    let changed = d.record(0).unwrap();
    assert_eq!(changed.target, target);
    assert_eq!(changed.added.len(), 6);
    assert_eq!(changed.removed.len(), 1);
    invariants(&d);
}
