//! The reader view (DESIGN.md, "Reader view"): a page's main text,
//! chosen by a bounded heuristic over td-page's tree, written out as
//! plain markup of headings, paragraphs, lists, quotations, tables,
//! preformatted text, images by their `alt` text and links, which td-web
//! then makes into a page in td's own style.
//!
//! The heuristic, after Readability's: each paragraph (`p`, `pre`,
//! `blockquote`) of at least `MIN_PARAGRAPH` scalars of text scores its
//! text less the text of its links; its parent takes that score and its
//! grandparent half of it. The element with the greatest score is the
//! main text, the first in tree order of equal ones; with none, the
//! `body`. Each walk visits a node at most once and td-html holds a tree
//! to `MAX_NODES` nodes and `MAX_DEPTH` levels, so the choice and the
//! writing are bounded by the tree; the markup written is bounded by
//! the caller's `most` bytes, cut there.

use td_alloc::{Budget, BudgetError, BudgetString, BudgetVec};
use td_html::document::{Document, Element, Namespace, Node, NodeId};
use td_page::tree::Tree;
use td_url::{Reference, Url};

/// The least text, in scalars, a paragraph scores with.
pub const MIN_PARAGRAPH: u32 = 25;

/// The deepest a walk descends: td-html's nesting bound and the root.
const STACK: usize = td_html::html5::MAX_DEPTH + 8;

/// The reader view's own sheet: a measure for reading, centred.
const SHEET: &str = "body{max-width:40em;margin:0 auto}";

/// What ends a reader view cut at its bound, room kept for it.
pub const CUT_NOTE: &str =
    "<p><em>[The reader view ends here: the page's text passed its bound.]</em>";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Enter,
    Leave,
}

/// `root`'s subtree walked in tree order: `visit` told each node as it is
/// entered, with its depth below `root`, and, after its children, as it
/// is left; a node whose entering answers false is neither descended
/// into nor left. Past `STACK` levels a node's children are passed over.
fn walk(
    document: &Document,
    root: NodeId,
    mut visit: impl FnMut(NodeId, &Node, Step, usize) -> bool,
) {
    let Some(node) = document.node(root) else {
        return;
    };
    if !visit(root, node, Step::Enter, 0) {
        return;
    }
    let mut stack = [root; STACK];
    let mut depth = 1;
    let mut next = node.first_child();
    loop {
        match next {
            Some(id) => {
                let Some(node) = document.node(id) else {
                    return;
                };
                if visit(id, node, Step::Enter, depth) {
                    if let (Some(child), Some(slot)) = (node.first_child(), stack.get_mut(depth)) {
                        *slot = id;
                        depth += 1;
                        next = Some(child);
                        continue;
                    }
                    visit(id, node, Step::Leave, depth);
                }
                next = node.next_sibling();
            }
            None => {
                depth -= 1;
                let Some(&id) = stack.get(depth) else {
                    return;
                };
                let Some(node) = document.node(id) else {
                    return;
                };
                visit(id, node, Step::Leave, depth);
                if depth == 0 {
                    return;
                }
                next = node.next_sibling();
            }
        }
    }
}

/// An HTML element's name, none for another namespace's.
fn html(element: &Element) -> Option<&str> {
    (element.namespace == Namespace::Html).then_some(element.name.as_str())
}

fn paragraph(name: &str) -> bool {
    matches!(name, "p" | "pre" | "blockquote")
}

/// The element with the greatest score, as the module's heuristic has
/// it; none when no paragraph scores.
fn main_text(document: &Document, budget: &Budget) -> Result<Option<NodeId>, BudgetError> {
    let count = document.len();
    let mut text = BudgetVec::filled(budget, count, 0u32)?;
    let mut links = BudgetVec::filled(budget, count, 0u32)?;
    // Inside the element at each depth: its nearest paragraph, and
    // whether it is in a link.
    let mut within = [(None::<NodeId>, false); STACK];
    walk(document, document.root(), |id, node, step, depth| {
        if step == Step::Leave {
            return true;
        }
        let outer = depth
            .checked_sub(1)
            .and_then(|up| within.get(up).copied())
            .unwrap_or((None, false));
        if let Some(scalars) = node.text().map(|text| text.chars().count()) {
            if let Some(at) = outer.0.map(NodeId::index) {
                let scalars = u32::try_from(scalars).unwrap_or(u32::MAX);
                if let Some(total) = text.get_mut(at) {
                    *total = total.saturating_add(scalars);
                }
                if let (true, Some(total)) = (outer.1, links.get_mut(at)) {
                    *total = total.saturating_add(scalars);
                }
            }
            return true;
        }
        let Some(element) = node.element() else {
            return true;
        };
        // What the writing leaves out scores nothing, so it is never the
        // main text nor inside it.
        let Some(name) = html(element).filter(|_| !matches!(shape(element), Shape::Skip)) else {
            return false;
        };
        let inner = (
            if paragraph(name) { Some(id) } else { outer.0 },
            outer.1 || name == "a",
        );
        if let Some(slot) = within.get_mut(depth) {
            *slot = inner;
        }
        true
    });
    let mut score = BudgetVec::filled(budget, count, 0u64)?;
    for (id, node) in document.nodes() {
        let at = id.index();
        let total = text.get(at).copied().unwrap_or(0);
        if total < MIN_PARAGRAPH {
            continue;
        }
        let own = u64::from(total.saturating_sub(links.get(at).copied().unwrap_or(0)));
        let parent = node.parent();
        let grandparent = parent.and_then(|up| document.node(up)?.parent());
        for (up, share) in [(parent, own), (grandparent, own / 2)] {
            if let Some(slot) = up.and_then(|up| score.get_mut(up.index())) {
                *slot = slot.saturating_add(share);
            }
        }
    }
    let mut best: Option<(NodeId, u64)> = None;
    walk(document, document.root(), |id, _, step, _| {
        let own = score.get(id.index()).copied().unwrap_or(0);
        if step == Step::Enter && own > best.map_or(0, |(_, most)| most) {
            best = Some((id, own));
        }
        true
    });
    Ok(best.map(|(id, _)| id))
}

/// The document's `body`, else its root.
fn body(document: &Document) -> NodeId {
    let root = document.root();
    let mut found = None;
    walk(document, root, |id, node, step, depth| {
        let named = node.element().and_then(html);
        if step == Step::Enter && found.is_none() && named == Some("body") {
            found = Some(id);
        }
        // `html` and `body` are near the root.
        found.is_none() && depth < 2
    });
    found.unwrap_or(root)
}

/// How an element is written out.
enum Shape {
    /// Not at all, nor what it holds.
    Skip,
    /// What it holds, without it.
    Clear,
    /// As the element named.
    Tag(&'static str),
    /// A link, to its `href` joined against the base.
    Link,
    /// An image, as its `alt` text.
    Image,
    /// An element with no content, as named.
    Void(&'static str),
}

fn shape(element: &Element) -> Shape {
    let Some(name) = html(element) else {
        return Shape::Skip;
    };
    let hidden = element.attribute("hidden").is_some()
        || element
            .attribute("aria-hidden")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"));
    if hidden {
        return Shape::Skip;
    }
    match name {
        "head" | "script" | "style" | "noscript" | "template" | "nav" | "aside" | "footer"
        | "form" | "button" | "input" | "select" | "textarea" | "label" | "iframe" | "object"
        | "embed" | "canvas" | "video" | "audio" | "dialog" | "menu" | "datalist" | "noembed"
        | "noframes" => Shape::Skip,
        "h1" => Shape::Tag("h1"),
        "h2" => Shape::Tag("h2"),
        "h3" => Shape::Tag("h3"),
        "h4" => Shape::Tag("h4"),
        "h5" => Shape::Tag("h5"),
        "h6" => Shape::Tag("h6"),
        "p" | "figcaption" => Shape::Tag("p"),
        "ul" => Shape::Tag("ul"),
        "ol" => Shape::Tag("ol"),
        "li" => Shape::Tag("li"),
        "dl" => Shape::Tag("dl"),
        "dt" => Shape::Tag("dt"),
        "dd" => Shape::Tag("dd"),
        "blockquote" => Shape::Tag("blockquote"),
        "pre" => Shape::Tag("pre"),
        "table" => Shape::Tag("table"),
        "caption" => Shape::Tag("caption"),
        "thead" => Shape::Tag("thead"),
        "tbody" => Shape::Tag("tbody"),
        "tfoot" => Shape::Tag("tfoot"),
        "tr" => Shape::Tag("tr"),
        "th" => Shape::Tag("th"),
        "td" => Shape::Tag("td"),
        "div" | "section" | "article" | "main" | "figure" | "header" | "address" | "details"
        | "summary" | "center" | "hgroup" => Shape::Tag("div"),
        "em" | "i" | "cite" | "var" => Shape::Tag("em"),
        "strong" | "b" => Shape::Tag("strong"),
        "code" | "kbd" | "samp" | "tt" => Shape::Tag("code"),
        "sub" => Shape::Tag("sub"),
        "sup" => Shape::Tag("sup"),
        "q" => Shape::Tag("q"),
        "s" | "del" | "strike" => Shape::Tag("s"),
        "a" if element.attribute("href").is_some() => Shape::Link,
        "img" => Shape::Image,
        "br" => Shape::Void("br"),
        "hr" => Shape::Void("hr"),
        _ => Shape::Clear,
    }
}

/// The markup written, held to its bound.
struct Out {
    text: BudgetString,
    most: usize,
    cut: bool,
    refused: Option<BudgetError>,
}

impl Out {
    /// `piece` written, or, past the bound, as much of it as fits at a
    /// character (`part`) or none of it, and nothing after.
    fn write(&mut self, piece: &str, part: bool) {
        if self.cut || self.refused.is_some() {
            return;
        }
        let room = self.most.saturating_sub(self.text.len());
        let mut end = if part || piece.len() <= room {
            piece.len().min(room)
        } else {
            0
        };
        while !piece.is_char_boundary(end) {
            end -= 1;
        }
        if end < piece.len() {
            self.cut = true;
        }
        if let Err(why) = self.text.try_push_str(piece.get(..end).unwrap_or_default()) {
            self.refused = Some(why);
        }
    }

    /// Markup written whole or not at all.
    fn put(&mut self, piece: &str) {
        self.write(piece, false);
    }

    /// What `markup` writes, a tag and its attributes, kept whole or let
    /// go whole where the bound cuts it, so the note that ends a cut
    /// view is never taken into a tag.
    fn whole(&mut self, markup: impl FnOnce(&mut Self)) {
        let mark = self.text.len();
        markup(self);
        if self.cut {
            self.text.truncate(mark);
        }
    }

    /// `text` written as text, cut at a character where the bound cuts
    /// it, or (`attribute`) as an attribute's value, an entity whole.
    fn escaped(&mut self, text: &str, attribute: bool) {
        let mut rest = text;
        while let Some(at) = rest.find(['&', '<', '>', '"']) {
            let Some((plain, special)) = rest.split_at_checked(at) else {
                break;
            };
            self.write(plain, !attribute);
            let mut chars = special.chars();
            match chars.next() {
                Some('&') => self.put("&amp;"),
                Some('<') => self.put("&lt;"),
                Some('>') => self.put("&gt;"),
                Some(_) if attribute => self.put("&quot;"),
                Some(_) => self.put("\""),
                None => {}
            }
            rest = chars.as_str();
        }
        self.write(rest, !attribute);
    }

    /// An opening tag, with the element's `id`, so a link to it in the
    /// view finds it.
    fn open(&mut self, name: &str, element: &Element) {
        self.whole(|out| {
            out.put("<");
            out.put(name);
            out.id(element);
            out.put(">");
        });
    }

    fn id(&mut self, element: &Element) {
        if let Some(id) = element.attribute("id").filter(|id| !id.is_empty()) {
            self.put(" id=\"");
            self.escaped(id, true);
            self.put("\"");
        }
    }

    fn close(&mut self, name: &str) {
        self.whole(|out| {
            out.put("</");
            out.put(name);
            out.put(">");
        });
    }

    /// A link's opening tag, its `href` joined against `base`: an
    /// address td-web fetches written whole, another as written.
    fn link(&mut self, element: &Element, base: &Url, edited: bool) {
        let href = element.attribute("href").unwrap_or_default();
        self.whole(|out| {
            out.put("<a");
            if edited {
                out.put(" data-td-edited-link");
            }
            out.id(element);
            out.put(" href=\"");
            let resolved = crate::address::resolve(out.text.budget(), base, href);
            match resolved.as_deref() {
                Ok(Reference::Fetch { url, fragment }) => {
                    out.escaped(url.origin(), true);
                    out.escaped(url.path_and_query(), true);
                    if let Some(fragment) = fragment {
                        out.put("#");
                        out.escaped(fragment, true);
                    }
                }
                _ => out.escaped(href, true),
            }
            out.put("\">");
        });
    }
}

/// Whether `root`'s subtree holds an HTML `h1` the writing keeps: one in
/// what it leaves out is not written, so it is no title.
fn has_h1(document: &Document, root: NodeId) -> bool {
    let mut found = false;
    walk(document, root, |_, node, _, _| {
        let Some(element) = node.element() else {
            return true;
        };
        if matches!(shape(element), Shape::Skip) {
            return false;
        }
        found |= html(element) == Some("h1");
        !found
    });
    found
}

/// The reader view of `tree`: its main text written out under its
/// title, its links joined against `base`, in storage `budget` charges,
/// at most `most` bytes, `CUT_NOTE` ending it where it was cut.
pub fn markup(
    tree: &Tree,
    base: &Url,
    budget: &Budget,
    most: usize,
) -> Result<BudgetString, BudgetError> {
    let document = tree.document();
    let root = match main_text(document, budget)? {
        Some(found) => found,
        None => body(document),
    };
    let mut out = Out {
        text: BudgetString::new(budget)?,
        most: most.saturating_sub(CUT_NOTE.len()),
        cut: false,
        refused: None,
    };
    let title = tree.title();
    out.whole(|out| {
        out.put("<!doctype html><title>");
        out.escaped(title, true);
        out.put("</title><style>");
        out.put(SHEET);
        out.put("</style>");
        if !title.is_empty() && !has_h1(document, root) {
            out.put("<h1>");
            out.escaped(title, true);
            out.put("</h1>");
        }
    });
    walk(document, root, |id, node, step, _| {
        if let Some(text) = node.text() {
            if step == Step::Enter {
                out.escaped(text, false);
            }
            return true;
        }
        let Some(element) = node.element() else {
            // The document and its fragments hold what is written.
            return true;
        };
        match (shape(element), step) {
            (Shape::Skip, _) => false,
            (Shape::Clear, _) => true,
            (Shape::Tag(name), Step::Enter) => {
                out.open(name, element);
                true
            }
            (Shape::Tag(name), Step::Leave) => {
                out.close(name);
                true
            }
            (Shape::Link, Step::Enter) => {
                out.link(element, base, document.edited_link(id));
                true
            }
            (Shape::Link, Step::Leave) => {
                out.close("a");
                true
            }
            (Shape::Image, Step::Enter) => {
                let alt = element.attribute("alt").map(str::trim).unwrap_or_default();
                if !alt.is_empty() {
                    out.whole(|out| {
                        out.put("<em>[");
                        out.escaped(alt, true);
                        out.put("]</em>");
                    });
                }
                false
            }
            (Shape::Void(name), Step::Enter) => {
                out.open(name, element);
                false
            }
            (Shape::Image | Shape::Void(_), Step::Leave) => true,
        }
    });
    if out.cut {
        out.cut = false;
        out.most = most;
        out.put(CUT_NOTE);
    }
    match out.refused {
        Some(why) => Err(why),
        None => Ok(out.text),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use td_page::tree::Source;

    fn budget() -> Budget {
        Budget::new(64 << 20).unwrap()
    }

    /// The reader markup of `page`, at most `most` bytes, its links
    /// joined against `https://example.org/a/`.
    fn read_most(page: &str, most: usize) -> std::string::String {
        let budget = budget();
        let tree = Tree::parse(page, Source::Markup, &budget).unwrap();
        let base = Url::parse("https://example.org/a/").unwrap();
        let written = markup(&tree, &base, &budget, most).unwrap();
        written.as_str().into()
    }

    fn read(page: &str) -> std::string::String {
        read_most(page, 1 << 20)
    }

    /// The body after the reader's own head.
    fn body_of(written: &str) -> &str {
        written.split_once("</style>").unwrap().1
    }

    fn words(n: usize) -> std::string::String {
        (0..n).map(|i| format!("word{i} ")).collect()
    }

    /// The paragraphs' container is the main text: the navigation, the
    /// side and the foot around it are left out, and the title heads it
    /// where the text has no `h1`.
    #[test]
    fn the_paragraphs_container_is_the_main_text() {
        let page = format!(
            "<title>T</title><nav><a href=/1>one</a><a href=/2>two</a></nav>\
             <div id=side><p>short</p></div>\
             <div id=story><p>{0}</p><p>{0}</p></div><footer><p>{0}</p></footer>",
            words(10)
        );
        let written = read(&page);
        assert!(written.starts_with("<!doctype html><title>T</title><style>"));
        let expected = format!(
            "<h1>T</h1><div id=\"story\"><p>{0}</p><p>{0}</p></div>",
            words(10)
        );
        assert_eq!(body_of(&written), expected);
        // An `h1` in what the writing leaves out is not written, so the
        // title still heads the text.
        let page = format!(
            "<title>T</title><div id=story><aside><h1>Ad</h1></aside>\
             <p>{0}</p><p>{0}</p></div>",
            words(10)
        );
        assert_eq!(body_of(&read(&page)), expected);
    }

    /// Text in links counts against its paragraph, so a block of links
    /// written as paragraphs loses to the prose beside it.
    #[test]
    fn link_text_does_not_score() {
        let links = format!("<p><a href=/x>{}</a></p>", words(20));
        let page = format!(
            "<h1>H</h1><div>{links}{links}{links}</div><section><p>{}</p></section>",
            words(8)
        );
        assert_eq!(
            body_of(&read(&page)),
            format!("<div><p>{}</p></div>", words(8))
        );
    }

    /// A paragraph under `MIN_PARAGRAPH` scalars scores nothing, and a
    /// page with no scoring paragraph reads its `body`; of two equal
    /// scores the first in tree order wins.
    #[test]
    fn short_paragraphs_score_nothing_and_ties_go_to_the_first() {
        let short = "<div><p>tiny</p></div><div><p>also tiny</p></div>";
        assert_eq!(
            body_of(&read(short)),
            "<div><p>tiny</p></div><div><p>also tiny</p></div>"
        );
        let at_least = "x".repeat(MIN_PARAGRAPH as usize);
        // Two equal blocks under one parent: the parent takes both.
        let page = format!("<div><p>{at_least}a</p></div><div><p>{at_least}b</p></div>");
        let both = format!("<div><p>{at_least}a</p></div><div><p>{at_least}b</p></div>");
        assert_eq!(body_of(&read(&page)), both);
        // Apart: the first.
        let page = format!(
            "<section><div><p>{at_least}a</p></div></section>\
             <section><div><p>{at_least}b</p></div></section>"
        );
        assert_eq!(
            body_of(&read(&page)),
            format!("<div><p>{at_least}a</p></div>")
        );
        let under = "x".repeat(MIN_PARAGRAPH as usize - 1);
        let page = format!("<div><p>{under}</p></div><div><p>{at_least}</p></div>");
        assert_eq!(
            body_of(&read(&page)),
            format!("<div><p>{at_least}</p></div>")
        );
    }

    /// Headings, lists, quotations, tables and inline emphasis are kept;
    /// links are joined against the base; an image is its `alt` text;
    /// script, style, hidden elements, forms and drawings are left out,
    /// and text is escaped.
    #[test]
    fn the_main_text_is_written_plain() {
        let page = format!(
            "<title>Head</title><article><h1>Head</h1><h2>Sub</h2><p>{} <a href=../b#c>link</a> \
             <a href=\"mailto:x@y\">mail</a> <b>bold</b> <i>it</i> a &lt; b &amp; c</p>\
             <ul><li>one<li>two</ul><blockquote>quoted</blockquote>\
             <table><tr><td>cell</td></tr></table>\
             <p><img src=p.png alt=\"a cat\"><img src=q.png></p>\
             <script>no()</script><style>p{{}}</style><p hidden>gone</p>\
             <span aria-hidden=true>gone</span><form><input value=gone></form>\
             <svg><text>gone</text></svg><nav>gone</nav><pre>  kept\n  as is</pre></article>",
            words(10)
        );
        let written = read(&page);
        let body = body_of(&written);
        assert!(!body.contains("gone") && !body.contains("no()"), "{body}");
        for kept in [
            "<div><h1>Head</h1><h2>Sub</h2><p>",
            "<a href=\"https://example.org/b#c\">link</a>",
            "<a href=\"mailto:x@y\">mail</a>",
            "<strong>bold</strong> <em>it</em> a &lt; b &amp; c</p>",
            "<ul><li>one</li><li>two</li></ul><blockquote>quoted</blockquote>",
            "<table><tbody><tr><td>cell</td></tr></tbody></table>",
            "<p><em>[a cat]</em></p>",
            "<pre>  kept\n  as is</pre>",
        ] {
            assert!(body.contains(kept), "{kept}: {body}");
        }
        assert!(
            body.starts_with("<div><h1>Head</h1>"),
            "no second title: {body}"
        );
    }

    /// What a page never shows, a control's choices and the unparsed
    /// markup for browsers without frames or plugins, is neither written
    /// nor scored.
    #[test]
    fn choices_and_fallback_markup_are_left_out() {
        let few = format!("<p>{}</p>", words(10)).repeat(3);
        let long = words(200);
        for hidden in [
            format!("<datalist><option>{long}</option><p>{long}</p></datalist>"),
            format!("<noembed><p>{long}</p></noembed>"),
            format!("<noframes><p>{long}</p></noframes>"),
        ] {
            let page = format!("<article>{hidden}{few}</article>");
            assert_eq!(body_of(&read(&page)), format!("<div>{few}</div>"), "{page}");
            let page = format!("<div>{hidden}</div><article>{few}</article>");
            assert_eq!(body_of(&read(&page)), format!("<div>{few}</div>"), "{page}");
        }
    }

    /// The markup is held to its bound, ended by `CUT_NOTE` where cut.
    #[test]
    fn the_markup_is_cut_at_its_bound() {
        let page = format!("<p>{}</p>", words(2000));
        let whole = read(&page);
        assert!(!whole.ends_with(CUT_NOTE));
        let most = 1000;
        let cut = read_most(&page, most);
        assert!(cut.len() <= most, "{}", cut.len());
        assert!(cut.ends_with(CUT_NOTE), "{cut}");
        assert!(whole.starts_with(cut.strip_suffix(CUT_NOTE).unwrap()));
    }

    /// A cut falls in text or between tags, never inside one, so the
    /// note after it is read as text, at every bound.
    #[test]
    fn a_cut_never_falls_inside_a_tag() {
        let item = "<p id=p>one <a href=/far/away/link>a &amp; link</a> \
                    <img alt=\"a long alternative\"> two</p>";
        let page = item.repeat(20);
        let whole = read(&page);
        for most in 200..400 {
            let cut = read_most(&page, most);
            let head = cut.strip_suffix(CUT_NOTE).unwrap();
            assert!(whole.starts_with(head), "{most}");
            let (open, close) = (head.rfind('<').unwrap(), head.rfind('>').unwrap());
            assert!(open < close, "{most}: {head}");
            let amp = head.rfind('&').unwrap_or(0);
            assert!(head.get(amp..).unwrap().contains(';'), "{most}: {head}");
        }
    }

    /// An element's `id` is kept, so a link to it in the view finds it.
    #[test]
    fn ids_are_kept_for_links_within_the_page() {
        let page = format!(
            "<article><h2 id=s>Part</h2><p>{} <a id=l href=#s>to part</a></p></article>",
            words(10)
        );
        let body = read(&page);
        assert!(body.contains("<h2 id=\"s\">Part</h2>"), "{body}");
        assert!(
            body.contains("<a id=\"l\" href=\"https://example.org/a/#s\">to part</a>"),
            "{body}"
        );
    }

    /// What the writing leaves out is never the main text: twenty
    /// paragraphs in an aside, or hidden, lose to three in the article.
    #[test]
    fn what_is_left_out_scores_nothing() {
        let many = format!("<p>{}</p>", words(10)).repeat(20);
        let few = format!("<p>{}</p>", words(10)).repeat(3);
        for wrap in ["aside", "footer", "nav", "form"] {
            let page = format!("<{wrap}>{many}</{wrap}><article>{few}</article>");
            assert_eq!(body_of(&read(&page)), format!("<div>{few}</div>"), "{wrap}");
        }
        let page = format!("<div hidden>{many}</div><article>{few}</article>");
        assert_eq!(body_of(&read(&page)), format!("<div>{few}</div>"));
    }

    /// The writing's storage is the caller's budget, refused whole.
    #[test]
    fn a_budget_too_small_refuses_the_reader() {
        let budget = budget();
        let page = format!("<p>{}</p>", words(50));
        let tree = Tree::parse(&page, Source::Markup, &budget).unwrap();
        let base = Url::parse("https://example.org/").unwrap();
        let small = Budget::new(Budget::metadata_bytes() + 64).unwrap();
        assert!(markup(&tree, &base, &small, 1 << 20).is_err());
    }
}
