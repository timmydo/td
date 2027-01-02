//! A page's document tree (td-web/DESIGN.md §10, "Pipeline and threads" and
//! "Places"): td-html's tree, parsed under the page's tree term, with
//! td-web's tables over it, each a node's: its place in tree order and the
//! link it lies in. The markup td-web writes for its own pages and for a
//! text page is made here too.

use crate::controls::{self, Control, Public};
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString, BudgetVec};
use td_html::document::{parse_with_budget, Document, Namespace, NodeId, NodeKind};
use td_html::html5::{ParseError, ParseLimits, MAX_TREE_BYTES};
use td_std::borrow::Cow;
use td_url::Url;

/// A node with no rank: outside the tree, as a template's contents are.
pub const NONE: u32 = u32::MAX;
/// The most characters of a page's title.
pub const MAX_TITLE: usize = 200;
/// What a text page's text follows: td-html's tokenizer ends markup at
/// `plaintext`, so the rest is one text node.
pub const TEXT_PREFIX: &str = "<!doctype html><plaintext>";
/// The most bytes of text td-web writes a page of its own from.
pub const MAX_OWN_TEXT: usize = 4096;
/// The most bytes of markup td-web writes a page of its own as
/// (`pipeline::own_markup_page`).
pub const MAX_OWN_MARKUP: usize = 1 << 20;

/// What a page was made from, which decides what `F9` and a relayout do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    /// A reply's markup.
    Markup,
    /// A text page (td-web/DESIGN.md §10, "Cuts"), a reply's text or rung 3's.
    Text,
    /// A page td-web wrote: an error, a type it does not show, or a list
    /// of its own (its history, its bookmarks).
    Own,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Interaction {
    pub target: Option<NodeId>,
    pub hover: Option<NodeId>,
    pub active: Option<NodeId>,
    pub within: bool,
    pub focus: Option<NodeId>,
    pub visible: bool,
}

/// The pictures past the `Tree::pictures` prefix, by
/// what a click on one does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Past {
    /// Inline drawings: they have no address to open.
    pub drawings: usize,
    /// `img`s in a link, which the click follows.
    pub linked: usize,
    pub images: usize,
}

pub struct Tree {
    interaction: Interaction,
    paths: Option<BudgetShared<BudgetVec<u8>>>,
    flipped: Option<BudgetShared<BudgetVec<NodeId>>>,
    document: BudgetShared<Document>,
    pub(crate) scripting: bool,
    tables: BudgetShared<Tables>,
    toggles: Option<BudgetShared<BudgetVec<u8>>>,
    public: Option<BudgetShared<Inputs>>,
    pub(crate) canvases: Option<BudgetShared<crate::canvas::Surfaces>>,
}

struct Tables {
    source: Source,
    disclosures: bool,
    /// Each node's place in tree order, by its index.
    rank: BudgetVec<u32>,
    /// Each node's nearest `a` or `area` with an `href`, itself included.
    link: BudgetVec<Option<NodeId>>,
    /// Fieldset, disclosure and inherited direction bits, indexed by node.
    fieldset: BudgetVec<u8>,
    /// `style` elements whose type is CSS's and `<link rel=stylesheet>`s
    /// with an `href`, in tree order.
    sheets: BudgetVec<NodeId>,
    /// Split inline sheets from snapshots, sorted by rank.
    joined: BudgetVec<(u32, BudgetString)>,
    /// `img` elements with a `src` not blank, a `srcset` or a
    /// `picture`'s `source` with one, and inline drawings
    /// (`Tree::drawing`), in tree order. Count the suffix for readers
    /// that lay only a prefix.
    pictures: BudgetVec<NodeId>,
    variable_drawings: BudgetVec<u32>,
    past: Past,
    base: Option<NodeId>,
    /// The base as the page's session judged it, none without a `base`
    /// element. Not set for a page without a session: the element says it.
    judged: Option<Option<BudgetShared<Url>>>,
    title: BudgetString,
    /// The form controls with a `form` attribute, in tree order, each
    /// with the form it names (`Tree::named_owner`).
    named: BudgetVec<Named>,
}

/// The sparse display values in tree order. Keep full identities to
/// refresh them from the same live document without walking it again.
type Inputs = BudgetVec<(u32, NodeId, Display)>;

enum Display {
    Text(BudgetString, bool),
    Checkbox(bool),
}

fn public_kind(element: &td_html::document::Element) -> Option<&str> {
    if element
        .attribute("autocomplete")
        .is_some_and(|a| !a.eq_ignore_ascii_case("on") && !a.eq_ignore_ascii_case("off"))
    {
        return None;
    }
    Some(element.attribute("type").unwrap_or("text"))
}

impl Display {
    fn copy<'a>(
        element: &td_html::document::Element,
        page: &Budget,
        value: impl FnOnce() -> Option<(Public<'a>, bool)>,
    ) -> Result<Option<Self>, BudgetError> {
        let Some(kind) = public_kind(element) else {
            return Ok(None);
        };
        if kind.eq_ignore_ascii_case("checkbox") {
            if let Some((Public::Checkbox(b), _)) = value() {
                return Ok(Some(Self::Checkbox(b)));
            }
        } else if kind.eq_ignore_ascii_case("text") || kind.eq_ignore_ascii_case("search") {
            if let Some((Public::Text(text), edited)) = value() {
                let bytes = controls::field_scalars(text).map(char::len_utf8).sum();
                if bytes == text.len() {
                    return Ok(Some(Self::Text(BudgetString::copy(page, text)?, edited)));
                }
                let mut out = td_alloc::BudgetString::with_capacity(page, bytes)?;
                for c in controls::field_scalars(text) {
                    out.try_push(c)?;
                }
                return Ok(Some(Self::Text(out, edited)));
            }
        }
        Ok(None)
    }
}

/// A form control with a `form` attribute (HTML §4.10.17.3): its form
/// owner is the first element in tree order whose ID the attribute
/// names when that is a `form`, else none, whatever form it lies in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Named {
    pub rank: u32,
    pub node: NodeId,
    pub owner: Option<NodeId>,
    /// It lies in a `datalist`, so is never submitted (HTML §4.10.21.4).
    pub barred: bool,
}

/// The form controls a `form` attribute may place in a form other than
/// the one they lie in.
const NAMING: &[&str] = &["input", "button", "select", "textarea"];

/// Gives each of `named` the form its `form` attribute names: the first
/// element of the tree, in tree order, with that ID, when it is an HTML
/// `form`. One walk of the tree, each ID looked up among the attributes
/// sorted, made in `page` and let go after.
fn resolve_owners(
    document: &Document,
    named: &mut [Named],
    page: &Budget,
) -> Result<(), BudgetError> {
    let value = |n: &Named| {
        document
            .node(n.node)
            .and_then(|node| node.element())
            .and_then(|e| e.attribute("form"))
            .unwrap_or("")
    };
    let mut sorted: BudgetVec<u32> = td_alloc::BudgetVec::with_capacity(page, named.len())?;
    for at in 0..named.len() {
        sorted.try_push(u32::try_from(at).unwrap_or(u32::MAX))?;
    }
    let of = |at: u32| named.get(at as usize).map_or("", value);
    sorted.sort_unstable_by(|&a, &b| of(a).cmp(of(b)));
    // Each one's form, once settled: an ID's first element settles all
    // that name it.
    let mut found: BudgetVec<Option<Option<NodeId>>> = BudgetVec::filled(page, named.len(), None)?;
    let mut open = named.len();
    let mut at = Some(document.root());
    while let Some(id) = at {
        at = next(document, id, false);
        if open == 0 {
            break;
        }
        let Some(element) = document.node(id).and_then(|n| n.element()) else {
            continue;
        };
        if document.in_shadow_tree(id) {
            continue;
        }
        // An ID is never empty, so `form=""` names nothing.
        let Some(key) = element.attribute("id").filter(|key| !key.is_empty()) else {
            continue;
        };
        let start = sorted.partition_point(|&i| of(i) < key);
        let form =
            (element.namespace == Namespace::Html && element.name.as_str() == "form").then_some(id);
        for &i in sorted.get(start..).unwrap_or(&[]) {
            if of(i) != key {
                break;
            }
            if let Some(slot) = found.get_mut(i as usize).filter(|slot| slot.is_none()) {
                *slot = Some(form);
                open -= 1;
            }
        }
    }
    for (n, form) in named.iter_mut().zip(found.iter()) {
        n.owner = form.flatten();
    }
    Ok(())
}

/// The name of the td-html limit a refusal met, for the status row.
pub fn refused(error: ParseError) -> &'static str {
    match error {
        ParseError::Input => "MAX_INPUT_BYTES",
        ParseError::Nodes => "MAX_NODES",
        ParseError::Attributes => "MAX_ATTRIBUTES",
        ParseError::Bytes => "MAX_TREE_BYTES",
        ParseError::Depth => "MAX_DEPTH",
        ParseError::AttributesPerTag => "MAX_ATTRIBUTES_PER_TAG",
        ParseError::NameBytes => "MAX_NAME_BYTES",
        ParseError::AttributeBytes => "MAX_ATTRIBUTE_BYTES",
        ParseError::Work => "MAX_WORK",
        ParseError::State => "the parser's state",
        ParseError::Allocation => "memory",
    }
}

/// Why a tree was not made.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    Parse(&'static str),
    Memory,
}
impl From<BudgetError> for Refusal {
    fn from(_: BudgetError) -> Self {
        Self::Memory
    }
}

/// A node is disabled by a `fieldset disabled` above it (HTML §4.10.18.5).
const OFF: u8 = 1;
/// A fieldset's first `legend` child has been met.
const LEGEND: u8 = 2;
/// A `fieldset disabled`, marked as the walk meets it, so its children
/// test a bit rather than its attributes.
const DISABLING: u8 = 4;
const SUMMARY: u8 = 8;
const DISCLOSURE: u8 = 16;
const OPEN: u8 = 32;
const AUTO: u8 = 64;
const RTL: u8 = 128;
// Only in the separate user toggles vector.
const CHANGED: u8 = 64;

/// Whether `id`, a child of `parent` met in tree order, is disabled by a
/// fieldset: as its parent is, or by its parent, a disabled fieldset,
/// unless `id` is that fieldset's first `legend` child, which only the
/// fieldsets above it disable. One lookup of each, so the walk stays
/// linear.
fn fieldset_disabled(
    document: &Document,
    fieldset: &mut BudgetVec<u8>,
    parent: NodeId,
    id: NodeId,
) -> bool {
    let Some(bits) = fieldset.get_mut(parent.index()) else {
        return false;
    };
    let inherited = *bits & OFF != 0;
    let disabling = *bits & DISABLING != 0;
    if !disabling {
        return inherited;
    }
    let legend = html_element(document, id).is_some_and(|e| e.name == "legend");
    if legend && *bits & LEGEND == 0 {
        *bits |= LEGEND;
        return inherited;
    }
    true
}

fn html_element(document: &Document, id: NodeId) -> Option<&td_html::document::Element> {
    document
        .node(id)?
        .element()
        .filter(|element| element.namespace == Namespace::Html)
}

/// Whether a `style` element's `type`, if any, is CSS's: empty or
/// `text/css` itself (HTML, "update a style block").
fn css(element: &td_html::document::Element) -> bool {
    let kind = element.attribute("type").unwrap_or("");
    kind.is_empty() || kind.trim().eq_ignore_ascii_case("text/css")
}

/// Whether a `link` names a style sheet to apply: its `rel` holds
/// `stylesheet` and not `alternate`, it is not `disabled`, it has an
/// `href`, and its `type`, if any, is CSS's by its MIME essence
/// (td-web/DESIGN.md §10, "Subresources").
fn linked(element: &td_html::document::Element) -> bool {
    let rel = element.attribute("rel").unwrap_or("");
    let has = |name: &str| {
        rel.split(|c: char| c.is_ascii_whitespace())
            .any(|token| token.eq_ignore_ascii_case(name))
    };
    let kind = element.attribute("type").unwrap_or("");
    let essence = kind.split(';').next().unwrap_or("").trim();
    has("stylesheet")
        && !has("alternate")
        && element.attribute("disabled").is_none()
        && (kind.trim().is_empty() || essence.eq_ignore_ascii_case("text/css"))
        && element
            .attribute("href")
            .is_some_and(|href| !href.trim_matches(|c: char| c <= ' ').is_empty())
}

/// Whether an `img` names a picture to fetch: a `src` that is not blank,
/// a `srcset`, or, its parent a `picture`, a `source` before it with a
/// `srcset` (td-web/DESIGN.md §10, "Subresources"). Which of them it
/// shows is `sources::select`'s; td-mail reads its `src` alone. `walk`
/// is the build's, its `img`s asked in tree order.
fn picture(walk: &mut SourceWalk<'_>, id: NodeId, element: &td_html::document::Element) -> bool {
    let document = walk.sources.document;
    element.attribute("src").is_some_and(|src| {
        !src.trim_matches(|c: char| c.is_ascii_whitespace())
            .is_empty()
    }) || srcset(element).is_some()
        || walk
            .first(id, |&source| {
                html_element(document, source).and_then(srcset).is_some()
            })
            .is_some()
}

/// The `source` elements an `img` whose parent is a `picture` may take
/// its candidates from: the picture's children before it, in tree order,
/// at most `MAX_SOURCES` of them among at most `MAX_PICTURE_CHILDREN`
/// children; none for an `img` in no `picture`. Those after it and the
/// picture's other children are not HTML's sources.
pub struct PictureSources<'a> {
    document: &'a Document,
    img: NodeId,
    at: Option<NodeId>,
    sources: usize,
    children: usize,
}

impl<'a> PictureSources<'a> {
    fn new(document: &'a Document, img: NodeId) -> Self {
        let at = picture_of(document, img).and_then(|parent| document.node(parent)?.first_child());
        Self {
            document,
            img,
            at,
            sources: 0,
            children: 0,
        }
    }
}

/// An element's parent, if it is a `picture`.
fn picture_of(document: &Document, id: NodeId) -> Option<NodeId> {
    document.node(id)?.parent().filter(|&parent| {
        html_element(document, parent).is_some_and(|e| e.name.as_str() == "picture")
    })
}

/// One walk of each `picture`'s `source`s for `img`s asked in tree order:
/// an `img` takes the first of its `PictureSources` that passes, the walk
/// going on from where the picture's last `img` left it, so a picture's
/// children are walked once however many `img`s it has. A source that
/// passed for an earlier `img` is before each later one and is theirs;
/// an `img` of another `picture` starts that picture's walk afresh. One
/// walk serves one test of passing.
pub struct SourceWalk<'a> {
    picture: Option<NodeId>,
    sources: PictureSources<'a>,
    found: Option<NodeId>,
}

impl<'a> SourceWalk<'a> {
    fn new(document: &'a Document) -> Self {
        Self {
            picture: None,
            sources: PictureSources {
                document,
                img: document.root(),
                at: None,
                sources: 0,
                children: 0,
            },
            found: None,
        }
    }

    /// The first of `img`'s `PictureSources` that `passes`.
    pub fn first(&mut self, img: NodeId, passes: impl FnMut(&NodeId) -> bool) -> Option<NodeId> {
        let picture = picture_of(self.sources.document, img)?;
        if self.picture == Some(picture) {
            if self.found.is_some() {
                return self.found;
            }
            self.sources.img = img;
        } else {
            self.picture = Some(picture);
            self.sources = PictureSources::new(self.sources.document, img);
        }
        self.found = self.sources.find(passes);
        self.found
    }
}

impl Iterator for PictureSources<'_> {
    type Item = NodeId;

    fn next(&mut self) -> Option<NodeId> {
        loop {
            let id = self.at.filter(|&id| id != self.img)?;
            if self.children == crate::sources::MAX_PICTURE_CHILDREN {
                self.at = None;
                return None;
            }
            self.children += 1;
            self.at = self.document.node(id).and_then(|node| node.next_sibling());
            if !html_element(self.document, id).is_some_and(|e| e.name.as_str() == "source") {
                continue;
            }
            if self.sources == crate::sources::MAX_SOURCES {
                self.at = None;
                return None;
            }
            self.sources += 1;
            return Some(id);
        }
    }
}

/// An `img`'s `srcset`: one not blank and within `MAX_SRCSET_BYTES`, a
/// longer one counted absent.
fn srcset(element: &td_html::document::Element) -> Option<&str> {
    element.attribute("srcset").filter(|srcset| {
        srcset.len() <= crate::sources::MAX_SRCSET_BYTES
            && !srcset
                .trim_matches(|c: char| c.is_ascii_whitespace())
                .is_empty()
    })
}

/// Whether a sheet is in the preferred style sheet set: untitled, or
/// titled as the first titled sheet was, which names the set.
fn in_set<'a>(element: &'a td_html::document::Element, preferred: &mut Option<&'a str>) -> bool {
    match element.attribute("title").filter(|title| !title.is_empty()) {
        None => true,
        Some(title) => *preferred.get_or_insert(title) == title,
    }
}

/// A page's own sheet as its tree gives it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sheet<'a> {
    /// A `style` element's text and `media`.
    Inline {
        text: &'a str,
        media: Option<&'a str>,
    },
    /// A `<link rel=stylesheet>`'s `href` and `media`.
    Linked {
        href: &'a str,
        media: Option<&'a str>,
    },
}

/// The next node after `id` in tree order, its subtree included unless
/// `skip` is set; none past the last.
fn next(document: &Document, id: NodeId, skip: bool) -> Option<NodeId> {
    let node = document.node(id)?;
    if !skip {
        if let Some(child) = node.first_child() {
            return Some(child);
        }
    }
    let mut at = Some(id);
    while let Some(here) = at {
        let node = document.node(here)?;
        if let Some(sibling) = node.next_sibling() {
            return Some(sibling);
        }
        at = node.parent();
    }
    None
}

const HOVER: u8 = 1;
const ACTIVE: u8 = 2;
const WITHIN: u8 = 4;

impl td_layout::StateProvider for Tree {
    fn state(&self, node: NodeId, state: td_css::selectors::State) -> bool {
        use td_css::selectors::State;
        let on_path = |bit| {
            self.paths
                .as_ref()
                .and_then(|v| v.get(node.index()))
                .is_some_and(|v| *v & bit != 0)
        };
        match state {
            State::Hover => on_path(HOVER),
            State::Active => on_path(ACTIVE),
            State::FocusWithin => on_path(WITHIN),
            State::PlaceholderShown if self.scripting => {
                matches!(self.public(node), Some(Public::Text("")))
            }
            State::PlaceholderShown => self.native_empty(node).is_some_and(|empty| {
                empty
                    ^ self
                        .flipped
                        .as_ref()
                        .is_some_and(|ids| ids.binary_search(&node).is_ok())
            }),
            State::Focus => self.interaction.focus == Some(node),
            State::Target => self.interaction.target == Some(node),
            State::FocusVisible => self.interaction.visible && self.interaction.focus == Some(node),
            State::Checked | State::PopoverOpen => false,
        }
    }

    fn details_open(&self, node: NodeId) -> Option<bool> {
        let bits = *self.tables.fieldset.get(node.index())?;
        let toggle = self
            .toggles
            .as_ref()
            .and_then(|v| v.get(node.index()))
            .copied()
            .unwrap_or(0);
        // Preserve a parsed open value only until the first activation.
        (bits & DISCLOSURE != 0 && (bits & OPEN == 0 || toggle & CHANGED != 0))
            .then_some((bits ^ toggle) & OPEN != 0)
    }

    fn summary(&self, node: NodeId) -> bool {
        self.is_summary(node)
    }
}

impl Tree {
    pub fn interaction(&self) -> Interaction {
        self.interaction
    }

    fn native_empty(&self, node: NodeId) -> Option<bool> {
        if self.scripting {
            return None;
        }
        let element = html_element(self.document(), node)?;
        if element.name != "input" || element.attribute("placeholder").is_none() {
            return None;
        }
        let kind = public_kind(element)?;
        if !kind.eq_ignore_ascii_case("text") && !kind.eq_ignore_ascii_case("search") {
            return None;
        }
        Some(element.attribute("value").unwrap_or("").is_empty())
    }

    /// Native edits can change which public placeholders are visible.
    /// Keep only the IDs whose empty bit differs from the markup. The
    /// caller supplies edited fields in ascending node order.
    pub fn reconcile<I: Iterator<Item = NodeId>>(
        &self,
        state: Interaction,
        edits: impl Fn() -> I,
        forms: &dyn controls::State,
        page: &Budget,
    ) -> Result<Option<BudgetShared<Self>>, BudgetError> {
        let flipped = || {
            edits().filter(|&id| {
                self.native_empty(id).is_some_and(|empty| {
                    forms.typed(id).is_some_and(|text| text.is_empty() != empty)
                })
            })
        };
        let changed = !self
            .flipped
            .iter()
            .flat_map(|v| v.iter().copied())
            .eq(flipped());
        if !changed && self.interaction == state {
            return Ok(None);
        }
        let mut next = self.with_state(state, page)?;
        if changed {
            let mut ids = BudgetVec::new(page)?;
            for id in flipped() {
                if ids.last().is_some_and(|&n| n >= id) {
                    return Err(BudgetError::Limit);
                }
                ids.try_push(id)?;
            }
            next.flipped = if ids.is_empty() {
                None
            } else {
                Some(BudgetShared::new(page, ids)?)
            };
        }
        Ok(Some(BudgetShared::new(page, next)?))
    }

    /// Project the paths once, never during selector matching.
    pub fn interacting(
        &self,
        state: Interaction,
        page: &Budget,
    ) -> Result<BudgetShared<Self>, BudgetError> {
        BudgetShared::new(page, self.with_state(state, page)?)
    }

    fn with_state(&self, state: Interaction, page: &Budget) -> Result<Self, BudgetError> {
        let mut next = self.without_canvases()?;
        next.canvases = self
            .canvases
            .as_ref()
            .map(BudgetShared::try_clone)
            .transpose()?;
        next.set_interaction(state, page)?;
        Ok(next)
    }

    /// Restore a previous snapshot's state on the same live document.
    /// Drop disconnected nodes and rebuild the path even if the leaf
    /// survived because the page can reparent it.
    pub fn restore_interaction(
        &mut self,
        previous: &Tree,
        page: &Budget,
    ) -> Result<(), BudgetError> {
        let mut state = previous.interaction();
        state.hover = state.hover.filter(|&id| self.rank(id) != NONE);
        state.active = state.active.filter(|&id| self.rank(id) != NONE);
        state.focus = state.focus.filter(|&id| self.rank(id) != NONE);
        state.visible &= state.focus.is_some();
        state.within &= state.focus.is_some();
        self.set_interaction(state, page)
    }

    fn set_interaction(&mut self, state: Interaction, page: &Budget) -> Result<(), BudgetError> {
        if self.source() != Source::Markup || self.scripting && state.target.is_some() {
            return Err(BudgetError::Limit);
        }
        let paths = |s: Interaction| [s.hover, s.active, s.within.then_some(s.focus).flatten()];
        if paths(state) != paths(self.interaction) {
            let leaves = paths(state);
            self.paths = if leaves.iter().all(Option::is_none) {
                None
            } else {
                let mut path = BudgetVec::filled(page, self.document.len(), 0u8)?;
                for (mut at, bit) in leaves.into_iter().zip([HOVER, ACTIVE, WITHIN]) {
                    while let Some(id) = at {
                        *path.get_mut(id.index()).ok_or(BudgetError::Limit)? |= bit;
                        at = self.document.node(id).and_then(|n| n.parent());
                    }
                }
                Some(BudgetShared::new(page, path)?)
            };
        }
        self.interaction = state;
        Ok(())
    }

    pub(crate) fn disclosures(&self) -> bool {
        self.tables.disclosures
    }

    /// Inherited HTML dir. Auto leaves the base to the text fragment.
    pub(crate) fn rtl(&self, node: NodeId) -> Option<bool> {
        let bits = *self.tables.fieldset.get(node.index())?;
        (bits & AUTO == 0).then_some(bits & RTL != 0)
    }

    pub fn is_summary(&self, node: NodeId) -> bool {
        self.tables
            .fieldset
            .get(node.index())
            .is_some_and(|bits| bits & SUMMARY != 0)
    }

    /// Share the parsed document and its indices across a disclosure change.
    pub fn toggled(
        &self,
        summary: NodeId,
        page: &Budget,
    ) -> Result<BudgetShared<Self>, BudgetError> {
        if self.scripting {
            return Err(BudgetError::Limit);
        }
        let owner = self
            .document
            .node(summary)
            .filter(|_| self.is_summary(summary))
            .and_then(|n| n.parent())
            .ok_or(BudgetError::Limit)?;
        let mut bits = match &self.toggles {
            None => BudgetVec::filled(page, self.document.len(), 0u8)?,
            Some(old) => {
                let mut next = td_alloc::BudgetVec::with_capacity(page, old.len())?;
                next.try_extend_from_slice(old)?;
                next
            }
        };
        let flags = bits.get_mut(owner.index()).ok_or(BudgetError::Limit)?;
        *flags = (*flags ^ OPEN) | CHANGED;
        let mut next = self.without_canvases()?;
        next.toggles = Some(BudgetShared::new(page, bits)?);
        BudgetShared::new(page, next)
    }

    /// `markup` parsed under a child of `page` capped at td-html's tree
    /// ceiling, its tables charged to `page`.
    pub fn parse(markup: &str, source: Source, page: &Budget) -> Result<Self, Refusal> {
        Self::parse_with_disclosures(markup, source, page, false)
    }

    pub(crate) fn parse_with_disclosures(
        markup: &str,
        source: Source,
        page: &Budget,
        interactive: bool,
    ) -> Result<Self, Refusal> {
        let tree = page.child(MAX_TREE_BYTES.saturating_add(Budget::metadata_bytes()))?;
        let document = parse_with_budget(markup, ParseLimits::default(), &tree).map_err(
            |error| match error {
                ParseError::Allocation => Refusal::Memory,
                error => Refusal::Parse(refused(error)),
            },
        )?;
        let document = BudgetShared::new(page, document)?;
        Self::over(document, source, page, false, interactive, None, |_| None)
    }

    /// Adopt an immutable copy of the scripting-enabled HTML document. The caller
    /// charges the copy to the page's tree child, as in `parse`.
    pub fn from_snapshot(document: Document, page: &Budget) -> Result<Self, Refusal> {
        Self::from_snapshot_with_controls(document, page, |_| None)
    }

    /// Copy the live document's public input values alongside its markup.
    /// The callback reads the same generation of each attached input.
    pub fn from_snapshot_with_controls<'a>(
        document: Document,
        page: &Budget,
        mut values: impl FnMut(NodeId) -> Option<Public<'a>>,
    ) -> Result<Self, Refusal> {
        Self::over(
            BudgetShared::new(page, document)?,
            Source::Markup,
            page,
            true,
            true,
            None,
            |id| values(id).map(|v| (v, false)),
        )
    }

    /// Also preserve whether the last text assignment was a user edit.
    /// `base` is the base as the page's session judged it, none without a
    /// `base` element.
    pub fn from_snapshot_with_edits<'a>(
        document: Document,
        page: &Budget,
        base: Option<BudgetShared<Url>>,
        values: impl FnMut(NodeId) -> Option<(Public<'a>, bool)>,
    ) -> Result<Self, Refusal> {
        Self::over(
            BudgetShared::new(page, document)?,
            Source::Markup,
            page,
            true,
            true,
            Some(base),
            values,
        )
    }

    fn over<'a>(
        document: BudgetShared<Document>,
        source: Source,
        page: &Budget,
        scripting: bool,
        interactive: bool,
        judged: Option<Option<BudgetShared<Url>>>,
        mut values: impl FnMut(NodeId) -> Option<(Public<'a>, bool)>,
    ) -> Result<Self, Refusal> {
        let count = document.len();
        let mut rank = BudgetVec::filled(page, count, NONE)?;
        let mut link = BudgetVec::filled(page, count, None)?;
        let mut disclosures = false;
        let mut fieldset = BudgetVec::filled(page, count, 0u8)?;
        let mut sheets = BudgetVec::new(page)?;
        let mut joined = BudgetVec::new(page)?;
        let mut pictures = BudgetVec::new(page)?;
        let mut variable_drawings = BudgetVec::new(page)?;
        let mut variable_candidate = None;
        let mut past = Past::default();
        let mut base = document.projected_base().flatten();
        let mut title = None;
        // The preferred style sheet set's name: the first titled sheet's
        // (CSSOM, "create a CSS style sheet").
        let mut preferred: Option<&str> = None;
        let mut at = Some(document.root());
        let mut order = 0u32;
        let mut walk = SourceWalk::new(&document);
        // The last node of the foreign subtree the walk is in, if it is:
        // an element outside one that is not HTML starts one, and is an
        // inline drawing when it is an SVG `svg`.
        let mut foreign: Option<NodeId> = None;
        // The last node of the outermost `datalist` the walk is in.
        let mut datalist: Option<NodeId> = None;
        let mut named = BudgetVec::new(page)?;
        let mut public = BudgetVec::new(page)?;
        while let Some(id) = at {
            if let Some(slot) = rank.get_mut(id.index()) {
                *slot = order;
            }
            order = order.saturating_add(1);
            let node = document.node(id);
            let inherited = node
                .and_then(|node| node.parent())
                .and_then(|parent| link.get(parent.index()).copied())
                .flatten();
            let mut own = inherited;
            let mut direction = node
                .and_then(|node| node.parent())
                .and_then(|parent| fieldset.get(parent.index()))
                .map_or(0, |bits| bits & (RTL | AUTO));
            // Nothing inside a foreign subtree is the page's: an `img`,
            // sheet, `base` or `title` in a `foreignObject`, `title` or
            // `desc` is a drawing's content, never fetched nor applied.
            let element = node
                .and_then(|node| node.element())
                .filter(|_| foreign.is_none());
            if let Some(element) = element.filter(|e| e.namespace == Namespace::Html) {
                let name = element.name.as_str();
                direction = match element.attribute("dir") {
                    Some(s) if s.eq_ignore_ascii_case("rtl") => RTL,
                    Some(s) if s.eq_ignore_ascii_case("ltr") => 0,
                    Some(s) if s.eq_ignore_ascii_case("auto") => AUTO,
                    _ if name == "bdi" => AUTO,
                    _ => direction,
                };
                let href = element.attribute("href");
                let shadow = document.in_shadow_tree(id);
                if !shadow && NAMING.contains(&name) && element.attribute("form").is_some() {
                    named.try_push(Named {
                        rank: order.saturating_sub(1),
                        node: id,
                        owner: None,
                        barred: datalist.is_some(),
                    })?;
                }
                if name == "datalist" && datalist.is_none() {
                    datalist = Some(last_within(&document, id));
                }
                match name {
                    "details" if interactive => {
                        if let Some((summary, _)) = document.children(id).find(|(child, _)| {
                            html_element(&document, *child).is_some_and(|e| e.name == "summary")
                        }) {
                            disclosures = true;
                            if let Some(bits) = fieldset.get_mut(id.index()) {
                                *bits |= DISCLOSURE
                                    | (u8::from(element.attribute("open").is_some()) * OPEN);
                            }
                            if let Some(bits) = fieldset.get_mut(summary.index()) {
                                *bits |= SUMMARY;
                            }
                        }
                    }
                    "input" if scripting => {
                        if let Some(value) = Display::copy(element, page, || values(id))? {
                            public.try_push((order.saturating_sub(1), id, value))?;
                        }
                    }
                    "a" | "area" if href.is_some() => own = Some(id),
                    "base"
                        if document.projected_base().is_none()
                            && href.is_some()
                            && base.is_none() =>
                    {
                        base = Some(id)
                    }
                    "title" if !shadow && title.is_none() => title = Some(id),
                    "style" if !shadow && css(element) && in_set(element, &mut preferred) => {
                        sheets.try_push(id)?;
                        let mut parts = document.children(id).filter_map(|(_, child)| child.text());
                        if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
                            let mut text = BudgetString::copy(page, a)?;
                            text.try_push_str(b)?;
                            for part in parts {
                                text.try_push_str(part)?;
                            }
                            joined.try_push((order.saturating_sub(1), text))?;
                        }
                    }
                    "link" if !shadow && linked(element) && in_set(element, &mut preferred) => {
                        sheets.try_push(id)?
                    }
                    "img" if picture(&mut walk, id, element) => {
                        let beyond = match own {
                            Some(_) => &mut past.linked,
                            None => &mut past.images,
                        };
                        listed(&mut pictures, beyond, id)?;
                    }
                    _ => {}
                }
            } else if let Some(element) = element {
                if element.namespace == Namespace::Svg && element.name.as_str() == "svg" {
                    listed(&mut pictures, &mut past.drawings, id)?;
                    variable_candidate = Some(order.saturating_sub(1));
                }
                foreign = Some(last_within(&document, id));
            }
            if let Some(rank) = variable_candidate {
                if node.and_then(|n| n.element()).is_some_and(|element| {
                    // A sheet's text can span nodes. Escapes can spell var.
                    element.name.as_str().eq_ignore_ascii_case("style")
                        || element.attributes.iter().any(|attribute| {
                            if !matches!(
                                attribute.name.as_str(),
                                "style" | "fill" | "stroke" | "stop-color" | "color" | "font-size"
                            ) {
                                return false;
                            }
                            td_css::variables::may_reference(attribute.value.as_str())
                        })
                }) {
                    variable_drawings.try_push(rank)?;
                    variable_candidate = None;
                }
            }
            if foreign == Some(id) {
                variable_candidate = None;
                foreign = None;
            }
            if datalist == Some(id) {
                datalist = None;
            }
            if let Some(parent) = node.and_then(|node| node.parent()) {
                let off = fieldset_disabled(&document, &mut fieldset, parent, id);
                if let Some(slot) = fieldset.get_mut(id.index()) {
                    *slot |= u8::from(off) * OFF;
                }
            }
            let disabling = html_element(&document, id)
                .is_some_and(|e| e.name == "fieldset" && e.attribute("disabled").is_some());
            if let Some(slot) = fieldset.get_mut(id.index()) {
                *slot |= direction | (u8::from(disabling) * DISABLING);
            }
            if let Some(slot) = link.get_mut(id.index()) {
                *slot = own;
            }
            at = next(&document, id, false);
        }
        let mut text = BudgetString::new(page)?;
        if let Some(id) = title {
            collapsed(&document, id, &mut text)?;
        }
        if !named.is_empty() {
            resolve_owners(&document, &mut named, page)?;
        }
        let tables = Tables {
            disclosures,
            source,
            rank,
            link,
            fieldset,
            sheets,
            joined,
            pictures,
            variable_drawings,
            past,
            base,
            judged,
            title: text,
            named,
        };
        Ok(Self {
            document,
            scripting,
            tables: BudgetShared::new(page, tables)?,
            toggles: None,
            interaction: Interaction::default(),
            paths: None,
            flipped: None,
            public: if public.is_empty() {
                None
            } else {
                Some(BudgetShared::new(page, public)?)
            },
            canvases: None,
        })
    }

    pub(crate) fn without_canvases(&self) -> Result<Self, BudgetError> {
        Ok(Self {
            document: self.shared()?,
            scripting: self.scripting,
            tables: self.tables.try_clone()?,
            interaction: self.interaction,
            flipped: self
                .flipped
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()?,
            paths: self
                .paths
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()?,
            toggles: self
                .toggles
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()?,
            public: self
                .public
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()?,
            canvases: None,
        })
    }

    pub(crate) fn has_public_inputs(&self) -> bool {
        self.public.is_some()
    }

    /// Only values changed. A missing or differently typed projection
    /// refuses this update so the caller can take a complete snapshot.
    pub(crate) fn refresh_controls<'a>(
        &self,
        page: &Budget,
        mut read: impl FnMut(NodeId) -> Option<(Public<'a>, bool)>,
    ) -> Result<Self, BudgetError> {
        let old = self.public.as_deref().ok_or(BudgetError::Limit)?;
        let mut public = td_alloc::BudgetVec::with_capacity(page, old.len())?;
        for &(rank, id, _) in old.iter() {
            let element = html_element(self.document(), id).ok_or(BudgetError::Limit)?;
            let value = Display::copy(element, page, || read(id))?.ok_or(BudgetError::Limit)?;
            public.try_push((rank, id, value))?;
        }
        Ok(Self {
            document: self.shared()?,
            scripting: self.scripting,
            tables: self.tables.try_clone()?,
            interaction: self.interaction,
            flipped: self
                .flipped
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()?,
            paths: self
                .paths
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()?,
            toggles: self
                .toggles
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()?,
            public: Some(BudgetShared::new(page, public)?),
            canvases: self
                .canvases
                .as_ref()
                .map(BudgetShared::try_clone)
                .transpose()?,
        })
    }

    fn display(&self, id: NodeId) -> Option<&Display> {
        let rank = self.rank(id);
        let inputs = self.public.as_ref()?;
        let at = inputs.binary_search_by_key(&rank, |(r, _, _)| *r).ok()?;
        Some(&inputs.get(at)?.2)
    }
    /// Whether the projected public text was last edited by the user.
    pub fn edited_text(&self, id: NodeId) -> bool {
        matches!(self.display(id), Some(Display::Text(_, true)))
    }
    /// The projected input value, if supplied for this connected node.
    pub fn public(&self, id: NodeId) -> Option<Public<'_>> {
        Some(match self.display(id)? {
            Display::Text(s, _) => Public::Text(s.as_str()),
            Display::Checkbox(b) => Public::Checkbox(*b),
        })
    }

    /// The control as displayed before local edits. For the markup's
    /// defaults, including form submission, use `controls::control`.
    pub fn control(&self, id: NodeId) -> Option<Control<'_>> {
        let mut control = controls::control(self.document(), id)?;
        match (&mut control, self.public(id)) {
            (Control::Field { value, .. }, Some(Public::Text(s))) => *value = s,
            (Control::Check { checked, .. }, Some(Public::Checkbox(b))) => *checked = b,
            _ => {}
        }
        Some(control)
    }

    pub fn document(&self) -> &Document {
        &self.document
    }

    /// A handle on the document for a styled document to hold.
    pub fn shared(&self) -> Result<BudgetShared<Document>, BudgetError> {
        self.document.try_clone()
    }

    pub fn source(&self) -> Source {
        self.tables.source
    }

    /// `id`'s place in tree order; `NONE` outside the tree.
    pub fn rank(&self, id: NodeId) -> u32 {
        if self.document.node(id).is_none() {
            return NONE;
        }
        self.tables.rank.get(id.index()).copied().unwrap_or(NONE)
    }

    /// The last node of `id`'s subtree in tree order, `id` itself for a
    /// leaf: an inline-block's places end past its places (text.rs).
    pub fn last_within(&self, id: NodeId) -> NodeId {
        last_within(&self.document, id)
    }

    /// The link `id` lies in, itself included.
    pub fn link(&self, id: NodeId) -> Option<NodeId> {
        self.document.node(id)?;
        self.tables.link.get(id.index()).copied().flatten()
    }

    /// The form control `id`'s `form` attribute places it in, if it has
    /// one: `Some(None)` when that names no form.
    pub fn named_owner(&self, id: NodeId) -> Option<Option<NodeId>> {
        if self.document.in_shadow_tree(id) {
            return Some(None);
        }
        let rank = self.rank(id);
        let at = self
            .tables
            .named
            .binary_search_by_key(&rank, |n| n.rank)
            .ok()?;
        self.tables.named.get(at).map(|n| n.owner)
    }

    /// The form controls with a `form` attribute, in tree order.
    pub fn named(&self) -> &[Named] {
        &self.tables.named
    }

    /// Whether a disabled `fieldset` above `id` disables it: `id` lies
    /// outside that fieldset's first `legend` child.
    pub fn fieldset_disabled(&self, id: NodeId) -> bool {
        self.document.node(id).is_some()
            && self
                .tables
                .fieldset
                .get(id.index())
                .is_some_and(|&bits| bits & OFF != 0)
    }

    /// A link's `href`, as written; none for any other element, a form
    /// control with an `href` among them.
    pub fn href(&self, link: NodeId) -> Option<&str> {
        if self.link(link) != Some(link) {
            return None;
        }
        html_element(&self.document, link)?.attribute("href")
    }

    /// An element's `alt` text: an image's or an area's.
    pub fn alt(&self, id: NodeId) -> Option<&str> {
        html_element(&self.document, id)?.attribute("alt")
    }

    /// What the page's references are joined to, `page` its address.
    /// Keep `scratch` alive as long as the returned base.
    pub fn base<'a>(
        &'a self,
        page: &'a Url,
        scratch: &mut td_alloc::Scratch,
    ) -> Result<Cow<'a, Url>, BudgetError> {
        if let Some(judged) = &self.tables.judged {
            return Ok(Cow::Borrowed(judged.as_deref().unwrap_or(page)));
        }
        let Some(href) = self.written_base() else {
            return Ok(Cow::Borrowed(page));
        };
        match td_url::BROWSER.base(page, href, |size| {
            scratch.buffer(size, td_alloc::string_with_capacity_in)
        }) {
            Ok(base) => Ok(Cow::Owned(base)),
            Err(td_url::AddressError::Storage) => Err(BudgetError::Limit),
            Err(_) => Ok(Cow::Borrowed(page)),
        }
    }

    /// The base of a document that has no address, as a message has none:
    /// its `base` element's, if that is an absolute URL.
    pub fn absolute_base(&self) -> Option<Url> {
        Url::parse(self.written_base()?.trim_matches(|c: char| c <= ' ')).ok()
    }

    /// Whether both join a reference to the same base. What was loaded
    /// under one stays under the other, whatever the page's address is by
    /// then. Two trees that nothing judged are taken to be at one address.
    pub fn same_base(&self, other: &Self) -> bool {
        match (&self.tables.judged, &other.tables.judged) {
            (Some(a), Some(b)) => a.as_deref() == b.as_deref(),
            (None, None) => self.written_base() == other.written_base(),
            _ => false,
        }
    }

    /// The first `base` element's `href`, for a tree that nothing judged.
    fn written_base(&self) -> Option<&str> {
        html_element(&self.document, self.tables.base?)?.attribute("href")
    }

    /// The first `title` element's text, its spaces collapsed.
    pub fn title(&self) -> &str {
        self.tables.title.as_str()
    }

    pub(crate) fn sheet_memory(&self) -> &Budget {
        self.tables.sheets.budget()
    }

    /// The `style` elements whose type is CSS's and the style sheet
    /// `link`s, in tree order.
    pub fn sheets(&self) -> &[NodeId] {
        self.tables.sheets.as_slice()
    }

    /// The `img` elements that name a picture to fetch (a `src`, a
    /// `srcset`, or a `source` of its `picture` with one), and the inline
    /// drawings (`drawing`), in tree order, at most `MAX_PICTURES`.
    pub fn pictures(&self) -> &[NodeId] {
        let all = self.all_pictures();
        all.get(..crate::inline::MAX_PICTURES).unwrap_or(all)
    }

    /// The entire list, for a reader that can release distant pixels.
    pub fn all_pictures(&self) -> &[NodeId] {
        self.tables.pictures.as_slice()
    }

    pub(crate) fn drawing_uses_variables(&self, id: NodeId) -> bool {
        self.tables
            .variable_drawings
            .as_slice()
            .binary_search(&self.rank(id))
            .is_ok()
    }

    // Compare disjoint drawing subtrees once, iteratively. Node
    // equality includes all links, attributes and character data.
    fn same_drawing(&self, other: &Self, root: NodeId) -> bool {
        let mut at = root;
        loop {
            let Some(node) = self.document.node(at) else {
                return false;
            };
            let Some(peer) = other.document.node(at) else {
                return false;
            };
            // A root's outside links do not enter its markup.
            if at == root {
                if node.kind() != peer.kind()
                    || node.first_child() != peer.first_child()
                    || node.last_child() != peer.last_child()
                {
                    return false;
                }
            } else if peer != node {
                return false;
            }
            if let Some(child) = node.first_child() {
                at = child;
                continue;
            }
            loop {
                if at == root {
                    return true;
                }
                let Some(node) = self.document.node(at) else {
                    return false;
                };
                if let Some(next) = node.next_sibling() {
                    at = next;
                    break;
                }
                let Some(parent) = node.parent() else {
                    return false;
                };
                at = parent;
            }
        }
    }

    /// For a member of this tree's `all_pictures`, the walk that listed
    /// it has already excluded nested and inert SVG.
    pub fn listed_drawing(&self, id: NodeId) -> bool {
        self.document
            .node(id)
            .and_then(|node| node.element())
            .is_some_and(|element| element.namespace == Namespace::Svg)
    }

    /// Compare drawing contents and source identities. Candidates
    /// borrow spans of their original holders.
    pub fn same_images(&self, other: &Self) -> bool {
        if !self.same_base(other)
            || self.past() != other.past()
            || self.all_pictures() != other.all_pictures()
        {
            return false;
        }
        let mut grouped = false;
        for &id in self.all_pictures() {
            let drawing = self.listed_drawing(id);
            if drawing != other.listed_drawing(id) {
                return false;
            }
            if drawing {
                if !self.same_drawing(other, id) {
                    return false;
                }
            } else {
                let parent = picture_of(&self.document, id);
                if parent != picture_of(&other.document, id) || !self.same_img(other, id) {
                    return false;
                }
                grouped |= parent.is_some();
            }
        }
        // Visit direct children per picture so even interleaved nested
        // pictures never restart their parent's source walk.
        !grouped
            || self.document.nodes().all(|(id, node)| {
                !node
                    .element()
                    .is_some_and(|e| e.namespace == Namespace::Html && e.name.as_str() == "picture")
                    || self.rank(id) == NONE
                    || self.same_picture(other, id)
            })
    }

    fn picture_imgs(&self, parent: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.document.children(parent).filter_map(|(id, node)| {
            node.element()
                .is_some_and(|e| e.namespace == Namespace::Html && e.name.as_str() == "img")
                .then_some(id)
        })
    }

    fn same_picture(&self, other: &Self, parent: NodeId) -> bool {
        let mut imgs = self.picture_imgs(parent).peekable();
        let Some(&first) = imgs.peek() else {
            return true;
        };
        let mut peers = other.picture_imgs(parent);
        let mut before = PictureSources::new(&self.document, first);
        let mut after = PictureSources::new(&other.document, first);
        for img in imgs {
            if peers.next() != Some(img)
                || !self.same_preceding(other, img, &mut before, &mut after)
            {
                return false;
            }
        }
        peers.next().is_none()
    }

    fn same_holder(&self, other: &Self, id: NodeId) -> bool {
        ["srcset", "sizes", "media", "type"]
            .iter()
            .all(|name| self.attribute(id, name) == other.attribute(id, name))
    }

    fn same_img(&self, other: &Self, id: NodeId) -> bool {
        self.src(id) == other.src(id) && self.same_holder(other, id)
    }

    fn same_preceding(
        &self,
        other: &Self,
        id: NodeId,
        before: &mut PictureSources<'_>,
        after: &mut PictureSources<'_>,
    ) -> bool {
        before.img = id;
        after.img = id;
        before.all(|source| after.next() == Some(source) && self.same_holder(other, source))
            && after.next().is_none()
    }

    /// For one HTML img listed by both trees, compare its sources
    /// without assuming the rest of the list is unchanged. The caller
    /// checks same_base once for the whole list.
    pub fn same_image_inputs(&self, other: &Self, id: NodeId) -> bool {
        self.same_img(other, id)
            && self.same_preceding(
                other,
                id,
                &mut PictureSources::new(&self.document, id),
                &mut PictureSources::new(&other.document, id),
            )
    }

    /// The `img` elements that name a picture, and inline drawings, that
    /// are past `MAX_PICTURES`, counted.
    pub fn past(&self) -> Past {
        self.tables.past
    }

    /// An `img`'s `src`, as written, its ASCII white space trimmed: never
    /// a `srcset` candidate, which td-mail does not take.
    pub fn src(&self, id: NodeId) -> Option<&str> {
        let src = html_element(&self.document, id)?.attribute("src")?;
        Some(src.trim_matches(|c: char| c.is_ascii_whitespace()))
    }

    /// An `img`'s or a `source`'s `srcset`, as written: none blank or
    /// past `MAX_SRCSET_BYTES`.
    pub fn srcset(&self, id: NodeId) -> Option<&str> {
        srcset(html_element(&self.document, id)?)
    }

    /// An `img`'s or a `source`'s `sizes`, as written.
    pub fn sizes(&self, id: NodeId) -> Option<&str> {
        html_element(&self.document, id)?.attribute("sizes")
    }

    /// An element's attribute, including a disclosure's projected `open`.
    pub fn attribute(&self, id: NodeId, name: &str) -> Option<&str> {
        #[cfg(test)]
        if name == "srcset" {
            tests::SRCSETS.with(|n| n.set(n.get() + 1));
        }
        if name == "open" {
            if let Some(open) = td_layout::StateProvider::details_open(self, id) {
                return open.then_some("");
            }
        }
        html_element(&self.document, id)?.attribute(name)
    }

    /// Count the prefix whose shared source attributes fit a consumer's
    /// byte allowance. A source may be read anew for each following img,
    /// both when selecting and when comparing individual requests.
    pub fn picture_source_prefix(&self, mut bytes: usize) -> usize {
        let mut walk = self.source_walk();
        let mut shared = 0usize;
        for (at, &img) in self.all_pictures().iter().enumerate() {
            let Some(parent) = picture_of(&self.document, img) else {
                continue;
            };
            if self.listed_drawing(img) {
                continue;
            }
            if walk.picture != Some(parent) {
                shared = 0;
            }
            // A never-passing test consumes just the newly preceding
            // sources, retaining their total for subsequent siblings.
            let _ = walk.first(img, |&source| {
                for key in ["srcset", "sizes", "media", "type"] {
                    shared = shared.saturating_add(self.attribute(source, key).map_or(0, str::len));
                }
                false
            });
            let Some(left) = bytes.checked_sub(shared) else {
                return at;
            };
            bytes = left;
        }
        self.all_pictures().len()
    }

    /// A walk of the `picture`s' `source`s for `img`s asked in tree order
    /// (`SourceWalk`).
    pub fn source_walk(&self) -> SourceWalk<'_> {
        SourceWalk::new(&self.document)
    }

    /// The URL a chosen candidate names, as written: in an `img`'s `src`
    /// or `srcset`, or a `source`'s `srcset`.
    pub fn candidate(&self, chosen: crate::sources::Chosen) -> Option<&str> {
        match chosen.attribute {
            crate::sources::Attribute::Src => self.src(chosen.holder),
            crate::sources::Attribute::Srcset => {
                let (start, end) = chosen.span;
                let srcset = self.srcset(chosen.holder)?;
                srcset.get(usize::try_from(start).ok()?..usize::try_from(end).ok()?)
            }
        }
    }

    /// A `style` element's text, or a `link`'s `href`, with its `media`.
    pub fn sheet(&self, id: NodeId) -> Option<Sheet<'_>> {
        let element = html_element(&self.document, id)?;
        let media = element.attribute("media");
        if element.name.as_str() == "link" {
            let href = element.attribute("href")?;
            return Some(Sheet::Linked { href, media });
        }
        if !self.tables.joined.is_empty() {
            if let Ok(i) = self
                .tables
                .joined
                .binary_search_by_key(&self.rank(id), |v| v.0)
            {
                let text = self.tables.joined.get(i)?.1.as_str();
                return Some(Sheet::Inline { text, media });
            }
        }
        let text = self
            .document
            .children(id)
            .find_map(|(_, child)| child.text())
            .unwrap_or("");
        Some(Sheet::Inline { text, media })
    }

    /// The element a URL's fragment names: the first whose `id` it is,
    /// else the first `a` whose `name` it is. An inline drawing is one
    /// by its root's `id`; nothing inside it is, a `foreignObject`'s HTML
    /// having no box, nor in any subtree that is not HTML.
    pub fn target(&self, fragment: &str) -> Option<NodeId> {
        if fragment.is_empty() {
            return None;
        }
        let mut named = None;
        let mut at = Some(self.document.root());
        while let Some(id) = at {
            let element = self.document.node(id).and_then(|node| node.element());
            let foreign = element.is_some_and(|e| e.namespace != Namespace::Html);
            if let Some(element) = element {
                let drawing = element.namespace == Namespace::Svg && element.name.as_str() == "svg";
                if (!foreign || drawing) && element.attribute("id") == Some(fragment) {
                    return Some(id);
                }
                if named.is_none()
                    && !foreign
                    && element.name.as_str() == "a"
                    && element.attribute("name") == Some(fragment)
                {
                    named = Some(id);
                }
            }
            at = next(&self.document, id, foreign);
        }
        named
    }

    /// The node after `id` in tree order, its subtree included unless
    /// `skip` is set.
    pub fn next(&self, id: NodeId, skip: bool) -> Option<NodeId> {
        next(&self.document, id, skip)
    }

    /// Whether `id` is an inline drawing: an SVG `svg` whose ancestors
    /// are all HTML elements up to the document, not one inside another
    /// drawing, a `foreignObject` or a template's contents.
    pub fn drawing(&self, id: NodeId) -> bool {
        let document = &*self.document;
        let svg = document
            .node(id)
            .and_then(|node| node.element())
            .is_some_and(|e| e.namespace == Namespace::Svg && e.name.as_str() == "svg");
        if !svg {
            return false;
        }
        let mut at = document.node(id).and_then(|node| node.parent());
        while let Some(here) = at {
            #[cfg(test)]
            tests::ANCESTORS.with(|n| n.set(n.get() + 1));
            let Some(node) = document.node(here) else {
                return false;
            };
            match node.kind() {
                NodeKind::Document => return true,
                NodeKind::Element(e) if e.namespace == Namespace::Html => {}
                _ => return false,
            }
            at = node.parent();
        }
        false
    }

    /// Drawing `id` appended to `out` as markup td-svg reads back as the
    /// same tree: its SVG elements with their names as stored, each
    /// attribute with its prefix, values and text escaped, comments and
    /// non-SVG content left out except a script-added HTML style's
    /// direct text and attributes outside integration points.
    /// Each node visited counts a byte against
    /// `most` beside the bytes written, so a subtree that writes little
    /// is bounded too. Refused, `out` is cut back to what it held.
    pub fn svg_markup(
        &self,
        id: NodeId,
        out: &mut BudgetString,
        most: usize,
    ) -> Result<(), MarkupRefused> {
        if !self.drawing(id) {
            return Err(MarkupRefused::NotDrawing);
        }
        let start = out.len();
        let written = write_drawing(&self.document, id, out, most);
        if written.is_err() {
            out.truncate(start);
        }
        written
    }
}

/// Why `Tree::svg_markup` wrote no drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkupRefused {
    /// Not a drawing (`Tree::drawing`).
    NotDrawing,
    /// Past the bytes, and nodes visited, the caller gave.
    Past,
    /// The caller's budget had not the room.
    Memory,
}

impl From<BudgetError> for MarkupRefused {
    fn from(_: BudgetError) -> Self {
        Self::Memory
    }
}

/// The writer `Tree::svg_markup` appends to `out` with, from `start`.
struct Writer<'o> {
    out: &'o mut BudgetString,
    start: usize,
    visited: usize,
    most: usize,
}

impl Writer<'_> {
    fn room(&self, more: usize) -> Result<(), MarkupRefused> {
        let spent = self
            .out
            .len()
            .saturating_sub(self.start)
            .saturating_add(self.visited)
            .saturating_add(more);
        if spent > self.most {
            return Err(MarkupRefused::Past);
        }
        Ok(())
    }

    fn visit(&mut self) -> Result<(), MarkupRefused> {
        self.room(1)?;
        self.visited += 1;
        Ok(())
    }

    fn put(&mut self, text: &str) -> Result<(), MarkupRefused> {
        self.room(text.len())?;
        self.out.try_push_str(text)?;
        Ok(())
    }

    /// `text` with `&`, `<` and a carriage return escaped, and `"` in a
    /// value: what td-html would read otherwise, a carriage return as a
    /// line feed. A `>` reads as itself in both.
    fn escaped(&mut self, text: &str, value: bool) -> Result<(), MarkupRefused> {
        let mut from = 0;
        for (at, c) in text.char_indices() {
            let entity = match c {
                '&' => "&amp;",
                '<' => "&lt;",
                '\r' => "&#13;",
                '\u{22}' if value => "&quot;",
                _ => continue,
            };
            self.put(text.get(from..at).unwrap_or(""))?;
            self.put(entity)?;
            from = at + c.len_utf8();
        }
        self.put(text.get(from..).unwrap_or(""))
    }

    fn open(
        &mut self,
        element: &td_html::document::Element,
        empty: bool,
    ) -> Result<(), MarkupRefused> {
        self.put("<")?;
        self.put(element.name.as_str())?;
        for attribute in element.attributes.iter() {
            self.put(" ")?;
            if let Some(prefix) = attribute.prefix {
                self.put(prefix.as_str())?;
                self.put(":")?;
            }
            self.put(attribute.name.as_str())?;
            self.put("=\"")?;
            self.escaped(attribute.value.as_str(), true)?;
            self.put("\"")?;
        }
        self.put(if empty { "/>" } else { ">" })
    }

    fn close(&mut self, element: &td_html::document::Element) -> Result<(), MarkupRefused> {
        self.put("</")?;
        self.put(element.name.as_str())?;
        self.put(">")
    }
}

fn write_drawing(
    document: &Document,
    root: NodeId,
    out: &mut BudgetString,
    most: usize,
) -> Result<(), MarkupRefused> {
    let mut writer = Writer {
        start: out.len(),
        out,
        visited: 0,
        most,
    };
    // Each node is entered once, its children walked, and left once:
    // no recursion, however deep the drawing.
    let mut at = Some(root);
    while let Some(id) = at {
        writer.visit()?;
        let node = document.node(id).ok_or(MarkupRefused::NotDrawing)?;
        // Only an SVG element's children are walked, but for a
        // `foreignObject`'s, of which td-svg draws nothing.
        let child = match node.kind() {
            NodeKind::Element(e)
                if td_html::document::svg_tag_round_trips(e)
                    && !node
                        .parent()
                        .and_then(|p| document.node(p)?.element())
                        .is_some_and(|parent| {
                            parent.namespace == Namespace::Svg
                                && matches!(parent.name.as_str(), "title" | "desc")
                        }) =>
            {
                let child = node
                    .first_child()
                    .filter(|_| e.name.as_str() != "foreignObject");
                writer.open(e, child.is_none())?;
                child
            }
            // A script can insert an HTML style into the SVG tree. Keep
            // its direct text in this closed drawing, never a page sheet.
            NodeKind::Element(e)
                if e.namespace == Namespace::Html
                    && e.name.as_str() == "style"
                    && node
                        .parent()
                        .and_then(|p| document.node(p)?.element())
                        .is_some_and(|parent| {
                            parent.namespace == Namespace::Svg
                                && !matches!(
                                    parent.name.as_str(),
                                    "title" | "desc" | "foreignObject"
                                )
                        }) =>
            {
                writer.open(e, false)?;
                for (_, child) in document.children(id) {
                    writer.visit()?;
                    if let Some(text) = child.text() {
                        writer.escaped(text, false)?;
                    }
                }
                writer.close(e)?;
                None
            }
            NodeKind::Text(text) => {
                writer.escaped(text.as_str(), false)?;
                None
            }
            _ => None,
        };
        if let Some(child) = child {
            at = Some(child);
            continue;
        }
        // Left: its own siblings next, else each parent closed as its
        // last child is left, up to the drawing's own close.
        let mut here = id;
        at = None;
        while here != root {
            let Some(node) = document.node(here) else {
                return Err(MarkupRefused::NotDrawing);
            };
            if let Some(sibling) = node.next_sibling() {
                at = Some(sibling);
                break;
            }
            let Some(parent) = node.parent() else {
                return Err(MarkupRefused::NotDrawing);
            };
            if let Some(NodeKind::Element(e)) = document.node(parent).map(|n| n.kind()) {
                writer.close(e)?;
            }
            here = parent;
        }
    }
    Ok(())
}

/// `id` listed in `pictures`, also counted in `past` beyond
/// `MAX_PICTURES`.
fn listed(
    pictures: &mut BudgetVec<NodeId>,
    past: &mut usize,
    id: NodeId,
) -> Result<(), BudgetError> {
    if pictures.len() >= crate::inline::MAX_PICTURES {
        *past = past.saturating_add(1);
    }
    pictures.try_push(id)
}

/// The last node of `id`'s subtree in tree order, `id` itself for a leaf.
fn last_within(document: &Document, id: NodeId) -> NodeId {
    let mut last = id;
    while let Some(child) = document.node(last).and_then(|n| n.last_child()) {
        last = child;
    }
    last
}

/// `id`'s text, each run of white space one space, none at either end,
/// at most `MAX_TITLE` characters.
fn collapsed(document: &Document, id: NodeId, out: &mut BudgetString) -> Result<(), BudgetError> {
    let mut count = 0usize;
    let mut space = false;
    for (_, child) in document.children(id) {
        let Some(text) = child.text() else {
            continue;
        };
        for c in text.chars() {
            if c.is_whitespace() {
                space = count > 0;
                continue;
            }
            if c.is_control() {
                continue;
            }
            if count >= MAX_TITLE {
                return Ok(());
            }
            if space {
                if count + 1 >= MAX_TITLE {
                    return Ok(());
                }
                out.try_push(' ')?;
                count += 1;
                space = false;
            }
            out.try_push(c)?;
            count += 1;
        }
    }
    Ok(())
}

/// What td-html makes of a scalar of a text page: a control but the tab
/// and the newline dropped, CR LF and a lone CR made LF.
fn kept(c: char) -> bool {
    !c.is_control() || c == '\t' || c == '\n'
}

/// `text` as a text page's text node holds it, at most `most` bytes, on
/// a scalar boundary.
pub fn text_node(text: &str, most: usize, memory: &Budget) -> Result<BudgetString, BudgetError> {
    let mut out = td_alloc::BudgetString::with_capacity(memory, text.len().min(most))?;
    let mut scalars = text.chars().peekable();
    while let Some(c) = scalars.next() {
        let c = if c == '\r' {
            if scalars.peek() == Some(&'\n') {
                continue;
            }
            '\n'
        } else {
            c
        };
        if !kept(c) {
            continue;
        }
        if out.len().saturating_add(c.len_utf8()) > most {
            break;
        }
        out.try_push(c)?;
    }
    Ok(out)
}

/// A text page's markup: the prefix, then `text` as its node holds it,
/// the two within `most` bytes. Returns the markup and where the text
/// starts in it.
pub fn text_markup(text: &str, most: usize, memory: &Budget) -> Result<BudgetString, BudgetError> {
    let room = most.saturating_sub(TEXT_PREFIX.len());
    let node = text_node(text, room, memory)?;
    let mut out = td_alloc::BudgetString::with_capacity(memory, TEXT_PREFIX.len() + node.len())?;
    out.try_push_str(TEXT_PREFIX)?;
    out.try_push_str(node.as_str())?;
    Ok(out)
}

/// A page td-web writes, its text escaped: each paragraph of `text`,
/// parted by a blank line, a `p`, its lines parted by `br`; at most
/// `MAX_OWN_TEXT` bytes of it.
pub fn own_markup(text: &str, memory: &Budget) -> Result<BudgetString, BudgetError> {
    let text = text
        .get(..text.floor_char_boundary(MAX_OWN_TEXT))
        .unwrap_or("");
    let mut out = td_alloc::BudgetString::with_capacity(memory, 64 + text.len() * 2)?;
    out.try_push_str("<!doctype html><body><p>")?;
    let mut newlines = 0usize;
    for c in text.chars() {
        if c == '\n' {
            newlines += 1;
            continue;
        }
        match newlines {
            0 => {}
            1 => out.try_push_str("<br>")?,
            _ => out.try_push_str("</p><p>")?,
        }
        newlines = 0;
        match c {
            '&' => out.try_push_str("&amp;")?,
            '<' => out.try_push_str("&lt;")?,
            '>' => out.try_push_str("&gt;")?,
            c if c.is_control() && c != '\t' => {}
            c => out.try_push(c)?,
        }
    }
    out.try_push_str("</p>")?;
    Ok(out)
}

/// Whether `id` is a text node. For tests.
pub fn is_text(document: &Document, id: NodeId) -> bool {
    use td_html::document::NodeKind;
    matches!(
        document.node(id).map(|node| node.kind()),
        Some(NodeKind::Text(_))
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        pub(crate) static SRCSETS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
        /// The ancestors `Tree::drawing` has walked on this thread.
        pub(crate) static ANCESTORS: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
    }

    #[test]
    fn native_disclosures_project_open_without_mutating_the_document() {
        let page = Budget::new(4 << 20).unwrap();
        let tree = Tree::parse_with_disclosures(
            "<details id=d open=old><summary id=s>show</summary></details>",
            Source::Markup,
            &page,
            true,
        )
        .unwrap();
        let d = by_id(&tree, "d");
        let s = by_id(&tree, "s");
        assert_eq!(tree.attribute(d, "open"), Some("old"));
        assert!(tree.toggled(s, &Budget::new(64).unwrap()).is_err());
        let closed = tree.toggled(s, &page).unwrap();
        assert_eq!(closed.attribute(d, "open"), None);
        assert_eq!(
            closed.toggled(s, &page).unwrap().attribute(d, "open"),
            Some("")
        );
        assert_eq!(tree.attribute(d, "open"), Some("old"));
    }

    fn tree(markup: &str) -> Tree {
        let page = Budget::new(64 << 20).unwrap();
        Tree::parse(markup, Source::Markup, &page).unwrap()
    }

    fn named(tree: &Tree, id: NodeId) -> &str {
        tree.document()
            .node(id)
            .and_then(|node| node.element())
            .map_or("#text", |element| element.name.as_str())
    }

    #[test]
    fn projection_keeps_base_and_form_associations_in_the_light_tree() {
        use td_html::document::mutable::{Fuel, MutableDocument};
        let memory = Budget::new(8 << 20).unwrap();
        let doc=td_html::document::parse("<form id=f><div id=h><base id=real href=/real/></div><input id=outside></form><section id=source><input id=a><button id=b form=f>send</button><base href=/fake/></section>").unwrap();
        let id = |key: &str| {
            doc.nodes()
                .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some(key))
                .unwrap()
                .0
        };
        let (form, host, base, source, a, b, outside) = (
            id("f"),
            id("h"),
            id("real"),
            id("source"),
            id("a"),
            id("b"),
            id("outside"),
        );
        let mut tree = MutableDocument::new(doc, Default::default()).unwrap();
        let mut fuel = Fuel::new(100000);
        let root = tree.create_hosted_fragment(host, &mut fuel).unwrap();
        tree.append_child(root, source, &mut fuel).unwrap();
        let projection = tree
            .snapshot_with_fragments(&memory, &[(host, root)], Some(base), &mut fuel)
            .unwrap();
        let page = Tree::from_snapshot(projection, &memory).unwrap();
        assert_eq!(page.written_base(), Some("/real/"));
        assert_eq!(crate::controls::form_owner(&page, a), None);
        assert_eq!(crate::controls::form_owner(&page, b), None);
        let mut controls = crate::controls::owned(&page, form);
        assert_eq!(controls.next().map(|(id, _)| id), Some(outside));
        assert!(controls.next().is_none());
    }

    #[test]
    fn refused_projections_release_their_page_charge() {
        let page = Budget::new(1 << 20).unwrap();
        let text = "x".repeat(controls::MAX_FIELD + 1);
        let mut partial = false;
        for attempts in 0.. {
            let narrow = page
                .child_with_reservation_limit(page.limit(), attempts)
                .unwrap();
            let doc = td_html::document::parse("<input><input><input type=checkbox>").unwrap();
            let mut visited = 0;
            let result = Tree::from_snapshot_with_controls(doc, &narrow, |_| {
                visited += 1;
                Some(match visited {
                    1 => Public::Text("short"),
                    2 => Public::Text(&text),
                    _ => Public::Checkbox(true),
                })
            });
            let done = match result {
                Ok(tree) => {
                    assert_eq!(tree.public.as_ref().unwrap().len(), 3);
                    drop(tree);
                    true
                }
                Err(refusal) => {
                    assert_eq!(refusal, Refusal::Memory);
                    partial |= visited > 1;
                    false
                }
            };
            assert_eq!(narrow.used(), Budget::metadata_bytes());
            if done {
                assert!(partial);
                break;
            }
        }
    }

    #[test]
    fn a_projection_skips_detached_inputs_and_rejects_stale_ids() {
        use td_html::document::mutable::{Fuel, MutableDocument};
        let page = Budget::new(16 << 20).unwrap();
        let limits = ParseLimits::default();
        let doc = parse_with_budget("<p><input><input>", limits, &page).unwrap();
        let mut inputs = doc
            .nodes()
            .filter_map(|(id, n)| n.element().filter(|e| e.name == "input").map(|_| id));
        let old = inputs.next().unwrap();
        let detached = inputs.next().unwrap();
        drop(inputs);
        let parent = doc.node(old).unwrap().parent().unwrap();
        let mut live = MutableDocument::new(doc, limits).unwrap();
        let mut fuel = Fuel::new(1 << 20);
        live.replace_children(parent, None, &mut fuel).unwrap();
        live.free(old).unwrap();
        let new = live
            .create_element("input", Namespace::Html, &mut fuel)
            .unwrap();
        assert_eq!(new.index(), old.index());
        assert_ne!(new, old);
        live.append_child(parent, new, &mut fuel).unwrap();
        let tree = Tree::from_snapshot_with_controls(live.snapshot(&page).unwrap(), &page, |id| {
            assert_eq!(id, new);
            Some(Public::Text("live"))
        })
        .unwrap();
        assert_eq!(tree.public(new), Some(Public::Text("live")));
        assert!(tree.document().node(detached).is_some());
        assert_eq!(tree.public(detached), None);
        assert_eq!(tree.public(old), None);
        assert_eq!(tree.control(old), None);
    }

    #[test]
    fn snapshots_rebuild_tables_and_reject_a_reused_slot() {
        use td_html::document::mutable::{Fuel, MutableDocument};
        let page = Budget::new(16 << 20).unwrap();
        let limits = ParseLimits::default();
        let doc = parse_with_budget(
            "<a id=a href=/x>old</a><p id=p><i id=child>child</i></p>",
            limits,
            &page,
        )
        .unwrap();
        let a = doc
            .nodes()
            .find(|(_, n)| n.element().and_then(|e| e.attribute("id")) == Some("a"))
            .unwrap()
            .0;
        let old = doc.node(a).unwrap().first_child().unwrap();
        let mut live = MutableDocument::new(doc, limits).unwrap();
        let mut fuel = Fuel::new(1 << 20);
        let before = Tree::from_snapshot(live.snapshot(&page).unwrap(), &page).unwrap();
        let p = before.target("p").unwrap();
        let child = before.target("child").unwrap();
        live.replace_children(p, None, &mut fuel).unwrap();
        live.replace_children(a, None, &mut fuel).unwrap();
        live.free(old).unwrap();
        let new = live.create_text("new", &mut fuel).unwrap();
        assert_eq!(new.index(), old.index());
        assert_ne!(new, old);
        live.append_child(a, new, &mut fuel).unwrap();
        let mut after = Tree::from_snapshot(live.snapshot(&page).unwrap(), &page).unwrap();
        let prior = before
            .interacting(
                Interaction {
                    active: Some(a),
                    focus: Some(child),
                    within: true,
                    visible: true,
                    ..Default::default()
                },
                &page,
            )
            .unwrap();
        after.restore_interaction(&prior, &page).unwrap();
        assert_eq!(after.interaction().active, Some(a));
        assert_eq!(after.interaction().focus, None);
        assert!(!after.interaction().visible);
        assert!(!after.interaction().within);
        assert_eq!(after.target("a"), Some(a));
        assert_eq!(after.target("child"), None);
        assert_eq!(after.rank(child), NONE);
        assert_eq!(before.link(old), Some(a));
        assert_eq!(after.link(new), Some(a));
        assert_eq!(after.rank(old), NONE);
        assert_eq!(after.link(old), None);
        assert_eq!(after.rank(new), before.rank(old));
        assert_eq!(before.document().node(old).unwrap().text(), Some("old"));
        assert_eq!(after.document().node(new).unwrap().text(), Some("new"));
    }

    #[test]
    fn ranks_follow_tree_order_and_links_reach_their_descendants() {
        let tree = tree(
            "<title> A \n  title\t</title><base href=/x/><base href=/y/>\
             <p>a<a href=b><i>c</i></a><a name=n>d</a><a href=e id=f>g</a>\
             <input id=i href=h>",
        );
        assert_eq!(tree.title(), "A title");
        assert_eq!(tree.written_base(), Some("/x/"));
        let document = tree.document();
        let mut last = None;
        let mut at = Some(document.root());
        while let Some(id) = at {
            let rank = tree.rank(id);
            assert!(last.is_none_or(|last| rank > last));
            last = Some(rank);
            at = tree.next(id, false);
        }
        let italic = {
            let mut at = Some(document.root());
            while at.is_some_and(|id| named(&tree, id) != "i") {
                at = at.and_then(|id| tree.next(id, false));
            }
            at.unwrap()
        };
        let link = tree.link(italic).unwrap();
        assert_eq!(tree.href(link), Some("b"));
        let anchor = tree.target("n").unwrap();
        assert!(tree.link(anchor).is_none(), "a name is no link");
        assert_eq!(tree.href(tree.target("f").unwrap()), Some("e"));
        assert_eq!(
            tree.href(tree.target("i").unwrap()),
            None,
            "a control's is no link's"
        );
        assert!(tree.target("missing").is_none());
    }

    #[test]
    fn only_css_style_elements_and_style_sheet_links_are_sheets() {
        let tree = tree(
            "<style>a{}</style><link rel='Preload StyleSheet' href=x.css media=screen>\
             <style type=TEXT/CSS media=print>b{}</style>\
             <link rel='alternate stylesheet' href=alt.css><link rel=stylesheet>\
             <link rel=stylesheet href=' '><link rel=icon href=i.png>\
             <link rel=stylesheet type=text/less href=l.less>\
             <style type=text/less>c{}</style><template><style>d{}</style></template>\
             <link rel=stylesheet href=late.css>",
        );
        let sheets: Vec<_> = tree
            .sheets()
            .iter()
            .map(|&id| tree.sheet(id).unwrap())
            .collect();
        assert_eq!(
            sheets,
            [
                Sheet::Inline {
                    text: "a{}",
                    media: None
                },
                Sheet::Linked {
                    href: "x.css",
                    media: Some("screen")
                },
                Sheet::Inline {
                    text: "b{}",
                    media: Some("print")
                },
                Sheet::Linked {
                    href: "late.css",
                    media: None
                },
            ]
        );
    }

    #[test]
    fn disabled_links_are_left_out_and_only_the_preferred_set_applies() {
        let tree = tree(
            "<link rel=stylesheet href=off.css disabled>\
             <link rel=stylesheet href=css.css type='Text/CSS; charset=utf-8'>\
             <link rel=stylesheet href=u.css title=''>\
             <link rel=stylesheet href=one.css title=One>\
             <style title=Two>two{}</style>\
             <link rel=stylesheet href=two.css title=Two>\
             <style title=One>one{}</style><style>plain{}</style>\
             <style type='text/css; charset=utf-8'>not{}</style>",
        );
        let sheets: Vec<_> = tree
            .sheets()
            .iter()
            .map(|&id| match tree.sheet(id).unwrap() {
                Sheet::Inline { text, .. } => text,
                Sheet::Linked { href, .. } => href,
            })
            .collect();
        // A `link`'s type is read by its essence, a `style`'s whole; a
        // titled sheet applies only in the first title's set.
        assert_eq!(sheets, ["css.css", "u.css", "one.css", "one{}", "plain{}"]);
    }

    #[test]
    fn a_text_page_is_one_text_node_as_td_web_writes_it() {
        let page = Budget::new(64 << 20).unwrap();
        let text = "a\r\nb\rc\u{0}\u{7}\td <p>&amp;";
        let markup = text_markup(text, 1 << 20, &page).unwrap();
        let tree = Tree::parse(&markup, Source::Text, &page).unwrap();
        let document = tree.document();
        let node = (0..)
            .scan(Some(document.root()), |at, _| {
                let id = (*at)?;
                *at = tree.next(id, false);
                Some(id)
            })
            .find(|&id| is_text(document, id))
            .unwrap();
        assert_eq!(
            document.node(node).unwrap().text(),
            Some("a\nb\nc\td <p>&amp;")
        );
        let cut = text_markup("ééé", TEXT_PREFIX.len() + 5, &page).unwrap();
        assert_eq!(&cut[TEXT_PREFIX.len()..], "éé");
    }

    #[test]
    fn own_pages_escape_their_text() {
        let page = Budget::new(1 << 20).unwrap();
        let markup = own_markup("<b>&\nsecond\n\nnext", &page).unwrap();
        assert_eq!(
            markup.as_str(),
            "<!doctype html><body><p>&lt;b&gt;&amp;<br>second</p><p>next</p>"
        );
    }

    #[test]
    fn a_refused_parse_names_its_limit_and_returns_its_charge() {
        let page = Budget::new(1 << 20).unwrap();
        let before = page.used();
        let deep = "<div>".repeat(300);
        assert_eq!(
            Tree::parse(&deep, Source::Markup, &page).err(),
            Some(Refusal::Parse("MAX_DEPTH"))
        );
        assert_eq!(page.used(), before);
    }

    /// The element of `tree` whose `id` attribute is `name`.
    fn by_id(tree: &Tree, name: &str) -> NodeId {
        tree.document()
            .nodes()
            .find(|(_, node)| node.element().and_then(|e| e.attribute("id")) == Some(name))
            .unwrap()
            .0
    }

    /// What td-svg reads of drawing `root` in `document`, in tree order:
    /// each SVG element, its name, namespace and attributes with their
    /// prefixes and namespaces, each text, and each close; a
    /// `foreignObject`'s contents, HTML and comments left out.
    fn read_as(document: &Document, root: NodeId) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![(root, false)];
        while let Some((id, closing)) = stack.pop() {
            let node = document.node(id).unwrap();
            if closing {
                out.push(format!("/{}", node.element().unwrap().name.as_str()));
                continue;
            }
            match node.kind() {
                NodeKind::Element(e) if e.namespace == Namespace::Svg => {
                    let attributes: Vec<String> = e
                        .attributes
                        .iter()
                        .map(|a| {
                            format!(
                                "{:?}:{:?}:{}={}",
                                a.prefix,
                                a.namespace,
                                a.name.as_str(),
                                a.value.as_str()
                            )
                        })
                        .collect();
                    out.push(format!(
                        "{:?} {} {attributes:?}",
                        e.namespace,
                        e.name.as_str()
                    ));
                    stack.push((id, true));
                    if e.name.as_str() != "foreignObject" {
                        let children: Vec<NodeId> =
                            document.children(id).map(|(child, _)| child).collect();
                        stack.extend(children.into_iter().rev().map(|child| (child, false)));
                    }
                }
                NodeKind::Text(text) => out.push(format!("text {}", text.as_str())),
                _ => {}
            }
        }
        out
    }

    /// A drawing written out reads back, through td-html as td-svg reads
    /// it, as the same tree: the names td-html case-fixes (`viewBox`,
    /// `clipPath`, `linearGradient`), prefixed attributes (`xlink:href`,
    /// `xml:space`, `xmlns:xlink`), values and text holding what markup
    /// would read otherwise, a carriage return among them; comments,
    /// `foreignObject`'s contents and an integration point's HTML (a
    /// `title`'s or `desc`'s `<b>`) left out.
    #[test]
    fn a_drawing_written_out_reads_back_the_same() {
        let tree = tree(
            "<p>a<svg id=s viewBox='0 0 4 4' xmlns:xlink=http://www.w3.org/1999/xlink \
             xml:space=preserve><defs><clipPath id=c><rect width=1 height=1 /></clipPath>\
             <linearGradient id=g gradientUnits=userSpaceOnUse /></defs>\
             <style>a&amp;b&lt;c &gt; d&amp;lt;</style><use xlink:href=#c />\
             <path d='M0 0' data-t='x\"y&amp;z&lt;&amp;gt;&#13;w' /><!-- note -->\
             <foreignObject>loose<p>html</p><svg><rect id=inner /></svg></foreignObject>\
             <title><b>t</b>u</title><desc>v<b id=bold>w</b></desc>\
             <g-é><style>rect{fill:red}</style></g-é><text>one &amp; two&#13;three</text></svg>b",
        );
        let page = Budget::new(1 << 20).unwrap();
        let mut out = BudgetString::new(&page).unwrap();
        let svg = by_id(&tree, "s");
        tree.svg_markup(svg, &mut out, 4096).unwrap();
        assert!(!out.as_str().contains("note"), "{}", out.as_str());
        for left in ["html", "loose", "inner", "<b", "bold"] {
            assert!(!out.as_str().contains(left), "{}", out.as_str());
        }
        let read = parse_with_budget(out.as_str(), ParseLimits::default(), &page).unwrap();
        let root = read
            .nodes()
            .find(|(_, node)| {
                node.element()
                    .is_some_and(|e| e.namespace == Namespace::Svg && e.name.as_str() == "svg")
            })
            .unwrap()
            .0;
        let was = read_as(tree.document(), svg);
        assert!(was.iter().any(|line| line.contains("clipPath")), "{was:?}");
        assert!(was.iter().any(|line| line.contains("viewBox")), "{was:?}");
        assert!(
            was.iter()
                .any(|line| line.contains("Some(XLink):XLink:href")),
            "{was:?}"
        );
        assert!(
            was.iter().any(|line| line.contains("Some(Xml):Xml:space")),
            "{was:?}"
        );
        assert!(
            was.iter().any(|line| line == "text a&b<c > d&lt;"),
            "{was:?}"
        );
        assert!(
            was.iter().any(|line| line.contains("y&z<&gt;\\rw")),
            "{was:?}"
        );
        assert!(
            was.iter().any(|line| line == "text one & two\rthree"),
            "{was:?}"
        );
        assert_eq!(read_as(&read, root), was, "{}", out.as_str());
    }

    #[test]
    fn inserted_html_style_writes_only_direct_text_outside_integration_points() {
        use td_html::document::mutable::{Fuel, MutableDocument};
        let memory = Budget::new(4 << 20).unwrap();
        for tag in ["g", "title", "desc", "foreignObject"] {
            let markup = format!(
                r#"<style type="text/css" media="screen">a&lt;&b</style><span>ignored</span><svg><{tag}></{tag}></svg>"#
            );
            let doc = td_html::document::parse(&markup).unwrap();
            let find = |name: &str| {
                doc.nodes()
                    .find(|(_, n)| n.element().is_some_and(|e| e.name.as_str() == name))
                    .unwrap()
                    .0
            };
            let (svg, container, style, span) =
                (find("svg"), find(tag), find("style"), find("span"));
            let mut live = MutableDocument::new(doc, Default::default()).unwrap();
            let mut fuel = Fuel::new(100000);
            live.append_child(container, style, &mut fuel).unwrap();
            live.append_child(style, span, &mut fuel).unwrap();
            let text = live.create_text("<c>", &mut fuel).unwrap();
            live.append_child(style, text, &mut fuel).unwrap();
            let tree = Tree::from_snapshot(live.snapshot(&memory).unwrap(), &memory).unwrap();
            let mut out = BudgetString::new(&memory).unwrap();
            tree.svg_markup(svg, &mut out, 4096).unwrap();
            if tag == "g" {
                assert_eq!(
                    out.as_str(),
                    r#"<svg><g><style type="text/css" media="screen">a&amp;lt;&amp;b&lt;c></style></g></svg>"#
                );
                // svg, g, style, two text nodes and the skipped span.
                let needed = out.len() + 6;
                out.truncate(0);
                assert_eq!(
                    tree.svg_markup(svg, &mut out, needed - 1),
                    Err(MarkupRefused::Past)
                );
                assert!(out.is_empty());
                tree.svg_markup(svg, &mut out, needed).unwrap();
            } else {
                assert!(!out.as_str().contains("style"), "{tag}");
                assert!(!out.as_str().contains("ignored"), "{tag}");
            }
        }
    }

    /// What the bound and refusal tests' `out` holds before each call.
    const BEFORE: &str = "held;";

    /// A drawing is appended within `most` bytes, each node visited one
    /// of them, what `out` held before not counted: one of comments
    /// alone, which writes little, is refused short of its nodes;
    /// refused, `out` is as it was. An element whose children are all
    /// skipped is written open and closed, not self-closed.
    #[test]
    fn a_drawings_markup_is_bounded_by_bytes_and_nodes() {
        let comments = tree(&format!("<svg id=s>{}</svg>", "<!--x-->".repeat(100)));
        let page = Budget::new(1 << 20).unwrap();
        let mut out = BudgetString::copy(&page, BEFORE).unwrap();
        let svg = by_id(&comments, "s");
        // `<svg id="s">` and `</svg>`, and the svg and its 100 comments.
        const EMPTY: &str = "<svg id=\"s\"></svg>";
        let needed = EMPTY.len() + 101;
        comments.svg_markup(svg, &mut out, needed).unwrap();
        assert_eq!(out.as_str(), format!("{BEFORE}{EMPTY}"));
        out.truncate(BEFORE.len());
        assert_eq!(
            comments.svg_markup(svg, &mut out, needed - 1),
            Err(MarkupRefused::Past)
        );
        assert_eq!(out.as_str(), BEFORE);
        let tree = tree("<svg id=s><rect width=1 height=1 /></svg>");
        let svg = by_id(&tree, "s");
        let written = "<svg id=\"s\"><rect width=\"1\" height=\"1\"/></svg>";
        tree.svg_markup(svg, &mut out, written.len() + 2).unwrap();
        assert_eq!(out.as_str(), format!("{BEFORE}{written}"));
        out.truncate(BEFORE.len());
        assert_eq!(
            tree.svg_markup(svg, &mut out, written.len() + 1),
            Err(MarkupRefused::Past)
        );
        assert_eq!(out.as_str(), BEFORE);
    }

    /// Refused room at each reservation in turn, a drawing's markup is
    /// `Memory`, `out` as it was; with all it asks, it is written.
    #[test]
    fn a_drawings_markup_refused_room_leaves_out_as_it_was() {
        let tree = tree(
            "<svg id=s viewBox='0 0 4 4'><g><rect width=1 height=1 /><text>a&amp;b</text>\
             </g><path d='M0 0 L4 4' /></svg>",
        );
        let svg = by_id(&tree, "s");
        let page = Budget::new(1 << 20).unwrap();
        let mut whole = BudgetString::new(&page).unwrap();
        tree.svg_markup(svg, &mut whole, 4096).unwrap();
        for limit in 0.. {
            let op = page
                .child_with_reservation_limit(page.limit(), limit + 1)
                .unwrap();
            let mut out = BudgetString::copy(&op, BEFORE).unwrap();
            match tree.svg_markup(svg, &mut out, 4096) {
                Ok(()) => {
                    assert!(limit > 0);
                    assert_eq!(out.as_str(), format!("{BEFORE}{}", whole.as_str()));
                    break;
                }
                Err(refusal) => {
                    assert_eq!(refusal, MarkupRefused::Memory, "{limit}");
                    assert_eq!(out.as_str(), BEFORE, "{limit}");
                }
            }
        }
    }

    #[test]
    fn an_inline_picture_tracks_only_its_own_subtree() {
        let markup = "<svg><g><text fill=red>hello</text></g></svg>";
        let first = tree(markup);
        assert!(first.same_images(&tree(markup)));
        assert!(first.same_images(&tree(&format!("{markup}<p>next"))));
        for (from, to) in [("hello", "new"), ("red", "blue"), ("</g>", "<rect/></g>")] {
            assert!(!first.same_images(&tree(&markup.replace(from, to))));
        }
        let deep = format!(
            "<svg>{}hello{}</svg>",
            "<g>".repeat(240),
            "</g>".repeat(240)
        );
        assert!(!tree(&deep).same_images(&tree(&deep.replace("hello", "new"))));
    }

    #[test]
    fn what_was_loaded_depends_on_the_judged_base_and_not_on_its_text() {
        let b = Budget::new(64 << 20).unwrap();
        let judged = |href: &str, base: Option<&str>| {
            let markup =
                format!("<base href={href}><link rel=stylesheet href=s.css><img src=p.png>");
            let document = td_html::document::parse(&markup).unwrap();
            let base = base.map(|at| BudgetShared::new(&b, Url::parse(at).unwrap()).unwrap());
            Tree::from_snapshot_with_edits(document, &b, base, |_| None).unwrap()
        };
        let (one, two) = ("https://a.test/one/", "https://a.test/two/");
        let first = judged("sub/", Some(one));
        for (other, same) in [
            (judged("sub/", Some(one)), true),
            (judged("sub/", Some(two)), false),
            (judged("sub/", None), false),
            (judged("/one/", Some(one)), true),
        ] {
            assert_eq!(first.same_images(&other), same);
            assert_eq!(crate::gather::Sheets::same_sources(&first, &other), same);
        }
    }

    #[test]
    fn source_work_counts_each_shared_input_for_each_consumer() {
        let t = tree(
            "<picture><source srcset=a sizes=b media=c type=d>\
            <img src=x><svg></svg><picture><source srcset=ab><img src=x></picture>\
            <source srcset=y><img src=z><img src=w></picture><img src=q>",
        );
        for (bytes, prefix) in [
            (0, 0),
            (3, 0),
            (4, 2),
            (6, 3),
            (10, 3),
            (11, 4),
            (15, 4),
            (16, 6),
        ] {
            assert_eq!(t.picture_source_prefix(bytes), prefix, "{bytes}");
        }
        let ordinary = tree("<img srcset='a 2x'><img src=b><svg></svg>");
        assert_eq!(ordinary.picture_source_prefix(0), 3);
    }

    #[test]
    fn image_comparison_ignores_picture_sources_outside_the_document() {
        use td_html::document::mutable::{Fuel, MutableDocument};

        let page = Budget::new(8 << 20).unwrap();
        let limits = ParseLimits::default();
        let markup = "<picture><source id=visible srcset=a><img src=x></picture>\
                      <template><picture><source srcset=b><img src=y></picture></template>\
                      <div id=host><picture><source id=hidden srcset=c><img src=z></picture></div>";
        let first = tree(markup);
        assert_eq!(first.all_pictures().len(), 2);
        assert!(first.same_images(&tree(&markup.replace("srcset=b", "srcset=d"))));

        let doc = parse_with_budget(markup, limits, &page).unwrap();
        let mut live = MutableDocument::new(doc, limits).unwrap();
        let project = |doc: &MutableDocument| {
            Tree::from_snapshot(doc.snapshot(&page).unwrap(), &page).unwrap()
        };
        let initial = project(&live);
        let hidden = initial.target("hidden").unwrap();
        let visible = initial.target("visible").unwrap();
        let mut fuel = Fuel::new(1 << 20);
        live.replace_children(initial.target("host").unwrap(), None, &mut fuel)
            .unwrap();
        let before = project(&live);
        assert_eq!(before.all_pictures().len(), 1);
        live.set_attribute(hidden, "srcset", "e", &mut fuel)
            .unwrap();
        let after = project(&live);
        assert!(before.same_images(&after));
        assert!(after.same_images(&before));
        live.set_attribute(visible, "srcset", "f", &mut fuel)
            .unwrap();
        assert!(!after.same_images(&project(&live)));
    }

    #[test]
    fn image_comparison_visits_each_source_and_drawing_once() {
        let source = format!(
            "<picture><source srcset=a>{}<source sizes=80vw srcset=b><img src=c></picture>",
            "<img src=d><picture><source srcset=e><img src=f></picture><svg></svg>".repeat(64)
        );
        let first = tree(&source);
        let second = tree(&source);
        assert_eq!(first.all_pictures().len(), 64 * 3 + 1);
        SRCSETS.with(|n| n.set(0));
        ANCESTORS.with(|n| n.set(0));
        assert!(first.same_images(&second));
        assert_eq!(SRCSETS.with(|n| n.get()), 2 * (64 * 3 + 3));
        assert_eq!(ANCESTORS.with(|n| n.get()), 0);
        assert!(!first.same_images(&tree(&source.replace("80vw", "90vw"))));
    }

    #[test]
    fn an_image_set_depends_on_its_sources_and_base() {
        let source="<base href=/x/><picture><source type=image/png srcset=p.png sizes=33vw><img src=y></picture><p>word";
        let first = tree(source);
        assert!(first.same_images(&tree(&source.replace("word", "other"))));
        for item in ["/x/", "image/png", "p.png", "33vw", "src=y"] {
            assert!(
                !first.same_images(&tree(&source.replace(item, "z"))),
                "{item}"
            );
        }
    }

    #[test]
    fn variable_label_sizes_require_repainting_on_page_style_changes() {
        let tree = tree(
            "<svg><text font-size='var(--tick)'>1</text></svg>\
             <svg><text font-size='12'>2</text></svg>",
        );
        let flags: Vec<_> = tree
            .pictures()
            .iter()
            .map(|&id| tree.drawing_uses_variables(id))
            .collect();
        assert_eq!(flags, [true, false]);
    }

    #[test]
    fn only_mark_drawings_that_may_use_page_variables() {
        let tree = tree(
            r#"<svg fill='var(--a)'/><img src=x.png>
            <svg><g><rect stroke='VAR(--s)'/></g></svg>
            <svg><path d='M0 0' fill='currentColor'/></svg>
            <svg><style>.a {color:var(--color)}</style></svg>
            <svg style='fill:v\61 r(--b)'/><svg/>"#,
        );
        let flags: Vec<_> = tree
            .pictures()
            .iter()
            .map(|&id| tree.drawing_uses_variables(id))
            .collect();
        assert_eq!(flags, [true, false, true, false, true, true, false]);
    }

    #[test]
    fn image_reuse_checks_inputs_after_the_mail_prefix() {
        let many = "<img src=a>".repeat(crate::inline::MAX_PICTURES);
        let before = tree(&format!("{many}<img src=first>"));
        let after = tree(&format!("{many}<img src=second>"));
        assert_eq!(before.pictures(), after.pictures());
        assert!(!before.same_images(&after));
    }

    /// The pictures are the `img`s naming one and the inline drawings,
    /// in tree order, those past `MAX_PICTURES` counted: an `svg` inside
    /// a drawing, a `foreignObject`'s HTML or a template's contents is
    /// none, and each listed is a drawing by `Tree::drawing`.
    #[test]
    fn inline_drawings_are_pictures_in_tree_order() {
        let tree = tree(
            "<p><img id=a src=a.png><svg id=b><svg id=n /><foreignObject><div>\
             <svg id=f /></div></foreignObject></svg><template><svg id=t /></template>\
             <span><svg id=c><g><svg id=m /></g></svg></span><img id=d src=d.png>\
             <math><mi>x</mi></math><svg id=e />",
        );
        let ids: Vec<&str> = tree
            .pictures()
            .iter()
            .map(|&id| {
                tree.document()
                    .node(id)
                    .and_then(|n| n.element())
                    .and_then(|e| e.attribute("id"))
                    .unwrap()
            })
            .collect();
        assert_eq!(ids, ["a", "b", "c", "d", "e"]);
        assert_eq!(tree.past(), Past::default());
        for &id in tree.pictures() {
            let svg = tree
                .document()
                .node(id)
                .and_then(|n| n.element())
                .is_some_and(|e| e.name.as_str() == "svg");
            assert_eq!(tree.drawing(id), svg);
        }
        let most = crate::inline::MAX_PICTURES;
        let many = self::tree(&format!(
            "<p>{}<img src=x.png><a href=y><img src=y.png><svg /></a><img src=z.png>",
            "<svg width=1 height=1></svg>".repeat(most)
        ));
        assert_eq!(many.pictures().len(), most);
        assert_eq!(many.all_pictures().len(), most + 4);
        assert_eq!(many.src(many.all_pictures()[most + 3]), Some("z.png"));
        let past = Past {
            drawings: 1,
            linked: 1,
            images: 2,
        };
        assert_eq!(many.past(), past, "each by what a click on it does");
        assert!(many.pictures().iter().all(|&id| many.drawing(id)));
    }

    /// A drawing is an SVG `svg` with only HTML elements above it: not
    /// one inside another, nor inside a `foreignObject`, however deep in
    /// its HTML, nor in a template's contents; nor any other element.
    #[test]
    fn a_drawing_is_an_outermost_svg() {
        let tree = tree(
            "<svg id=a><svg id=b /><foreignObject><div><svg id=c /></div></foreignObject>\
             </svg><template><svg id=d /></template><p><span><svg id=e /></span>\
             <math><mi id=m>x</mi></math><i id=i>i</i>",
        );
        let drawings: Vec<bool> = ["a", "b", "c", "d", "e", "m", "i"]
            .iter()
            .map(|id| tree.drawing(by_id(&tree, id)))
            .collect();
        assert_eq!(drawings, [true, false, false, false, true, false, false]);
        let page = Budget::new(1 << 20).unwrap();
        let mut out = BudgetString::copy(&page, BEFORE).unwrap();
        let nested = by_id(&tree, "b");
        assert_eq!(
            tree.svg_markup(nested, &mut out, 4096),
            Err(MarkupRefused::NotDrawing)
        );
        assert_eq!(out.as_str(), BEFORE);
    }

    /// A fragment names an inline drawing by its root's `id`, but
    /// nothing inside it: not a shape, nor a `foreignObject`'s HTML,
    /// which has no box; nor anything in MathML.
    #[test]
    fn a_fragment_names_a_drawing_but_nothing_in_it() {
        let tree = tree(
            "<p id=p><svg id=chart><g id=g /><foreignObject><div id=inner>\
             <a name=n>x</a></div></foreignObject></svg>\
             <math><mi id=mi>x</mi></math><a name=n id=a>y</a>",
        );
        assert_eq!(tree.target("chart"), Some(by_id(&tree, "chart")));
        assert_eq!(tree.target("p"), Some(by_id(&tree, "p")));
        for none in ["g", "inner", "mi"] {
            assert_eq!(tree.target(none), None, "{none}");
        }
        assert_eq!(tree.target("n"), Some(by_id(&tree, "a")));
    }

    /// The HTML in a drawing's `foreignObject`, `title` or `desc` is the
    /// drawing's, not the page's: none of its `img`s is a picture, its
    /// sheets, `base` and `title` are not the page's, and its links are
    /// none; the same outside the drawing are.
    #[test]
    fn a_drawings_html_is_none_of_the_pages() {
        let tree = tree(
            "<svg><foreignObject><img id=f src=f.png><link rel=stylesheet href=f.css>\
             <style>p{}</style><base href=https://evil.example/><title>inner</title>\
             <a id=fa href=x>x</a></foreignObject><title><img id=t src=t.png></title>\
             <desc><link rel=stylesheet href=d.css></desc></svg>\
             <img id=o src=o.png><link id=s rel=stylesheet href=o.css><a id=oa href=y>y</a>",
        );
        let ids: Vec<&str> = tree
            .pictures()
            .iter()
            .filter_map(|&id| tree.document().node(id)?.element()?.attribute("id"))
            .collect();
        assert_eq!(tree.pictures().len(), 2);
        assert_eq!(ids, ["o"]);
        assert_eq!(tree.sheets(), [by_id(&tree, "s")]);
        assert_eq!((tree.written_base(), tree.title()), (None, ""));
        assert_eq!(tree.link(by_id(&tree, "fa")), None);
        let outer = by_id(&tree, "oa");
        assert_eq!(tree.link(outer), Some(outer));
    }
}
