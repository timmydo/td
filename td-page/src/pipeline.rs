//! A page made on the render thread (td-web/DESIGN.md §10, "Pipeline and
//! threads" and "Cuts"): parsed, its sheets compiled, cascaded and laid
//! out, stepping down the cuts' ladder on a refusal; and laid out again
//! for a new viewport, scale, face or `F9`.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::fonts::Measure;
use crate::gather::Sheets;
use crate::inline::{Set, Witnessed};
use crate::memory;
use crate::page::{Laid, Styled, Want};
use crate::sheets::{self, Omitted};
use crate::tree::{self, Source, Tree, TEXT_PREFIX};
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString};
use td_html::extract::{Extractor, Status};
use td_layout::{Error, Limits, MAX_INPUT, MAX_PAGE_BYTES};

/// The most lines a text page lays at its least width.
pub const MAX_TEXT_LINES: usize = 262_144;
/// The least viewport, in CSS px: `MIN_WRAP_EMS` ems of td-ui's `SIZE`.
pub const LEAST_VIEWPORT: f64 = 128.0;
/// The most bytes a text page holds, its prefix among them.
pub const MAX_TEXT: usize = 4 << 20;

/// Which rung of the cuts' ladder a page stands on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rung {
    /// With the page's own sheets, or a text page or td-web's own.
    Own,
    /// The user-agent sheets alone and no `style` attributes.
    UserAgent,
    /// The page's text, extracted from its markup.
    Text,
}

/// Of a text page cut by the lines it lays: its source lines shown, of
/// how many, and whether the last is shown in part.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Shown {
    pub lines: usize,
    pub of: usize,
    pub part: bool,
}

/// What the status row says of how a page was made.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Notes {
    /// The page's sheets left out, refused or not had.
    pub omitted: usize,
    /// The page's sheets that came after `STYLE_WAIT`.
    pub late: usize,
    /// Its styles refused, by this limit (rung 2).
    pub styles: Option<&'static str>,
    /// Too large to lay out, by this limit (rung 3).
    pub text: Option<&'static str>,
    /// A text page cut.
    pub shown: Option<Shown>,
}

/// Why a step gave no page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    Cancelled,
    Limit(&'static str),
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        match error {
            Error::Cancelled => Self::Cancelled,
            error => Self::Limit(limit(error)),
        }
    }
}

impl From<BudgetError> for Refusal {
    fn from(_: BudgetError) -> Self {
        Self::Limit("memory")
    }
}

impl From<tree::Refusal> for Refusal {
    fn from(refusal: tree::Refusal) -> Self {
        match refusal {
            tree::Refusal::Parse(name) => Self::Limit(name),
            tree::Refusal::Memory => Self::Limit("memory"),
        }
    }
}

/// The limit a td-layout refusal names, for the status row.
pub fn limit(error: Error) -> &'static str {
    match error {
        Error::Limit(name) => name,
        Error::Css(td_css::Error::Limit(name)) => name,
        Error::Css(td_css::Error::Memory(_)) | Error::Memory(_) => "memory",
        Error::Css(_) => "the page's styles",
        Error::Tree(_) => "td-dom's index",
        Error::Invalid => "an invalid request",
        Error::Cancelled => "cancelled",
    }
}

fn css(error: td_css::Error) -> Refusal {
    Refusal::from(Error::Css(error))
}

/// A page as the window thread holds it.
pub struct Page {
    pub tree: BudgetShared<Tree>,
    /// A markup page's markup, which rung 3 reads after a relayout let
    /// the old layout go first.
    pub markup: Option<BudgetShared<BudgetString>>,
    /// A markup page's own sheets, gathered, which a changed environment
    /// compiles again; none on rungs 2 and 3.
    pub sheets: Option<BudgetShared<Sheets>>,
    /// None while a relayout that let it go first runs.
    pub laid: Option<BudgetShared<Laid>>,
    pub rung: Rung,
    pub notes: Notes,
    /// The page's budget, its terms' parent.
    pub budget: Budget,
    /// Told `page` as the page drops, on the thread that drops it; none
    /// as made.
    pub witness: Witnessed,
}

/// Where a job tests its flag (td-web/DESIGN.md §10, "Pipeline and threads").
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    Parse,
    Compile,
    Cascade,
    Layout,
    /// A text page's lines counted.
    Count,
    /// Rung 3's text extracted.
    Extract,
    /// A refusal, before it is taken or stepped down from.
    Down,
}

/// Whether `cancel` is set: tested after each step, since td-layout
/// tests its limits first, and before a refusal is taken or stepped down
/// from, since a step refused by a limit may have been cancelled too.
fn stopped(cancel: &AtomicBool, step: Step) -> Result<(), Refusal> {
    #[cfg(test)]
    tests::reach(cancel, step, tests::When::At);
    if cancel.load(Ordering::SeqCst) {
        return Err(Refusal::Cancelled);
    }
    #[cfg(test)]
    tests::reach(cancel, step, tests::When::After);
    #[cfg(not(test))]
    let _ = step;
    Ok(())
}

/// `tree` cascaded for `want` with the page's own sheets and attributes
/// when `own`, compiled in the sheets term and dropped once cascaded, the
/// styled document's construction within the page term less `kept`.
#[allow(clippy::too_many_arguments)]
fn style(
    tree: &BudgetShared<Tree>,
    sheets: Option<&Sheets>,
    own: bool,
    want: Want,
    input_bytes: usize,
    kept: usize,
    cancel: &AtomicBool,
    page: &Budget,
) -> Result<BudgetShared<Styled>, Refusal> {
    let terms = terms(page, sheets)?;
    let environment = want.environment();
    let (set, omitted, bases) =
        sheets::compile(tree, sheets, own, &environment, &terms).map_err(css)?;
    stopped(cancel, Step::Compile)?;
    let coloured = own && sheets::coloured(tree, sheets);
    let limits = Limits {
        input: MAX_INPUT,
        bytes: MAX_PAGE_BYTES.saturating_sub(kept),
        style_attributes: own,
        cancel: Some(cancel),
        ..Limits::default()
    };
    let mut styled = Styled::new(
        tree.try_clone()?,
        &set,
        &bases,
        input_bytes,
        limits,
        omitted,
        coloured,
        page,
    )?;
    styled.cascade_for = Some(want);
    drop(set);
    stopped(cancel, Step::Cascade)?;
    Ok(BudgetShared::new(page, styled)?)
}

#[allow(clippy::too_many_arguments)]
fn lay(
    styled: BudgetShared<Styled>,
    measure: &mut Measure,
    want: Want,
    retained: usize,
    cancel: &AtomicBool,
    page: &Budget,
    pictures: Option<&Set>,
    reuse: Option<&Laid>,
) -> Result<BudgetShared<Laid>, Refusal> {
    let laid = Laid::new(
        styled, measure, want, retained, cancel, page, pictures, reuse,
    )?;
    stopped(cancel, Step::Layout)?;
    Ok(BudgetShared::new(page, laid)?)
}

/// The page's own sheets not applied, for its notes: those the
/// compilation left out or refused, and those not had.
fn omitted(laid: &Laid, sheets: Option<&BudgetShared<Sheets>>) -> usize {
    let had: Omitted = laid.styled().omitted;
    had.count()
        .saturating_add(sheets.map_or(0, |sheets| sheets.tally().not_applied()))
}

/// A markup page parsed: its tree, or, refused, rung 3's page.
pub enum Parsed {
    Tree {
        tree: BudgetShared<Tree>,
        markup: BudgetShared<BudgetString>,
    },
    Page(Page),
}

/// `markup` parsed; a refused tree laid as rung 3's text page.
pub fn parse(
    markup: BudgetShared<BudgetString>,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
) -> Result<Parsed, Refusal> {
    parse_markup(markup, want, measure, cancel, page, true)
}

fn parse_markup(
    markup: BudgetShared<BudgetString>,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
    interactive: bool,
) -> Result<Parsed, Refusal> {
    let tree = match Tree::parse_with_disclosures(&markup, Source::Markup, page, interactive) {
        Ok(tree) => BudgetShared::new(page, tree)?,
        Err(refusal) => {
            stopped(cancel, Step::Down)?;
            let refusal = Refusal::from(refusal);
            return extracted(markup, refusal, want, measure, cancel, page).map(Parsed::Page);
        }
    };
    stopped(cancel, Step::Parse)?;
    Ok(Parsed::Tree { tree, markup })
}

/// A markup page from `markup` and its `style` elements alone, stepping
/// down the ladder on a refusal; `Err(Cancelled)` once `cancel` is seen,
/// `Err(Limit)` when rung 4's static notice is all there is.
pub fn markup_page(
    markup: BudgetShared<BudgetString>,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
) -> Result<Page, Refusal> {
    match parse_markup(markup, want, measure, cancel, page, false)? {
        Parsed::Tree { tree, markup } => {
            styled_page(tree, Some(markup), None, want, measure, cancel, page)
        }
        Parsed::Page(page) => Ok(page),
    }
}

/// A private measurement needs the chosen cascade or no answer.
/// Do not step down the display ladder or extract a text page.
#[allow(clippy::too_many_arguments)]
pub fn measure_layout(
    tree: &BudgetShared<Tree>,
    input_bytes: usize,
    sheets: Option<&Sheets>,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
    expired: impl Fn() -> bool,
    pictures: Option<&Set>,
) -> Result<BudgetShared<Laid>, Refusal> {
    measure_beside(
        tree,
        input_bytes,
        0,
        sheets,
        want,
        measure,
        cancel,
        page,
        expired,
        pictures,
    )
}

/// A private measurement with a previous snapshot still displayed.
#[allow(clippy::too_many_arguments)]
pub fn measure_beside(
    tree: &BudgetShared<Tree>,
    input_bytes: usize,
    retained: usize,
    sheets: Option<&Sheets>,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
    expired: impl Fn() -> bool,
    pictures: Option<&Set>,
) -> Result<BudgetShared<Laid>, Refusal> {
    if cancel.load(Ordering::SeqCst) || expired() {
        return Err(Refusal::Cancelled);
    }
    let styled = style(
        tree,
        sheets,
        want.styles,
        want,
        input_bytes,
        retained,
        cancel,
        page,
    )?;
    if expired() {
        return Err(Refusal::Cancelled);
    }
    lay(
        styled, measure, want, retained, cancel, page, pictures, None,
    )
}

/// Try a text-only update. The caller supplies the same session,
/// viewport, markup, sheets and fonts, with no picture set.
pub fn text_layout(
    old: &BudgetShared<Laid>,
    tree: &BudgetShared<Tree>,
    measure: &mut Measure,
    cancel: &AtomicBool,
) -> Result<Option<BudgetShared<Laid>>, Refusal> {
    let laid = old.refresh_text(old.budget(), tree, measure, cancel)?;
    stopped(cancel, Step::Layout)?;
    Ok(laid
        .map(|laid| BudgetShared::new(old.budget(), laid))
        .transpose()?)
}

/// Republish live controls from the same session. The caller must
/// verify that only input values changed and the same public controls,
/// markup, sheets, viewport, fonts and picture inputs still apply.
pub fn control_page<'a>(
    old: &BudgetShared<Laid>,
    markup: Option<BudgetShared<BudgetString>>,
    sheets: Option<BudgetShared<Sheets>>,
    cancel: &AtomicBool,
    mut read: impl FnMut(td_html::document::NodeId) -> Option<crate::controls::Public<'a>>,
) -> Result<Page, Refusal> {
    control_page_with_edits(old, markup, sheets, cancel, |id| {
        read(id).map(|v| (v, false))
    })
}

/// As for control_page, with the provenance flag of from_snapshot_with_edits.
pub fn control_page_with_edits<'a>(
    old: &BudgetShared<Laid>,
    markup: Option<BudgetShared<BudgetString>>,
    sheets: Option<BudgetShared<Sheets>>,
    cancel: &AtomicBool,
    mut read: impl FnMut(td_html::document::NodeId) -> Option<(crate::controls::Public<'a>, bool)>,
) -> Result<Page, Refusal> {
    let page = old.budget();
    let refreshed = old.refresh_controls(page, |id| {
        if cancel.load(Ordering::SeqCst) {
            return None;
        }
        read(id)
    });
    if cancel.load(Ordering::SeqCst) {
        return Err(Refusal::Cancelled);
    }
    let laid = BudgetShared::new(page, refreshed?)?;
    measured_page(laid.tree_ref().try_clone()?, laid, markup, sheets, cancel)
}

/// Republish a script layout with new canvas pixels. The caller must
/// verify that only pixels changed in the same session, with the same
/// markup, sheets, viewport and fonts and no other picture sources.
pub fn canvas_page<'a>(
    old: &BudgetShared<Laid>,
    markup: Option<BudgetShared<BudgetString>>,
    sheets: Option<BudgetShared<Sheets>>,
    cancel: &AtomicBool,
    work: u64,
    mut read: impl FnMut(td_html::document::NodeId) -> Option<crate::canvas::Canvas<'a>>,
) -> Result<Page, Refusal> {
    let page = old.budget();
    let refreshed = old.refit_canvases(page, cancel, work, |id| {
        if cancel.load(Ordering::SeqCst) {
            return None;
        }
        read(id)
    });
    if cancel.load(Ordering::SeqCst) {
        return Err(Refusal::Cancelled);
    }
    let laid = BudgetShared::new(page, refreshed?)?;
    measured_page(laid.tree_ref().try_clone()?, laid, markup, sheets, cancel)
}

/// Publish a measured author layout. The caller must supply the exact
/// sheets and markup used in measurement and verify the host inputs.
pub fn measured_page(
    tree: BudgetShared<Tree>,
    laid: BudgetShared<Laid>,
    markup: Option<BudgetShared<BudgetString>>,
    sheets: Option<BudgetShared<Sheets>>,
    cancel: &AtomicBool,
) -> Result<Page, Refusal> {
    if cancel.load(Ordering::SeqCst) {
        return Err(Refusal::Cancelled);
    }
    if !core::ptr::eq(laid.tree(), tree.as_ref()) || !laid.want.styles || !laid.styled().own {
        return Err(Refusal::Limit("mismatched measurement"));
    }
    let notes = Notes {
        omitted: omitted(&laid, sheets.as_ref()),
        late: sheets.as_ref().map_or(0, |s| s.tally().late),
        ..Notes::default()
    };
    Ok(Page {
        tree,
        markup,
        sheets,
        budget: laid.budget().try_clone()?,
        laid: Some(laid),
        rung: Rung::Own,
        notes,
        witness: Witnessed::none("page"),
    })
}

/// Rungs 1 and 2 of a parsed tree, with `sheets` gathered (none: its
/// `style` elements alone), then rung 3.
#[allow(clippy::too_many_arguments)]
pub fn styled_page(
    tree: BudgetShared<Tree>,
    markup: Option<BudgetShared<BudgetString>>,
    sheets: Option<BudgetShared<Sheets>>,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
) -> Result<Page, Refusal> {
    styled_with_pictures(
        tree, markup, sheets, want, measure, cancel, page, None, None,
    )
}

/// A live snapshot can reuse the preceding snapshot's settled images.
#[allow(clippy::too_many_arguments)]
pub fn styled_with_pictures(
    tree: BudgetShared<Tree>,
    markup: Option<BudgetShared<BudgetString>>,
    sheets: Option<BudgetShared<Sheets>>,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
    pictures: Option<&Set>,
    displayed: Option<usize>,
) -> Result<Page, Refusal> {
    let retained = displayed.unwrap_or(0);
    let input = markup.as_ref().map_or(0, |markup| markup.len());
    let mut notes = Notes {
        late: sheets.as_ref().map_or(0, |sheets| sheets.tally().late),
        ..Notes::default()
    };
    if want.styles {
        let own = style(
            &tree,
            sheets.as_deref(),
            true,
            want,
            input,
            retained,
            cancel,
            page,
        )
        .and_then(|styled| {
            lay(
                styled, measure, want, retained, cancel, page, pictures, None,
            )
        });
        match own {
            Ok(laid) => return measured_page(tree, laid, markup, sheets, cancel),
            Err(Refusal::Cancelled) => return Err(Refusal::Cancelled),
            Err(Refusal::Limit(name)) => {
                stopped(cancel, Step::Down)?;
                notes.styles = Some(name);
            }
        }
    }
    drop(sheets);
    measure.set_fonts(None);
    user_agent_beside(
        tree, markup, notes, want, measure, cancel, page, pictures, displayed,
    )
}

/// The child a cascade's set is compiled in: the sheets term, less what
/// the page's gathered sheets hold in it beside the set.
fn terms(page: &Budget, sheets: Option<&Sheets>) -> Result<Budget, td_alloc::BudgetError> {
    let held = sheets.map_or(0, Sheets::bytes);
    page.child(
        memory::SHEETS
            .saturating_sub(held)
            .saturating_add(Budget::metadata_bytes()),
    )
}

/// Rung 2, then rung 3.
#[allow(clippy::too_many_arguments)]
pub fn user_agent(
    tree: BudgetShared<Tree>,
    markup: Option<BudgetShared<BudgetString>>,
    notes: Notes,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
    pictures: Option<&Set>,
) -> Result<Page, Refusal> {
    user_agent_beside(
        tree, markup, notes, want, measure, cancel, page, pictures, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn user_agent_beside(
    tree: BudgetShared<Tree>,
    markup: Option<BudgetShared<BudgetString>>,
    notes: Notes,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
    pictures: Option<&Set>,
    displayed: Option<usize>,
) -> Result<Page, Refusal> {
    let retained = displayed.unwrap_or(0);
    let input = markup.as_ref().map_or(0, |markup| markup.len());
    let laid = style(&tree, None, false, want, input, retained, cancel, page).and_then(|styled| {
        lay(
            styled, measure, want, retained, cancel, page, pictures, None,
        )
    });
    match laid {
        Ok(laid) => Ok(Page {
            tree,
            markup,
            sheets: None,
            laid: Some(laid),
            rung: Rung::UserAgent,
            notes,
            budget: page.try_clone()?,
            witness: Witnessed::none("page"),
        }),
        Err(Refusal::Cancelled) => Err(Refusal::Cancelled),
        Err(refusal) => {
            drop(tree);
            stopped(cancel, Step::Down)?;
            // A live scripted update cannot publish extracted markup.
            if displayed.is_some() {
                return Err(refusal);
            }
            match markup {
                Some(markup) => extracted(markup, refusal, want, measure, cancel, page),
                None => Err(refusal),
            }
        }
    }
}

/// What td-html's bounded extractor gives of `markup`, at most `most`
/// bytes.
fn extract(markup: &str, most: usize, memory: &Budget) -> Result<BudgetString, Refusal> {
    let mut out = td_alloc::BudgetString::with_capacity(memory, markup.len().min(most))?;
    let mut extractor = Extractor::new();
    let mut scalars = markup.chars().peekable();
    // Each poll consumes a scalar or yields one; this bounds a misstep.
    let mut steps = markup.len().saturating_mul(8).saturating_add(4096);
    loop {
        steps = steps
            .checked_sub(1)
            .ok_or(Refusal::Limit("the extractor"))?;
        let input = scalars.peek().copied();
        let progress = extractor
            .poll(input, input.is_none())
            .map_err(|_| Refusal::Limit("the extractor"))?;
        if progress.consumed {
            scalars.next();
        }
        if let Some(scalar) = progress.scalar {
            if out.len().saturating_add(scalar.len_utf8()) > most {
                break;
            }
            out.try_push(scalar)?;
        }
        if progress.status == Status::Complete {
            break;
        }
    }
    Ok(out)
}

/// Rung 3: the page's text from its markup, laid as a text page; the
/// refusal that brought it here named.
fn extracted(
    markup: BudgetShared<BudgetString>,
    why: Refusal,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
) -> Result<Page, Refusal> {
    // Rung 3's text lays no picture.
    let want = Want {
        pictures: 0,
        ..want
    };
    let text = extract(&markup, MAX_TEXT.saturating_sub(TEXT_PREFIX.len()), page)?;
    stopped(cancel, Step::Extract)?;
    let mut made = text_page(&text, want, measure, cancel, page)?;
    drop(text);
    made.rung = Rung::Text;
    made.markup = Some(markup);
    made.notes.text = match why {
        Refusal::Limit(name) => Some(name),
        Refusal::Cancelled => None,
    };
    Ok(made)
}

/// Lines in `text`: one more than its newlines, none when empty.
fn lines_in(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.bytes().filter(|&b| b == b'\n').count() + usize::from(!text.ends_with('\n'))
    }
}

/// `text` as a text page, cut where it would lay past `MAX_TEXT_LINES`
/// lines in the least viewport (td-web/DESIGN.md §10, "Cuts").
pub fn text_page(
    text: &str,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
) -> Result<Page, Refusal> {
    let markup = tree::text_markup(text, MAX_TEXT, page)?;
    let tree = BudgetShared::new(page, Tree::parse(&markup, Source::Text, page)?)?;
    drop(markup);
    stopped(cancel, Step::Parse)?;
    let (tree, shown) = fitted(tree, None, want, measure, cancel, page)?;
    let input = node_text(&tree).len() + TEXT_PREFIX.len();
    let styled = style(&tree, None, false, want, input, 0, cancel, page)?;
    let laid = lay(styled, measure, want, 0, cancel, page, None, None)?;
    Ok(Page {
        tree,
        markup: None,
        sheets: None,
        laid: Some(laid),
        rung: Rung::Own,
        notes: Notes {
            shown,
            ..Notes::default()
        },
        budget: page.try_clone()?,
        witness: Witnessed::none("page"),
    })
}

/// A text page's one text node's text.
fn node_text(tree: &Tree) -> &str {
    let document = tree.document();
    let mut at = Some(document.root());
    while let Some(id) = at {
        if let Some(text) = document.node(id).and_then(|node| node.text()) {
            return text;
        }
        at = tree.next(id, false);
    }
    ""
}

/// A text page's tree counted at the least viewport with `measure`, and
/// built again from its text up to the cut when it passes; `shown`
/// carries an earlier cut's count of the source lines.
fn fitted(
    tree: BudgetShared<Tree>,
    shown: Option<Shown>,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
) -> Result<(BudgetShared<Tree>, Option<Shown>), Refusal> {
    let text = node_text(&tree);
    let input = text.len() + TEXT_PREFIX.len();
    let styled = style(&tree, None, false, want, input, 0, cancel, page)?;
    measure.set_zoom(want.zoom);
    measure.forget();
    let fit = td_layout::text::fit(
        styled.styled(),
        measure,
        LEAST_VIEWPORT,
        MAX_TEXT_LINES,
        Some(cancel),
    )?;
    drop(styled);
    stopped(cancel, Step::Count)?;
    let Some(end) = fit.end else {
        return Ok((tree, shown));
    };
    let kept = text.get(..end).unwrap_or("");
    let of = shown.map_or_else(|| lines_in(text), |shown| shown.of);
    let part = !kept.ends_with('\n') && text.get(end..).is_some_and(|rest| !rest.starts_with('\n'));
    let shown = Shown {
        lines: lines_in(kept),
        of,
        part,
    };
    let mut markup = td_alloc::BudgetString::with_capacity(page, TEXT_PREFIX.len() + kept.len())?;
    markup.try_push_str(TEXT_PREFIX)?;
    markup.try_push_str(kept)?;
    let cut = Tree::parse(&markup, Source::Text, page)?;
    drop(markup);
    drop(tree);
    Ok((BudgetShared::new(page, cut)?, Some(shown)))
}

/// A page td-web writes from `text`.
pub fn own_page(
    text: &str,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
) -> Result<Page, Refusal> {
    let markup = tree::own_markup(text, page)?;
    let tree = BudgetShared::new(page, Tree::parse(&markup, Source::Own, page)?)?;
    let styled = style(&tree, None, false, want, markup.len(), 0, cancel, page)?;
    drop(markup);
    let laid = lay(styled, measure, want, 0, cancel, page, None, None)?;
    Ok(Page {
        tree,
        markup: None,
        sheets: None,
        laid: Some(laid),
        rung: Rung::Own,
        notes: Notes::default(),
        budget: page.try_clone()?,
        witness: Witnessed::none("page"),
    })
}

/// A page td-web writes as markup of its own (a list of the pages it
/// visited, its bookmarks), laid for `want`: no sheet but the user
/// agent's, no picture, and `Source::Own`, so the caller knows it is not
/// web content. Refused past `tree::MAX_OWN_MARKUP` bytes.
pub fn own_markup_page(
    markup: &str,
    want: Want,
    measure: &mut Measure,
    cancel: &AtomicBool,
    page: &Budget,
) -> Result<Page, Refusal> {
    if markup.len() > tree::MAX_OWN_MARKUP {
        return Err(Refusal::Limit("own markup"));
    }
    let tree = BudgetShared::new(page, Tree::parse(markup, Source::Own, page)?)?;
    let styled = style(&tree, None, false, want, markup.len(), 0, cancel, page)?;
    let laid = lay(styled, measure, want, 0, cancel, page, None, None)?;
    Ok(Page {
        tree,
        markup: None,
        sheets: None,
        laid: Some(laid),
        rung: Rung::Own,
        notes: Notes::default(),
        budget: page.try_clone()?,
        witness: Witnessed::none("page"),
    })
}

/// What a relayout is given: the page's parts, and the old layout kept
/// beside the new one, or let go first.
pub struct Again {
    pub tree: BudgetShared<Tree>,
    pub markup: Option<BudgetShared<BudgetString>>,
    pub sheets: Option<BudgetShared<Sheets>>,
    pub rung: Rung,
    pub notes: Notes,
    pub budget: Budget,
    /// The layout shown, kept beside the new one when the window decided
    /// it fits; else given up with the request and dropped here first.
    pub old: Option<BudgetShared<Laid>>,
    pub keep: bool,
    pub want: Want,
    /// The page's inline pictures come by its last settle, laid at their
    /// size.
    pub pictures: Option<Set>,
}

/// What `again` must redo for `want` over a layout made for `was`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Redo {
    Nothing,
    Layout,
    Cascade,
}

pub fn redo(was: Want, want: Want) -> Redo {
    if was.width != want.width
        || was.scale != want.scale
        || was.zoom != want.zoom
        || was.styles != want.styles
        || was.dark != want.dark
    {
        Redo::Cascade
    } else if was.height != want.height || was.body != want.body || was.pictures != want.pictures {
        Redo::Layout
    } else {
        Redo::Nothing
    }
}

/// The declared bytes a relayout keeping `old` beside it must fit: the
/// tree, the styled document and output kept, and the new ones, each
/// predicted at the old one's size, an output growing as the viewport
/// narrows. Whether it fits the page term and the root's headroom.
pub fn fits_beside(old: &Laid, want: Want, headroom: usize) -> bool {
    let styled = old.styled();
    let held = Held {
        tree: styled.styled().charges().tree,
        styled: styled.bytes(),
        output: old.bytes(),
    };
    let cascade = redo(old.want, want) == Redo::Cascade;
    let narrower = old.want.width / want.width.max(1.0);
    beside(held, narrower, cascade, headroom)
}

/// What a page holds of the terms a relayout's prediction reads.
#[derive(Clone, Copy, Debug)]
struct Held {
    tree: usize,
    styled: usize,
    output: usize,
}

/// `fits_beside` over the bytes `held`, the old width over the new, and
/// whether the page is cascaded again.
fn beside(held: Held, narrower: f64, cascade: bool, headroom: usize) -> bool {
    let output = held.output as f64 * narrower.clamp(1.0, 64.0);
    let predicted = (output as usize).saturating_add(if cascade { held.styled } else { 0 });
    let total = held
        .tree
        .saturating_add(held.styled)
        .saturating_add(held.output)
        .saturating_add(predicted);
    total <= MAX_PAGE_BYTES && predicted <= headroom
}

/// A page laid out again for `again.want`. With the old layout kept, a
/// refusal returns it (the window keeps showing it); with it let go
/// first, the page steps down from rung 2.
pub fn again(again: Again, measure: &mut Measure, cancel: &AtomicBool) -> Result<Page, Refusal> {
    let Again {
        tree,
        markup,
        sheets,
        rung,
        mut notes,
        budget,
        old,
        keep,
        want,
        pictures,
    } = again;
    let page = &budget;
    let (old, kept, retained) = match old {
        Some(old) if keep => {
            let styled = old.styled().bytes();
            let output = old.bytes();
            (Some(old), styled, output)
        }
        old => {
            drop(old);
            (None, 0, 0)
        }
    };
    let was = old.as_ref().map(|old| old.want);
    let made = (|| {
        let input = markup.as_ref().map_or(0, |markup| markup.len());
        let source = tree.source();
        // A text page counts its text again when its face or scale moved.
        let (tree, shown) = match source {
            Source::Text
                if was.is_none_or(|was| {
                    was.scale != want.scale || was.zoom != want.zoom || was.body != want.body
                }) =>
            {
                fitted(tree.try_clone()?, notes.shown, want, measure, cancel, page)?
            }
            _ => (tree.try_clone()?, notes.shown),
        };
        let input = if source == Source::Text {
            node_text(&tree).len() + TEXT_PREFIX.len()
        } else {
            input
        };
        let reuse = old
            .as_ref()
            .filter(|old| {
                core::ptr::eq(old.tree(), &*tree)
                    && redo(old.want, want) != Redo::Cascade
                    && shown == notes.shown
            })
            .map(|old| old.styled_ref().try_clone())
            .transpose()?;
        let retained = if reuse.is_some() {
            retained
        } else {
            retained.saturating_add(kept)
        };
        let styled = match reuse {
            Some(styled) => styled,
            None => {
                let own = want.styles && rung == Rung::Own && source == Source::Markup;
                style(
                    &tree,
                    sheets.as_deref(),
                    own,
                    want,
                    input,
                    retained,
                    cancel,
                    page,
                )?
            }
        };
        let own = styled.own;
        let laid = lay(
            styled,
            measure,
            want,
            retained,
            cancel,
            page,
            pictures.as_ref(),
            old.as_deref(),
        )?;
        Ok::<_, Refusal>((tree, laid, shown, own))
    })();
    drop(old);
    match made {
        Ok((tree, laid, shown, own)) => {
            notes.shown = shown;
            if own {
                notes.omitted = omitted(&laid, sheets.as_ref());
            }
            Ok(Page {
                tree,
                markup,
                sheets,
                laid: Some(laid),
                rung,
                notes,
                budget,
                witness: Witnessed::none("page"),
            })
        }
        Err(Refusal::Cancelled) => Err(Refusal::Cancelled),
        Err(refusal) => {
            stopped(cancel, Step::Down)?;
            if keep {
                return Err(refusal);
            }
            let markup_source = tree.source() == Source::Markup;
            match (rung, markup) {
                (Rung::Own, markup) if markup_source => {
                    if let Refusal::Limit(name) = refusal {
                        notes.styles = Some(name);
                    }
                    drop(sheets);
                    user_agent(
                        tree,
                        markup,
                        notes,
                        want,
                        measure,
                        cancel,
                        page,
                        pictures.as_ref(),
                    )
                }
                (Rung::UserAgent, Some(markup)) => {
                    drop(sheets);
                    drop(tree);
                    extracted(markup, refusal, want, measure, cancel, page)
                }
                _ => Err(refusal),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
pub(crate) mod tests {
    use super::*;
    use crate::page::tests::WANT;
    use std::cell::{Cell, RefCell};
    use std::sync::OnceLock;
    use td_font::prose::{Metrics, Scale};

    /// Whether a hook sets the flag as a step's check reads it or once the
    /// check has passed, so that the next step's own reads see it first.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(super) enum When {
        At,
        After,
    }

    /// Where the flag is set: a step's check, when, and past how many of
    /// its earlier ones.
    type Hook = (Step, When, usize);

    thread_local! {
        /// The flag is set at this step's check, past this many of its
        /// earlier ones.
        static CANCEL: Cell<Option<Hook>> = const { Cell::new(None) };
        /// The steps whose check passed, in order.
        static PASSED: RefCell<Vec<Step>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn reach(cancel: &AtomicBool, step: Step, when: When) {
        if when == When::After {
            PASSED.with(|passed| passed.borrow_mut().push(step));
        }
        CANCEL.with(|hook| match hook.get() {
            Some((at, then, 0)) if at == step && then == when => {
                cancel.store(true, Ordering::SeqCst);
                hook.set(None);
            }
            Some((at, then, skip)) if at == step && then == when => {
                hook.set(Some((at, then, skip - 1)));
            }
            _ => {}
        });
    }

    /// `run` with the flag set at `step`'s check, past `skip` of them; the
    /// hook cleared after, whether it fired or not.
    fn cancelling<T>(step: Step, when: When, skip: usize, run: impl FnOnce() -> T) -> T {
        CANCEL.with(|hook| hook.set(Some((step, when, skip))));
        let out = run();
        CANCEL.with(|hook| hook.set(None));
        out
    }

    /// `run`, and the steps whose checks it passed.
    fn passing<T>(run: impl FnOnce() -> T) -> (T, Vec<Step>) {
        PASSED.with(|passed| passed.borrow_mut().clear());
        let out = run();
        (out, PASSED.with(|passed| passed.take()))
    }

    pub(crate) fn measure(want: Want) -> Measure {
        Measure::new(
            Metrics::with_budget_provider(None, Scale::new(want.scale).unwrap(), Budget::new),
            want.body,
        )
    }

    fn markup(page: &Budget, text: &str) -> BudgetShared<BudgetString> {
        BudgetShared::new(page, BudgetString::copy(page, text).unwrap()).unwrap()
    }

    pub(crate) fn made(text: &str, want: Want, page: &Budget) -> Result<Page, Refusal> {
        let cancel = AtomicBool::new(false);
        let scale = Scale::new(want.scale).unwrap();
        let mut metrics = Measure::from_data(None, scale, want.body, page);
        markup_page(markup(page, text), want, &mut metrics, &cancel, page)
    }

    #[test]
    fn live_updates_cannot_drop_the_displayed_snapshot_charge_on_fallback() {
        let page = Budget::new(64 << 20).unwrap();
        let text = "<p>measurement";
        let old = made(text, WANT, &page).unwrap();
        let cancel = AtomicBool::new(false);
        let measured = measure_beside(
            &old.tree,
            text.len(),
            MAX_PAGE_BYTES,
            None,
            WANT,
            &mut measure(WANT),
            &cancel,
            &page,
            || false,
            None,
        );
        assert!(matches!(measured, Err(Refusal::Limit("MAX_PAGE_BYTES"))));
        let displayed = styled_with_pictures(
            old.tree,
            old.markup,
            None,
            WANT,
            &mut measure(WANT),
            &cancel,
            &page,
            None,
            Some(MAX_PAGE_BYTES),
        );
        assert!(matches!(displayed, Err(Refusal::Limit("MAX_PAGE_BYTES"))));
    }

    #[test]
    fn a_measurement_deadline_after_cascade_never_enters_layout_or_fallback() {
        let page = Budget::new(256 << 20).unwrap();
        let text = "<p>measure";
        let doc = made(text, WANT, &page).unwrap();
        let entered = Cell::new(false);
        let (result, steps) = passing(|| {
            measure_layout(
                &doc.tree,
                text.len(),
                None,
                WANT,
                &mut measure(WANT),
                &AtomicBool::new(false),
                &page,
                || entered.replace(true),
                None,
            )
        });
        assert!(matches!(result, Err(Refusal::Cancelled)));
        assert_eq!(steps, [Step::Compile, Step::Cascade]);
    }

    #[test]
    fn transform_refresh_remeasures_script_text_before_replay() {
        let page = Budget::new(64 << 20).unwrap();
        let cancel = AtomicBool::new(false);
        for mode in ["none", "uppercase", "lowercase", "capitalize"] {
            let tree = |value| {
                let html =
                    format!("<p style='font-family:monospace;text-transform:{mode}'>{value}</p>");
                let doc = td_html::document::parse(&html).unwrap();
                BudgetShared::new(&page, Tree::from_snapshot(doc, &page).unwrap()).unwrap()
            };
            let mut measure = measure(WANT);
            let old = measure_layout(
                &tree("b"),
                80,
                None,
                WANT,
                &mut measure,
                &cancel,
                &page,
                || false,
                None,
            )
            .unwrap();
            let new = text_layout(&old, &tree("d"), &mut measure, &cancel)
                .unwrap()
                .unwrap();
            assert_eq!(
                core::ptr::eq(old.lines(), new.lines()),
                mode == "none",
                "{mode}"
            );
            let line = &new.lines()[0];
            let mut glyphs = String::new();
            assert!(crate::text::extents(
                &new,
                &mut measure,
                line,
                &line.fragments[0],
                |e| glyphs.push(e.shown)
            ));
            assert_eq!(
                glyphs,
                if matches!(mode, "uppercase" | "capitalize") {
                    "D"
                } else {
                    "d"
                }
            );
        }
    }

    #[test]
    fn css_controls_reuse_requires_a_cascade_independent_of_public_text() {
        let page = Budget::new(64 << 20).unwrap();
        for (selector, reuse) in [
            ("input:placeholder-shown", false),
            ("form:not(:has(> input:placeholder-shown))", false),
            ("form:has(input:disabled)", true),
            ("form:not(:is(:placeholder-shown))", false),
            ("input:required", true),
            ("input::placeholder", true),
        ] {
            let text = format!(
                "<style>{selector}{{padding:3px}}</style><form><input placeholder=hint></form>"
            );
            let doc = td_html::document::parse(&text).unwrap();
            let tree = Tree::from_snapshot_with_controls(doc, &page, |_| {
                Some(crate::controls::Public::Text(""))
            })
            .unwrap();
            let tree = BudgetShared::new(&page, tree).unwrap();
            let old = measure_layout(
                &tree,
                text.len(),
                None,
                WANT,
                &mut measure(WANT),
                &AtomicBool::new(false),
                &page,
                || false,
                None,
            )
            .unwrap();
            assert_eq!(old.can_refresh_controls(), reuse, "{selector}");
            assert_eq!(old.can_refresh_text(), reuse, "{selector}");
        }
    }

    #[test]
    fn control_only_publication_preserves_layers_defaults_and_identity() {
        use crate::controls::Public;
        let page = Budget::new(64 << 20).unwrap();
        let text = "<div style='position:relative;z-index:1'>text <span style='display:inline-block'>inside</span><input id=q value=default><input id=c type=checkbox><input id=p type=password><input id=f type=file><input id=a autocomplete=email></div>";
        let doc = td_html::document::parse(text).unwrap();
        let c = doc
            .nodes()
            .find(|(_, node)| {
                node.element()
                    .is_some_and(|element| element.attribute("id") == Some("c"))
            })
            .unwrap()
            .0;
        let tree = Tree::from_snapshot_with_controls(doc, &page, |id| {
            Some(if id == c {
                Public::Checkbox(false)
            } else {
                Public::Text("old")
            })
        })
        .unwrap();
        let tree = BudgetShared::new(&page, tree).unwrap();
        let cancel = AtomicBool::new(false);
        let q = tree.target("q").unwrap();
        let old = measure_layout(
            &tree,
            text.len(),
            None,
            WANT,
            &mut measure(WANT),
            &cancel,
            &page,
            || false,
            None,
        )
        .unwrap();
        assert!(old.can_refresh_controls());
        let updated = |id| {
            Some(if id == q {
                Public::Text("new\r\nline")
            } else {
                assert_eq!(id, c);
                Public::Checkbox(true)
            })
        };
        let before = page.used();
        assert!(control_page(&old, None, None, &cancel, |_| None).is_err());
        assert!(control_page(&old, None, None, &cancel, |_| Some(Public::Text("wrong"))).is_err());
        assert!(matches!(
            control_page(&old, None, None, &cancel, |id| {
                cancel.store(true, Ordering::SeqCst);
                updated(id)
            }),
            Err(Refusal::Cancelled)
        ));
        assert_eq!(page.used(), before);
        cancel.store(false, Ordering::SeqCst);
        let mut passed = false;
        for attempts in 0..64 {
            let memory = page
                .child_with_reservation_limit(32 << 20, attempts)
                .unwrap();
            let start = memory.used();
            match old.refresh_controls(&memory, |id| updated(id).map(|v| (v, true))) {
                Ok(laid) => {
                    drop(laid);
                    passed = true;
                }
                Err(error) => assert!(matches!(error, Error::Memory(_))),
            }
            assert_eq!(memory.used(), start);
            if passed {
                break;
            }
        }
        assert!(passed);
        let (result, steps) = passing(|| control_page(&old, None, None, &cancel, updated));
        assert!(steps.is_empty());
        let result = result.unwrap();
        let new = result.laid.unwrap();
        assert!(core::ptr::eq(&old.layout, &new.layout));
        assert!(core::ptr::eq(old.tree().document(), new.tree().document()));
        assert!(core::ptr::eq(old.styled().styled(), new.styled().styled()));
        assert_eq!(old.layer_count(), new.layer_count());
        assert_eq!(old.tree().public(q), Some(Public::Text("old")));
        assert_eq!(old.tree().public(c), Some(Public::Checkbox(false)));
        assert_eq!(new.tree().public(q), Some(Public::Text("newline")));
        assert_eq!(new.tree().public(c), Some(Public::Checkbox(true)));
        assert_eq!(new.tree().attribute(q, "value"), Some("default"));
        assert_eq!(new.tree().attribute(c, "checked"), None);
        for id in ["p", "f", "a"] {
            assert_eq!(new.tree().public(new.tree().target(id).unwrap()), None);
        }
    }

    #[test]
    fn canvas_publication_keeps_layers_and_returns_every_refused_reservation() {
        use crate::canvas::Canvas;
        let budget = Budget::new(64 << 20).unwrap();
        let text="<div style='position:relative;z-index:1'>text <span style='display:inline-block'>inside</span><canvas style='width:7px;height:5px'></canvas><img></div>";
        let doc = td_html::document::parse(text).unwrap();
        let read = |_| {
            Some(Canvas {
                width: 2,
                height: 2,
                revision: 1,
                rgba: &[255; 16],
            })
        };
        let tree = Tree::from_snapshot(doc, &budget)
            .unwrap()
            .with_canvases(&budget, None, 1024, |_| {
                Some(Canvas {
                    width: 2,
                    height: 2,
                    revision: 0,
                    rgba: &[],
                })
            })
            .unwrap();
        let tree = BudgetShared::new(&budget, tree).unwrap();
        let cancel = AtomicBool::new(false);
        let layout = |pictures| {
            measure_layout(
                &tree,
                text.len(),
                None,
                WANT,
                &mut measure(WANT),
                &cancel,
                &budget,
                || false,
                pictures,
            )
            .unwrap()
        };
        let image = tree
            .document()
            .nodes()
            .find(|(_, n)| n.element().is_some_and(|e| e.name == "img"))
            .unwrap()
            .0;
        let pictures = crate::inline::tests::set_of(image, &budget);
        assert!(!layout(Some(&pictures)).can_refit_canvases());
        let old = layout(None);
        assert!(old.layer_count() > 1 && old.styled().styled().has_nested_lines());
        let before = budget.used();
        assert!(matches!(
            canvas_page(&old, None, None, &cancel, 0, read),
            Err(Refusal::Limit("canvas fit"))
        ));
        assert!(matches!(
            canvas_page(&old, None, None, &cancel, 1024, |id| {
                cancel.store(true, Ordering::SeqCst);
                read(id)
            }),
            Err(Refusal::Cancelled)
        ));
        cancel.store(false, Ordering::SeqCst);
        assert_eq!(budget.used(), before);
        let mut accepted = false;
        for attempts in 0..64 {
            let memory = budget
                .child_with_reservation_limit(32 << 20, attempts)
                .unwrap();
            let used = memory.used();
            match old.refit_canvases(&memory, &cancel, 1024, read) {
                Ok(laid) => {
                    drop(laid);
                    accepted = true
                }
                Err(e) => assert!(matches!(e, Error::Memory(_) | Error::Limit("canvas fit"))),
            }
            assert_eq!(memory.used(), used);
            if accepted {
                break;
            }
        }
        assert!(accepted);
        let (updated, steps) = passing(|| canvas_page(&old, None, None, &cancel, 1024, read));
        assert!(steps.is_empty());
        let new = updated.unwrap().laid.unwrap();
        assert!(core::ptr::eq(&old.layout, &new.layout));
        assert_eq!(old.layer_count(), new.layer_count());
        assert!(old.fitted_by(0).is_none() && new.fitted_by(0).is_some());
    }

    #[test]
    fn publication_requires_the_exact_tree_and_no_more_pipeline_steps() {
        let budget = Budget::new(64 << 20).unwrap();
        let text = "<p>same content";
        let original = made(text, WANT, &budget).unwrap();
        let other = made(text, WANT, &budget).unwrap();
        let cancel = AtomicBool::new(false);
        let laid = original.laid.unwrap();
        assert!(matches!(
            measured_page(
                other.tree,
                laid.try_clone().unwrap(),
                other.markup,
                None,
                &cancel
            ),
            Err(Refusal::Limit(_))
        ));
        let (published, steps) =
            passing(|| measured_page(original.tree, laid, original.markup, None, &cancel));
        let page = published.unwrap();
        assert!(steps.is_empty());
        assert_eq!(page.rung, Rung::Own);
        assert_eq!(page.notes, original.notes);
    }

    #[test]
    fn a_page_is_laid_with_its_own_sheets() {
        let page = Budget::new(256 << 20).unwrap();
        let made = made("<style>p{margin:0}</style><p>a", WANT, &page).unwrap();
        assert_eq!(made.rung, Rung::Own);
        assert_eq!(made.notes, Notes::default());
        let laid = made.laid.unwrap();
        assert!(laid.styled().own);
    }

    #[test]
    fn a_refused_cascade_steps_down_to_the_user_agent_sheets() {
        let page = Budget::new(256 << 20).unwrap();
        // td-css refuses a set past its compiled rules; the page's
        // selectors are its.
        let mut sheet = String::new();
        for group in 0..3 {
            sheet.push_str("<style>");
            for n in 0..7000 {
                sheet.push_str(&format!(".c{group}x{n}{{color:red}}"));
            }
            sheet.push_str("</style>");
        }
        sheet.push_str("<p>text");
        let made = made(&sheet, WANT, &page).unwrap();
        assert_eq!(made.rung, Rung::UserAgent, "{:?}", made.notes);
        assert!(made.notes.styles.is_some());
    }

    /// `text` made with its gathered sheets, `data:` ones alone, under
    /// `page`.
    fn with_sheets(text: &str, page: &Budget) -> Result<Page, Refusal> {
        let cancel = AtomicBool::new(false);
        let parsed = parse(markup(page, text), WANT, &mut measure(WANT), &cancel, page)?;
        let Parsed::Tree { tree, markup } = parsed else {
            panic!("not a tree");
        };
        let url = td_url::Url::parse("https://example.org/").unwrap();
        let mut sheets = Sheets::new(&tree, &url, td_charset::Encoding::Utf8, page).unwrap();
        sheets.finish();
        let sheets = BudgetShared::new(page, sheets).unwrap();
        styled_page(
            tree,
            Some(markup),
            Some(sheets),
            WANT,
            &mut measure(WANT),
            &cancel,
            page,
        )
    }

    #[test]
    fn the_set_is_compiled_in_the_sheets_term_less_the_gathered_sheets() {
        let page = Budget::new(256 << 20).unwrap();
        let cancel = AtomicBool::new(false);
        let text = "<link rel=stylesheet href='data:text/css,p{margin:0}'><p>a";
        let parsed = parse(
            markup(&page, text),
            WANT,
            &mut measure(WANT),
            &cancel,
            &page,
        );
        let Ok(Parsed::Tree { tree, .. }) = parsed else {
            panic!("not a tree");
        };
        let url = td_url::Url::parse("https://example.org/").unwrap();
        let sheets = Sheets::new(&tree, &url, td_charset::Encoding::Utf8, &page).unwrap();
        assert!(sheets.bytes() > 0);
        let metadata = Budget::metadata_bytes();
        assert_eq!(
            terms(&page, Some(&sheets)).unwrap().limit(),
            memory::SHEETS - sheets.bytes() + metadata
        );
        assert_eq!(
            terms(&page, None).unwrap().limit(),
            memory::SHEETS + metadata
        );
    }

    #[test]
    fn rungs_two_and_three_let_the_gathered_sheets_go() {
        let page = Budget::new(256 << 20).unwrap();
        let link = "<link rel=stylesheet href='data:text/css,p{margin:0}'>";
        let own = with_sheets(&format!("{link}<p>a"), &page).unwrap();
        assert_eq!(own.rung, Rung::Own);
        assert!(own.sheets.is_some());
        // A set td-css refuses: rung 2, its sheets let go.
        let mut heavy = String::from(link);
        for group in 0..3 {
            heavy.push_str("<style>");
            for n in 0..7000 {
                heavy.push_str(&format!(".c{group}x{n}{{color:red}}"));
            }
            heavy.push_str("</style>");
        }
        heavy.push_str("<p>text");
        let made = with_sheets(&heavy, &page).unwrap();
        assert_eq!(made.rung, Rung::UserAgent);
        assert!(made.sheets.is_none());
        // A relayout stepping down from rung 1 lets them go too, to rung 2
        // and to rung 3.
        let text = format!("{link}{}", ladder());
        let made = with_sheets(&text, &page).unwrap();
        assert_eq!(made.rung, Rung::Own);
        assert!(made.sheets.is_some());
        let lo = 2 * Budget::metadata_bytes();
        for (rung, at_least) in [(Rung::UserAgent, 2), (Rung::Text, 1)] {
            let limit = least(lo, page.limit(), |limit| {
                let child = page.child(limit).unwrap();
                rank(&relaid(again_of(
                    &made,
                    Rung::Own,
                    None,
                    false,
                    WIDER,
                    &child,
                ))) >= at_least
            });
            let child = page.child(limit).unwrap();
            let relaid = relaid(again_of(&made, Rung::Own, None, false, WIDER, &child)).unwrap();
            assert_eq!(relaid.rung, rung);
            assert!(relaid.sheets.is_none(), "{rung:?}");
        }
    }

    #[test]
    fn a_refused_tree_is_laid_as_text() {
        let page = Budget::new(256 << 20).unwrap();
        let deep = format!("{}<p>deep text", "<div>".repeat(300));
        let made = made(&deep, WANT, &page).unwrap();
        assert_eq!(made.rung, Rung::Text);
        assert_eq!(made.notes.text, Some("MAX_DEPTH"));
        assert!(node_text(&made.tree).contains("deep text"));
    }

    #[test]
    fn a_cancelled_job_gives_nothing_and_returns_its_charges() {
        let page = Budget::new(256 << 20).unwrap();
        let used = page.used();
        let cancel = AtomicBool::new(true);
        let made = markup_page(
            markup(&page, "<p>x"),
            WANT,
            &mut measure(WANT),
            &cancel,
            &page,
        );
        assert_eq!(made.err(), Some(Refusal::Cancelled));
        assert_eq!(page.used(), used);
    }

    #[test]
    fn a_text_page_is_cut_by_the_lines_it_lays_at_the_least_width() {
        let page = Budget::new(512 << 20).unwrap();
        // 16 cells a line at 128 px: each 20-letter source line lays two.
        let line = "abcdefghijklmnopqrst\n";
        let text = line.repeat(MAX_TEXT_LINES / 2 + 10);
        let cancel = AtomicBool::new(false);
        let made = text_page(&text, WANT, &mut measure(WANT), &cancel, &page).unwrap();
        let shown = made.notes.shown.unwrap();
        assert_eq!(shown.of, MAX_TEXT_LINES / 2 + 10);
        assert!(shown.lines <= MAX_TEXT_LINES / 2, "{shown:?}");
        assert!(made.laid.unwrap().layout.line_count <= MAX_TEXT_LINES);
    }

    #[test]
    fn a_relayout_reuses_the_styles_for_a_height_or_a_face() {
        let page = Budget::new(256 << 20).unwrap();
        let made = made("<p>words to lay", WANT, &page).unwrap();
        let old = made.laid.unwrap();
        let cancel = AtomicBool::new(false);
        let taller = Want {
            height: 900.0,
            ..WANT
        };
        assert_eq!(redo(WANT, taller), Redo::Layout);
        assert_eq!(redo(WANT, Want { dark: true, ..WANT }), Redo::Cascade);
        assert_eq!(
            redo(
                WANT,
                Want {
                    width: 99.0,
                    ..WANT
                }
            ),
            Redo::Cascade
        );
        assert!(fits_beside(&old, taller, usize::MAX));
        assert!(!fits_beside(&old, taller, 0));
        let again = again(
            Again {
                tree: made.tree,
                markup: made.markup,
                sheets: made.sheets,
                rung: made.rung,
                notes: made.notes,
                budget: made.budget,
                old: Some(old.try_clone().unwrap()),
                keep: true,
                want: taller,
                pictures: None,
            },
            &mut Measure::from_data(None, Scale::new(taller.scale).unwrap(), taller.body, &page),
            &cancel,
        )
        .unwrap();
        let new = again.laid.unwrap();
        assert!(BudgetShared::ptr_eq(new.styled_ref(), old.styled_ref()));
        assert_eq!(new.want, taller);
    }

    fn rank(made: &Result<Page, Refusal>) -> u8 {
        match made {
            Err(_) => 0,
            Ok(page) => match page.rung {
                Rung::Text => 1,
                Rung::UserAgent => 2,
                Rung::Own => 3,
            },
        }
    }

    /// The least of `lo..=hi` at which `ok` holds, `ok` failing at `lo`.
    fn least(mut lo: usize, mut hi: usize, mut ok: impl FnMut(usize) -> bool) -> usize {
        assert!(!ok(lo), "{lo}");
        assert!(ok(hi), "{hi}");
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if ok(mid) {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        hi
    }

    /// `text` made in a child of a root holding its markup, limited to
    /// `limit` bytes.
    fn made_within(text: &str, limit: usize) -> (Result<Page, Refusal>, Budget) {
        let root = Budget::new(512 << 20).unwrap();
        let markup = markup(&root, text);
        let page = root.child(limit).unwrap();
        let cancel = AtomicBool::new(false);
        let made = markup_page(markup, WANT, &mut measure(WANT), &cancel, &page);
        (made, page)
    }

    /// A page each rung of whose ladder a lowered limit reaches: its own
    /// sheet costs more to compile than the user-agent sheets alone, and
    /// its elements more to parse and cascade than its text to lay.
    fn ladder() -> String {
        let mut text = String::from("<style>");
        for n in 0..2000 {
            text.push_str(&format!(".c{n}{{color:red}}"));
        }
        text.push_str("</style><p>some text");
        text.push_str(&"<i></i>".repeat(2000));
        text
    }

    /// The least page limits at which `ladder()` is laid as text, with the
    /// user-agent sheets and with its own (`rank` 1, 2 and 3).
    fn ladder_limits() -> [usize; 3] {
        static LIMITS: OnceLock<[usize; 3]> = OnceLock::new();
        *LIMITS.get_or_init(|| {
            let text = ladder();
            let mut limits = [0; 3];
            for (at, r) in limits.iter_mut().zip(1u8..) {
                *at = least(2 * Budget::metadata_bytes(), 64 << 20, |limit| {
                    rank(&made_within(&text, limit).0) >= r
                });
            }
            limits
        })
    }

    #[test]
    fn each_rung_is_reached_by_a_lowered_limit() {
        let text = ladder();
        let [as_text, user_agent, own] = ladder_limits();
        let empty = Budget::metadata_bytes();
        // Rung 4: nothing fits, not even the text.
        let (made, page) = made_within(&text, as_text - 1);
        assert!(matches!(made, Err(Refusal::Limit(_))), "{:?}", made.err());
        assert_eq!(page.used(), empty);
        // Rung 3, the tree refused.
        let (made, page) = made_within(&text, as_text);
        let page_made = made.unwrap();
        assert_eq!(page_made.rung, Rung::Text);
        assert_eq!(page_made.notes.text, Some("MAX_TREE_BYTES"));
        assert!(node_text(&page_made.tree).contains("some text"));
        drop(page_made);
        assert_eq!(page.used(), empty);
        // Rung 3, rung 2 refused: the tree parsed, both cascades not.
        let (made, page) = made_within(&text, user_agent - 1);
        let page_made = made.unwrap();
        assert_eq!(page_made.rung, Rung::Text);
        assert_eq!(page_made.notes.text, Some("memory"));
        drop(page_made);
        assert_eq!(page.used(), empty);
        // Rung 2: its own sheet refused, the user-agent sheets alone laid.
        let (made, page) = made_within(&text, user_agent);
        let page_made = made.unwrap();
        assert_eq!(page_made.rung, Rung::UserAgent);
        assert_eq!(page_made.notes.styles, Some("memory"));
        assert!(!page_made.laid.as_ref().unwrap().styled().own);
        drop(page_made);
        assert_eq!(page.used(), empty);
        // Rung 1. Each step's charge is shrunk to what the page keeps once
        // the step is done: its own sheet's compiled set, which alone
        // parts rung 1 from rung 2, and construction's index and scratch
        // are returned, and the page holds less than rung 2 needed.
        let (made, page) = made_within(&text, own);
        let page_made = made.unwrap();
        assert_eq!(page_made.rung, Rung::Own);
        assert_eq!(page_made.notes, Notes::default());
        assert!(page.used() < user_agent, "{} {user_agent}", page.used());
        drop(page_made);
        assert_eq!(page.used(), empty);
    }

    /// `text` made with `n` reservations admitted: its refusal, the steps
    /// of its first rung whose checks passed, and whether its page's
    /// charges were all returned once it was let go.
    fn reserved(text: &str, n: usize) -> (Option<Refusal>, Vec<Step>, bool) {
        let root = Budget::new(64 << 20).unwrap();
        let markup = markup(&root, text);
        let page = root.child_with_reservation_limit(64 << 20, n).unwrap();
        let used = page.used();
        let mut measure = measure(WANT);
        let cancel = AtomicBool::new(false);
        let (made, mut passed) =
            passing(|| markup_page(markup, WANT, &mut measure, &cancel, &page));
        let refused = made.err();
        let first = passed.iter().position(|&step| step == Step::Down);
        passed.truncate(first.unwrap_or(passed.len()));
        (refused, passed, page.used() == used)
    }

    #[test]
    fn each_steps_charge_refused_is_returned() {
        let text = "<style>p{margin:0}</style><p>a";
        let steps = [Step::Parse, Step::Compile, Step::Cascade, Step::Layout];
        let total = least(0, 1 << 20, |n| reserved(text, n).0.is_none());
        for (at, step) in steps.iter().enumerate() {
            // The least admission past which the step's check is reached:
            // one fewer refuses the last reservation of the step's own.
            let n = least(0, total, |n| reserved(text, n).1.contains(step));
            let (refused, passed, returned) = reserved(text, n - 1);
            assert_eq!(refused, Some(Refusal::Limit("memory")), "{step:?}");
            assert_eq!(passed, steps[..at], "{step:?}");
            assert!(returned, "{step:?}");
        }
        // Past the last check: the page's own handles.
        let (refused, passed, returned) = reserved(text, total - 1);
        assert_eq!(refused, Some(Refusal::Limit("memory")));
        assert_eq!(passed, steps);
        assert!(returned);
    }

    /// `text` made within `limit` with the flag set at a step's check, as
    /// `cancelling` says: the refusal, the steps whose checks passed, and
    /// whether the page's charges were all returned.
    fn cancelled(
        text: &str,
        limit: usize,
        (step, when, skip): Hook,
    ) -> (Option<Refusal>, Vec<Step>, bool) {
        let root = Budget::new(512 << 20).unwrap();
        let markup = markup(&root, text);
        let page = root.child(limit).unwrap();
        let used = page.used();
        let mut measure = measure(WANT);
        let cancel = AtomicBool::new(false);
        let (made, passed) = passing(|| {
            cancelling(step, when, skip, || {
                markup_page(markup, WANT, &mut measure, &cancel, &page)
            })
        });
        assert!(cancel.load(Ordering::SeqCst), "{step:?} {when:?} {skip}");
        let refused = made.err();
        (refused, passed, page.used() == used)
    }

    #[test]
    fn a_job_cancelled_at_each_step_gives_cancelled_and_returns_its_charges() {
        use Step::*;
        use When::*;
        let text = "<style>p{margin:0}</style><p>a";
        let cases: &[(Hook, &[Step])] = &[
            ((Parse, At, 0), &[]),
            ((Compile, At, 0), &[Parse]),
            ((Cascade, At, 0), &[Parse, Compile]),
            // After layout, before its result is taken.
            ((Layout, At, 0), &[Parse, Compile, Cascade]),
            // td-layout's own reads, as it cascades and as it lays out.
            ((Compile, After, 0), &[Parse, Compile]),
            ((Cascade, After, 0), &[Parse, Compile, Cascade]),
        ];
        for &(hook, steps) in cases {
            let (refused, passed, returned) = cancelled(text, 64 << 20, hook);
            assert_eq!(refused, Some(Refusal::Cancelled), "{hook:?}");
            assert_eq!(passed, steps, "{hook:?}");
            assert!(returned, "{hook:?}");
        }
        // Rung 3's extraction.
        let deep = format!("{}<p>deep text", "<div>".repeat(300));
        let (refused, passed, returned) = cancelled(&deep, 64 << 20, (Extract, At, 0));
        assert_eq!(refused, Some(Refusal::Cancelled));
        assert_eq!(passed, [Down]);
        assert!(returned);
        // A text page's parse and count.
        for (hook, steps) in [
            ((Parse, At, 0), &[][..]),
            ((Count, At, 0), &[Parse, Compile, Cascade]),
        ] {
            let page = Budget::new(64 << 20).unwrap();
            let used = page.used();
            let cancel = AtomicBool::new(false);
            let (made, passed) = passing(|| {
                cancelling(hook.0, hook.1, hook.2, || {
                    text_page("a\tb", WANT, &mut measure(WANT), &cancel, &page)
                })
            });
            assert_eq!(made.err(), Some(Refusal::Cancelled), "{hook:?}");
            assert_eq!(passed, steps, "{hook:?}");
            assert_eq!(page.used(), used);
        }
    }

    #[test]
    fn a_job_cancelled_between_rungs_does_not_step_down() {
        use Step::*;
        use When::*;
        // The tree refused: no extraction.
        let deep = format!("{}<p>deep text", "<div>".repeat(300));
        let (refused, passed, returned) = cancelled(&deep, 64 << 20, (Down, At, 0));
        assert_eq!(refused, Some(Refusal::Cancelled));
        assert!(passed.is_empty(), "{passed:?}");
        assert!(returned);
        // Within this limit its own sheet is refused, then the user-agent
        // sheets, and the page is laid as text (above): cancelled as rung 1
        // is refused, and as rung 2 is.
        let text = ladder();
        let limit = ladder_limits()[1] - 1;
        for skip in [0, 1] {
            let (refused, passed, returned) = cancelled(&text, limit, (Down, At, skip));
            assert_eq!(refused, Some(Refusal::Cancelled), "{skip}");
            assert_eq!(passed.iter().filter(|&&step| step == Down).count(), skip);
            assert!(passed.contains(&Parse) && !passed.contains(&Extract));
            assert!(returned, "{skip}");
        }
    }

    #[test]
    fn td_layouts_own_reads_of_the_flag_give_cancelled() {
        assert_eq!(Refusal::from(Error::Cancelled), Refusal::Cancelled);
        assert_eq!(
            Refusal::from(Error::Limit("MAX_NODES")),
            Refusal::Limit("MAX_NODES")
        );
        let page = Budget::new(64 << 20).unwrap();
        let tree = Tree::parse("<p>a", Source::Markup, &page).unwrap();
        let tree = BudgetShared::new(&page, tree).unwrap();
        let used = page.used();
        // The cascade reads the flag set once the compile's check passed;
        // its refusal is taken as cancelled, not as a limit to step down
        // from.
        let cancel = AtomicBool::new(false);
        let styled = cancelling(Step::Compile, When::After, 0, || {
            style(&tree, None, true, WANT, 4, 0, &cancel, &page)
        });
        assert_eq!(styled.err(), Some(Refusal::Cancelled));
        assert_eq!(page.used(), used);
        let cancel = AtomicBool::new(false);
        let styled = style(&tree, None, true, WANT, 4, 0, &cancel, &page).unwrap();
        cancel.store(true, Ordering::SeqCst);
        let laid = lay(
            styled,
            &mut measure(WANT),
            WANT,
            0,
            &cancel,
            &page,
            None,
            None,
        );
        assert_eq!(laid.err(), Some(Refusal::Cancelled));
        assert_eq!(page.used(), used);
    }

    /// `made`'s parts for a relayout at `want` on `rung`, in `budget`; the
    /// old layout given with it, kept or to be let go.
    pub(crate) fn again_of(
        made: &Page,
        rung: Rung,
        old: Option<BudgetShared<Laid>>,
        keep: bool,
        want: Want,
        budget: &Budget,
    ) -> Again {
        Again {
            tree: made.tree.try_clone().unwrap(),
            markup: made.markup.as_ref().map(|m| m.try_clone().unwrap()),
            sheets: made.sheets.as_ref().map(|s| s.try_clone().unwrap()),
            rung,
            notes: made.notes,
            budget: budget.try_clone().unwrap(),
            old,
            keep,
            want,
            pictures: None,
        }
    }

    pub(crate) fn relaid(again: Again) -> Result<Page, Refusal> {
        let want = again.want;
        let cancel = AtomicBool::new(false);
        super::again(again, &mut measure(want), &cancel)
    }

    const WIDER: Want = Want {
        width: 600.0,
        ..WANT
    };

    #[test]
    fn a_refused_relayout_kept_beside_keeps_the_old_layout() {
        let root = Budget::new(512 << 20).unwrap();
        let made = made(&ladder(), WANT, &root).unwrap();
        assert_eq!(made.rung, Rung::Own);
        let old = made.laid.as_ref().unwrap();
        // A lowered limit for the relayout's own charges at which its own
        // sheet is refused and the user-agent sheets alone fit: let go
        // first, the page steps down to rung 2 there.
        let lo = 2 * Budget::metadata_bytes();
        let limit = least(lo, 64 << 20, |limit| {
            let child = root.child(limit).unwrap();
            rank(&relaid(again_of(
                &made,
                Rung::Own,
                None,
                false,
                WIDER,
                &child,
            ))) >= 2
        });
        let child = root.child(limit).unwrap();
        let down = relaid(again_of(&made, Rung::Own, None, false, WIDER, &child)).unwrap();
        assert_eq!(down.rung, Rung::UserAgent);
        assert_eq!(down.notes.styles, Some("memory"));
        drop(down);
        // Kept beside: refused, with no step down, the old layout intact.
        let used = root.used();
        let child = root.child(limit).unwrap();
        let kept = Some(old.try_clone().unwrap());
        let refused = relaid(again_of(&made, Rung::Own, kept, true, WIDER, &child));
        assert_eq!(refused.err(), Some(Refusal::Limit("memory")));
        drop(child);
        assert_eq!(root.used(), used);
        assert_eq!(old.want, WANT);
        assert!(old.styled().own);
        assert!(old.layout.line_count > 0);
        // Cancelled as it was refused.
        let child = root.child(limit).unwrap();
        let kept = Some(old.try_clone().unwrap());
        let cancel = AtomicBool::new(false);
        let refused = cancelling(Step::Down, When::At, 0, || {
            again(
                again_of(&made, Rung::Own, kept, true, WIDER, &child),
                &mut measure(WIDER),
                &cancel,
            )
        });
        assert_eq!(refused.err(), Some(Refusal::Cancelled));
    }

    #[test]
    fn a_let_go_relayout_steps_down_from_the_user_agent_sheets_to_text() {
        let (made, _) = made_within(&ladder(), ladder_limits()[1]);
        let mut made = made.unwrap();
        assert_eq!(made.rung, Rung::UserAgent);
        // The window gives up the layout with the request.
        drop(made.laid.take());
        let page = made.budget.try_clone().unwrap();
        let lo = 2 * Budget::metadata_bytes();
        let limit = least(lo, page.limit(), |limit| {
            let child = page.child(limit).unwrap();
            rank(&relaid(again_of(
                &made, made.rung, None, false, WIDER, &child,
            ))) >= 1
        });
        let child = page.child(limit).unwrap();
        let text = relaid(again_of(&made, made.rung, None, false, WIDER, &child)).unwrap();
        assert_eq!(text.rung, Rung::Text);
        assert_eq!(text.notes.text, Some("memory"));
        assert!(node_text(&text.tree).contains("some text"));
        // Cancelled as rung 2 is refused: no text.
        let child = page.child(limit).unwrap();
        let cancel = AtomicBool::new(false);
        let refused = cancelling(Step::Down, When::At, 0, || {
            again(
                again_of(&made, made.rung, None, false, WIDER, &child),
                &mut measure(WIDER),
                &cancel,
            )
        });
        assert_eq!(refused.err(), Some(Refusal::Cancelled));
    }

    #[test]
    fn a_refused_relayout_of_a_text_page_has_no_rung_below() {
        let root = Budget::new(64 << 20).unwrap();
        let cancel = AtomicBool::new(false);
        let made = text_page("some text", WANT, &mut measure(WANT), &cancel, &root).unwrap();
        let child = root.child(2 * Budget::metadata_bytes()).unwrap();
        let refused = relaid(again_of(&made, made.rung, None, false, WIDER, &child));
        assert_eq!(refused.err(), Some(Refusal::Limit("memory")));
    }

    #[test]
    fn a_relayout_that_does_not_fit_beside_lets_the_old_layout_go_first() {
        // Many lines and few elements: the output outweighs the cascade.
        let text = format!("<p>{}", "word ".repeat(20_000));
        let lo = 2 * Budget::metadata_bytes();
        let limit = least(lo, 64 << 20, |limit| {
            rank(&made_within(&text, limit).0) >= 3
        });
        let (made, page) = made_within(&text, limit);
        let mut made = made.unwrap();
        let taller = Want {
            height: 900.0,
            ..WANT
        };
        let headroom = page.limit() - page.used();
        let old = made.laid.take().unwrap();
        assert!(!fits_beside(&old, taller, headroom));
        // Kept beside, as a mutant forcing it would: refused.
        let kept = Some(old.try_clone().unwrap());
        let refused = relaid(again_of(&made, made.rung, kept, true, taller, &page));
        assert_eq!(refused.err(), Some(Refusal::Limit("memory")));
        // Let go first: laid.
        let again = relaid(again_of(&made, made.rung, Some(old), false, taller, &page)).unwrap();
        assert_eq!(again.rung, Rung::Own);
        assert_eq!(again.laid.unwrap().want, taller);
    }

    #[test]
    fn the_prediction_reads_the_width_the_cascade_and_the_headroom() {
        let held = Held {
            tree: 10,
            styled: 20,
            output: 30,
        };
        assert!(beside(held, 1.0, false, 30));
        assert!(!beside(held, 1.0, false, 29));
        // Narrower, the output grows with the ratio; wider, it does not
        // shrink; at most 64 times.
        assert!(beside(held, 2.0, false, 60));
        assert!(!beside(held, 2.0, false, 59));
        assert!(!beside(held, 0.5, false, 29));
        assert!(beside(held, 1000.0, false, 30 * 64));
        assert!(!beside(held, 1000.0, false, 30 * 64 - 1));
        // Cascading again predicts a styled document too.
        assert!(beside(held, 1.0, true, 50));
        assert!(!beside(held, 1.0, true, 49));
        // Within the page term: the tree, the old styled document and
        // output and the prediction.
        let full = Held {
            tree: MAX_PAGE_BYTES - 80,
            ..held
        };
        assert!(beside(full, 1.0, false, usize::MAX));
        let past = Held {
            tree: MAX_PAGE_BYTES - 79,
            ..held
        };
        assert!(!beside(past, 1.0, false, usize::MAX));
    }

    /// The host measurement of styled pages (td-web/DESIGN.md, "Measuring and checking"): each
    /// `.html` file under `$TD_WEB_CORPUS` (fetched into scratch, never
    /// committed) and synthetic shapes made, styled and laid on the cell,
    /// then laid again at another width and painted whole; times and the
    /// page budget's peak printed.
    #[test]
    #[ignore = "host measurement: TD_WEB_CORPUS, release build"]
    fn measure_pages() {
        use std::time::Instant;
        let mut pages: Vec<(String, String)> = Vec::new();
        if let Some(dir) = std::env::var_os("TD_WEB_CORPUS") {
            let mut names: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().is_some_and(|e| e == "html"))
                .collect();
            names.sort();
            for path in names {
                let bytes = std::fs::read(&path).unwrap();
                let text = String::from_utf8_lossy(&bytes);
                // td-web's `MAX_MARKUP`: the most of a page it parses.
                let cut = text.floor_char_boundary(2 << 20);
                pages.push((path.display().to_string(), text[..cut].to_string()));
            }
        }
        let paragraphs = "<p>abcdefghijklmnop".repeat((2 << 20) / 19);
        pages.push(("2 MiB of sixteen-letter paragraphs".into(), paragraphs));
        let mut hostile = String::from("<style>");
        for n in 0..5000 {
            hostile.push_str(&format!(":not(.c{n}) {{ margin: 0 }}"));
        }
        hostile.push_str("</style>");
        hostile.push_str(&"<p>text".repeat(5000));
        pages.push((
            "5,000 universal :not() rules, 5,000 paragraphs".into(),
            hostile,
        ));
        for (name, text) in pages {
            let page = Budget::new(memory::PAGES).unwrap();
            let cancel = AtomicBool::new(false);
            let started = Instant::now();
            let made = markup_page(
                markup(&page, &text),
                WANT,
                &mut measure(WANT),
                &cancel,
                &page,
            );
            let first = started.elapsed();
            let Ok(made) = made else {
                println!("{name}: refused {:?}", made.err());
                continue;
            };
            if let Some(limit) = made.notes.styles.or(made.notes.text) {
                println!("{name}: stepped down by {limit}");
            }
            let peak = page.used();
            let wider = Want {
                width: 1200.0,
                ..WANT
            };
            let old = made.laid.as_ref().unwrap().try_clone().unwrap();
            let started = Instant::now();
            let again = again(
                Again {
                    tree: made.tree.try_clone().unwrap(),
                    markup: made.markup.as_ref().map(|m| m.try_clone().unwrap()),
                    sheets: made.sheets.as_ref().map(|s| s.try_clone().unwrap()),
                    rung: made.rung,
                    notes: made.notes,
                    budget: page.try_clone().unwrap(),
                    old: Some(old),
                    keep: true,
                    want: wider,
                    pictures: None,
                },
                &mut measure(wider),
                &cancel,
            );
            let relaid = started.elapsed();
            let laid = made.laid.unwrap();
            let memory = Budget::new(64 << 20).unwrap();
            let mut scratch = crate::paint::Scratch::new(&memory);
            let pane = td_pixels::Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1200,
            };
            let frame = crate::paint::Frame {
                pane,
                x: 0,
                y: 0,
                scale: 1,
                zoom: Default::default(),
                fixed: (0, 0),
            };
            let started = Instant::now();
            let mut draws = 0usize;
            let painted = crate::paint::paint(
                &laid,
                &mut measure(WANT),
                &frame,
                pane,
                &crate::paint::Marks::default(),
                &mut scratch,
                &mut |_| draws += 1,
            );
            let paint = started.elapsed();
            use crate::paint::stream::{self, Encoder, Request};
            let mut output = td_alloc::BudgetVec::filled(&memory, 16 + 33 * draws, 0u8).unwrap();
            let mut encoder = Encoder::new(&mut output, 1).unwrap();
            crate::paint::paint(
                &laid,
                &mut measure(WANT),
                &frame,
                pane,
                &crate::paint::Marks::default(),
                &mut scratch,
                &mut |draw| encoder.draw(draw),
            );
            let bytes = encoder.finish().unwrap();
            let req = Request {
                ticket: 1,
                surface: td_draw::Surface::new(1920, 1200, td_font::prose::Scale::default())
                    .unwrap(),
                pane,
                damage: pane,
            };
            let mut count = 0;
            assert_eq!(
                stream::replay(bytes, req, |_| false, |_| count += 1),
                Ok(draws)
            );
            assert_eq!(count, draws);
            println!("{name} stream {} bytes", bytes.len());
            println!(
                "{name}: rung {:?}, {} lines, made {first:?}, relaid {relaid:?} ({}), \
                 painted {paint:?} ({draws} draws, cut {}), page peak {:.1} MiB, \
                 page_bytes {:.1} MiB",
                made.rung,
                laid.layout.line_count,
                if again.is_ok() { "ok" } else { "refused" },
                painted.cut,
                peak as f64 / 1048576.0,
                laid.layout.page_bytes as f64 / 1048576.0,
            );
        }
    }

    /// A picture painted for its very box, in its pixels over 2, 4 or 8
    /// rounded up, is drawn at that factor with no copy; one painted for
    /// another box, for none, decoded, or of that size on one side only
    /// is copied, fitted to the box exactly.
    #[test]
    fn a_picture_painted_for_its_box_over_a_factor_is_drawn_at_it() {
        use crate::inline::{Inline, Shown};
        use crate::memory::Resident;
        use td_alloc::BudgetVec;
        use td_pixels::Fitted;
        let root = Budget::new(512 << 20).unwrap();
        let made = made("<img src=/a.svg width=99 height=49>", WANT, &root).unwrap();
        let node = made.tree.pictures()[0];
        let term = Budget::new(16 << 20).unwrap();
        let picture = |(width, height): (usize, usize)| {
            let bgra = [1, 2, 3, 255].repeat(width * height);
            let charge = term.charge(bgra.len()).unwrap();
            let capacity = bgra.capacity();
            Resident::new(
                Fitted {
                    width,
                    height,
                    bgra,
                },
                charge,
                capacity,
            )
            .unwrap()
        };
        let painted = |size, for_box: Option<(usize, usize)>| {
            let inline = Inline::painted(picture(size), (99.0, 49.0), None);
            match for_box {
                Some(laid) => inline.with_box(laid),
                None => inline,
            }
        };
        for (inline, factor) in [
            (painted((50, 25), Some((99, 49))), Some(2)),
            (painted((25, 13), Some((99, 49))), Some(4)),
            (painted((13, 7), Some((99, 49))), Some(8)),
            (painted((50, 25), Some((99, 50))), None),
            (painted((50, 25), None), None),
            (painted((50, 24), Some((99, 49))), None),
            (Inline::new(picture((50, 25)), (50, 25), None), None),
        ] {
            let mut shown = BudgetVec::new(&term).unwrap();
            shown
                .try_push(Shown::new(node, BudgetShared::new(&term, inline).unwrap()))
                .unwrap();
            let set = Set::new(shown, &term, 32 << 20).unwrap();
            let want = Want {
                pictures: 1,
                ..WIDER
            };
            let page = relaid(Again {
                pictures: Some(set),
                ..again_of(&made, Rung::Own, None, false, want, &root)
            })
            .unwrap();
            let laid = page.laid.as_ref().unwrap();
            assert_eq!(laid.fits().next().map(|(_, w, h)| (w, h)), Some((99, 49)));
            assert_eq!(laid.factor(node.index()), factor);
            assert_eq!(laid.copies(), usize::from(factor.is_none()));
        }
    }

    #[test]
    fn object_fit_svg_repaint_uses_fitted_size_even_on_a_refused_copy() {
        use crate::inline::{Inline, Shown};
        use crate::memory::Resident;
        use td_alloc::BudgetVec;
        use td_pixels::Fitted;
        let root = Budget::new(512 << 20).unwrap();
        let made = made(
            "<img src=/a.svg style='width:80px;height:40px;object-fit:cover'>",
            WANT,
            &root,
        )
        .unwrap();
        let node = made.tree.pictures()[0];
        let term = Budget::new(16 << 20).unwrap();
        let draw = |side: usize, natural: (f64, f64), work: u64| {
            let image = Fitted::transparent(&term, side, side).unwrap();
            let bytes = image.bgra.capacity();
            let picture = Resident::new(image, term.charge(bytes).unwrap(), bytes).unwrap();
            let inline = Inline::painted(picture, natural, None).with_box((side, side));
            let mut shown = BudgetVec::new(&term).unwrap();
            shown
                .try_push(Shown::new(node, BudgetShared::new(&term, inline).unwrap()))
                .unwrap();
            let want = Want {
                pictures: 1,
                ..WIDER
            };
            relaid(Again {
                pictures: Some(Set::new(shown, &term, work).unwrap()),
                ..again_of(&made, Rung::Own, None, false, want, &root)
            })
            .unwrap()
            .laid
            .unwrap()
        };
        let initial = draw(21, (20.0, 20.0), 0);
        assert!(initial.refused(node));
        let target = initial.laid_box(node).unwrap();
        assert_eq!(target, (80, 80));
        assert_eq!(initial.laid_size(node), Some((80.0, 80.0)));
        let repainted = draw(target.0, (20.0, 20.0), 0);
        assert_eq!(repainted.laid_box(node), Some(target));
        assert_eq!(repainted.fit_box(node), Some((80, 40)));
        assert_eq!(repainted.laid_size(node), Some((80.0, 80.0)));
        assert_eq!(repainted.copies(), 0);
        assert_eq!(repainted.factor(node.index()), Some(1));
        let huge = draw(1, (60_000_000.0, 1.0 / 64.0), 0);
        assert!(huge.refused(node));
        assert_eq!(huge.laid_box(node), None);
        assert_eq!(huge.laid_size(node), None);
    }

    /// Past td-ui's bounds, a picture painted for its box at the copy's
    /// factor or a halving of it, twice, four or eight times the factor,
    /// is drawn at that with no copy: a 20000 px box's copy is at 3, and
    /// one painted at 6, a halving short of room, is drawn at 6.
    #[test]
    fn a_picture_painted_for_its_box_at_a_halving_of_its_factor_is_drawn_at_it() {
        use crate::inline::{Inline, Shown};
        use crate::memory::Resident;
        use td_alloc::BudgetVec;
        use td_pixels::Fitted;
        let root = Budget::new(512 << 20).unwrap();
        let made = made("<img src=/a.svg width=20000 height=10>", WANT, &root).unwrap();
        let node = made.tree.pictures()[0];
        let term = Budget::new(16 << 20).unwrap();
        assert_eq!(crate::page::copy_factor(20000, 10, &term), 3);
        for (size, factor) in [
            ((6667, 4), Some(3)),
            ((3334, 2), Some(6)),
            ((1667, 1), Some(12)),
            ((834, 1), Some(24)),
            ((3333, 2), None),
        ] {
            let bgra = [1, 2, 3, 255].repeat(size.0 * size.1);
            let charge = term.charge(bgra.len()).unwrap();
            let capacity = bgra.capacity();
            let picture = Resident::new(
                Fitted {
                    width: size.0,
                    height: size.1,
                    bgra,
                },
                charge,
                capacity,
            )
            .unwrap();
            let inline = Inline::painted(picture, (20000.0, 10.0), None).with_box((20000, 10));
            let mut shown = BudgetVec::new(&term).unwrap();
            shown
                .try_push(Shown::new(node, BudgetShared::new(&term, inline).unwrap()))
                .unwrap();
            let want = Want {
                pictures: 1,
                ..WIDER
            };
            let page = relaid(Again {
                pictures: Some(Set::new(shown, &term, 32 << 20).unwrap()),
                ..again_of(&made, Rung::Own, None, false, want, &root)
            })
            .unwrap();
            let laid = page.laid.as_ref().unwrap();
            assert_eq!(laid.fit_box(node), Some((20000, 10)), "{size:?}");
            assert_eq!(laid.factor(node.index()), factor, "{size:?}");
            assert_eq!(laid.copies(), usize::from(factor.is_none()), "{size:?}");
        }
    }

    /// Pictures whose copies were refused are found by node, though the
    /// inline boxes are fitted before the block-level ones whatever their
    /// order: each its box, its placeholder drawn, and counted in the
    /// layout's bytes.
    #[test]
    fn refused_pictures_are_found_by_node_out_of_fitting_order() {
        use crate::inline::{Inline, Shown};
        use crate::memory::Resident;
        use td_alloc::BudgetVec;
        use td_pixels::Fitted;
        let root = Budget::new(512 << 20).unwrap();
        let text = "<img src=/a.png width=30 height=9 style=display:block>\
                    <img src=/b.png width=31 height=9>";
        let made = made(text, WANT, &root).unwrap();
        let nodes = made.tree.pictures();
        let (block, inline) = (nodes[0], nodes[1]);
        assert!(block.index() < inline.index());
        let term = Budget::new(16 << 20).unwrap();
        let mut shown = BudgetVec::new(&term).unwrap();
        for node in [block, inline] {
            let bgra = [1, 2, 3, 255].repeat(6);
            let charge = term.charge(bgra.len()).unwrap();
            let capacity = bgra.capacity();
            let picture = Resident::new(
                Fitted {
                    width: 3,
                    height: 2,
                    bgra,
                },
                charge,
                capacity,
            )
            .unwrap();
            let inline = Inline::new(picture, (3, 2), None);
            shown
                .try_push(Shown::new(node, BudgetShared::new(&term, inline).unwrap()))
                .unwrap();
        }
        let laid_with = |pictures, count| {
            let want = Want {
                pictures: count,
                ..WIDER
            };
            relaid(Again {
                pictures,
                ..again_of(&made, Rung::Own, None, false, want, &root)
            })
            .unwrap()
            .laid
            .unwrap()
        };
        // No work for a copy: both refused.
        let laid = laid_with(Some(Set::new(shown, &term, 0).unwrap()), 2);
        assert_eq!((laid.short(), laid.copies()), (2, 0));
        assert!(laid.refused(block) && laid.refused(inline));
        assert_eq!(laid.laid_box(block), Some((30, 9)));
        assert_eq!(laid.laid_box(inline), Some((31, 9)));
        assert_eq!(laid.laid_size(inline), Some((31.0, 9.0)));
        assert_eq!(laid.fit_box(block), None);
        let none = laid_with(None, 2);
        assert!(laid.short_bytes() >= 2 * 24);
        assert_eq!(laid.bytes() - none.bytes(), laid.short_bytes());
    }

    /// A relayout shares the old layout's copy for a box of the same size
    /// only when it lays the same picture there: another, decoded, a
    /// first painting, one painted for another box or one painted for
    /// this box at 1/16, is copied anew, in its own pixels, and shared
    /// by its own next layout.
    #[test]
    fn a_copy_is_shared_only_with_its_own_picture() {
        use crate::inline::{Inline, Shown};
        use crate::memory::Resident;
        use td_alloc::BudgetVec;
        use td_pixels::Fitted;
        let root = Budget::new(512 << 20).unwrap();
        let made = made("<img src=/a.png width=30 height=9>", WANT, &root).unwrap();
        let node = made.tree.pictures()[0];
        let term = Budget::new(16 << 20).unwrap();
        let picture = |(width, height): (usize, usize), pixel: [u8; 4]| {
            let bgra = pixel.repeat(width * height);
            let charge = term.charge(bgra.len()).unwrap();
            let capacity = bgra.capacity();
            Resident::new(
                Fitted {
                    width,
                    height,
                    bgra,
                },
                charge,
                capacity,
            )
            .unwrap()
        };
        let shared = |inline| BudgetShared::new(&term, inline).unwrap();
        let want = Want {
            pictures: 1,
            ..WIDER
        };
        let laid_with = |inline: &BudgetShared<Inline>, old: Option<BudgetShared<Laid>>| {
            let mut shown = BudgetVec::new(&term).unwrap();
            shown
                .try_push(Shown::new(node, inline.try_clone().unwrap()))
                .unwrap();
            // Kept: one let go first shares nothing.
            let keep = old.is_some();
            let page = relaid(Again {
                pictures: Some(Set::new(shown, &term, 32 << 20).unwrap()),
                ..again_of(&made, Rung::Own, old, keep, want, &root)
            })
            .unwrap();
            page.laid.unwrap()
        };
        let copy_of = |laid: &Laid| laid.fit_copy(node.index()).unwrap().try_clone().unwrap();
        let (red, green) = ([0, 0, 255, 255], [0, 255, 0, 255]);
        let first = shared(Inline::new(picture((4, 4), red), (4, 4), None));
        let old = laid_with(&first, None);
        assert_eq!(old.fit_box(node), Some((30, 9)));
        let kept = copy_of(&old);
        assert_eq!(&kept.fitted().bgra[..4], &red);
        let painted = |size, for_box: Option<(usize, usize)>| {
            let inline = Inline::painted(picture(size, green), (30.0, 9.0), None);
            match for_box {
                Some(laid) => inline.with_box(laid),
                None => inline,
            }
        };
        for (name, other) in [
            ("decoded", Inline::new(picture((4, 4), green), (4, 4), None)),
            ("first painting", painted((4, 4), None)),
            ("another box", painted((16, 5), Some((31, 9)))),
            ("this box at 1/16", painted((2, 1), Some((30, 9)))),
        ] {
            let other = shared(other);
            let laid = laid_with(&other, Some(old.try_clone().unwrap()));
            assert_eq!(laid.copies(), 1, "{name}");
            let copy = copy_of(&laid);
            assert!(!BudgetShared::ptr_eq(&copy, &kept), "{name}");
            assert_eq!(copy.fitted().width, 30, "{name}");
            assert_eq!(&copy.fitted().bgra[..4], &green, "{name}");
            // Its own next layout, made as a caller's relayout makes one,
            // shares it.
            let again = laid_with(&other, Some(laid));
            assert!(BudgetShared::ptr_eq(&copy_of(&again), &copy), "{name}");
        }
        let again = laid_with(&first, Some(old));
        assert!(BudgetShared::ptr_eq(&copy_of(&again), &kept));
    }

    /// A relayout stepped down to the user-agent sheets lays the
    /// pictures it was given, and says so; rung 3's text says it lays
    /// none.
    #[test]
    fn a_relayout_stepped_down_lays_its_pictures() {
        let root = Budget::new(512 << 20).unwrap();
        let text = format!("{}<img src=/a.png width=9 height=6>", ladder());
        let made = made(&text, WANT, &root).unwrap();
        assert_eq!(made.rung, Rung::Own);
        let node = made.tree.pictures()[0];
        let term = Budget::new(16 << 20).unwrap();
        let want = Want {
            pictures: 1,
            ..WIDER
        };
        let relaid_within = |limit: usize| {
            let child = root.child(limit).unwrap();
            relaid(Again {
                pictures: Some(crate::inline::tests::set_of(node, &term)),
                ..again_of(&made, Rung::Own, None, false, want, &child)
            })
        };
        let lo = 2 * Budget::metadata_bytes();
        let limit = least(lo, 64 << 20, |limit| rank(&relaid_within(limit)) >= 2);
        let down = relaid_within(limit).unwrap();
        assert_eq!(down.rung, Rung::UserAgent);
        let laid = down.laid.as_ref().unwrap();
        assert_eq!(laid.want.pictures, 1);
        assert!(laid.fitted(node).is_some());
        drop(down);
        let limit = least(lo, limit, |limit| rank(&relaid_within(limit)) >= 1);
        let text = relaid_within(limit).unwrap();
        assert_eq!(text.rung, Rung::Text);
        assert_eq!(text.laid.as_ref().unwrap().want.pictures, 0);
    }

    /// td-web's own markup is a page of its own, its links laid with
    /// their `href`s as written; past `MAX_OWN_MARKUP` it is refused.
    #[test]
    fn own_markup_is_laid_as_a_page_of_its_own() {
        let page = Budget::new(256 << 20).unwrap();
        let never = AtomicBool::new(false);
        let markup = "<!doctype html><title>History</title><h1>History</h1>\
                      <ul><li><a href=\"https://example.org/a?b=1&amp;c\">A</a></ul>";
        let made = own_markup_page(markup, WANT, &mut measure(WANT), &never, &page).unwrap();
        assert_eq!(made.rung, Rung::Own);
        assert_eq!(made.tree.source(), Source::Own);
        let laid = made.laid.as_ref().unwrap();
        let &(link, _) = laid.links().first().unwrap();
        assert_eq!(laid.tree().href(link), Some("https://example.org/a?b=1&c"));
        let past = "x".repeat(tree::MAX_OWN_MARKUP + 1);
        assert!(matches!(
            own_markup_page(&past, WANT, &mut measure(WANT), &never, &page),
            Err(Refusal::Limit("own markup"))
        ));
    }
}
