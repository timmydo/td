//! A page's style sheets gathered (td-web/DESIGN.md §10, "Subresources"): its
//! `style` elements and `<link rel=stylesheet>`s in tree order, each
//! sheet's `@import`s at its head, fetched sheets decoded as they arrive
//! and `data:` ones at once, all on the render thread; and the order the
//! cascade takes them in, an import standing at its rule's place with the
//! media lists of its chain.

use crate::charset;
use crate::tree::{Sheet, Tree};
use td_alloc::{Budget, BudgetError, BudgetShared, BudgetString, BudgetVec, Scratch};
use td_charset::sniff;
use td_charset::{Decoder, Encoding};
use td_css::cascade::ImportScope;
use td_html::document::NodeId;
use td_url::{AddressError, Reference, Url, BROWSER};

/// The most sheets a page links and imports, `data:` ones among them: as
/// many as td-css sets, beside the two of its own.
pub const MAX_SHEET_FETCHES: usize = td_css::cascade::MAX_SHEETS - 2;
/// How deep imports nest: a sheet a page links or holds is at depth
/// zero, what it imports at one.
pub const MAX_IMPORT_DEPTH: u8 = 4;
/// The most bytes of a sheet's text, decoded: td-css's per-input bound,
/// asked of the service as a fetched sheet's limit.
pub const MAX_SHEET: usize = td_css::MAX_INPUT_BYTES;
/// What a sheet asks for.
pub const ACCEPT: &str = "text/css,*/*;q=0.1";
/// The most bytes of text a page's fetched and `data:` sheets and its
/// imports' media lists hold together: td-css's bound for a set.
pub const MAX_TEXTS: usize = td_css::cascade::MAX_STYLE_BYTES;
/// The chain of media lists a sheet applies under: its `<link>`'s or
/// `<style>`'s, then each import's on the way to it.
const MAX_CHAIN: usize = MAX_IMPORT_DEPTH as usize + 1;

type Held = BudgetShared<BudgetString>;

/// Where a sheet's text is.
enum Text {
    /// A `style` element's, in the tree.
    Element(NodeId),
    /// A fetched or `data:` sheet's, decoded.
    Own(Held),
}

/// A sheet's own media list.
enum Media {
    None,
    /// The `media` attribute of a `style` or `link` element.
    Attribute(NodeId),
    /// An import's media, layer and position in its parent.
    Import {
        list: Option<Held>,
        layer: Option<Held>,
        ordinal: u32,
    },
}

enum State {
    /// To be fetched.
    Wanted,
    /// Being fetched.
    Asked,
    /// Its text, and the encoding its imports are decoded with by
    /// default.
    Ready { text: Text, encoding: Encoding },
    /// Not applied, and counted in the tally.
    Dropped,
}

struct Entry {
    /// The `link` or `style` element it is, at the top.
    node: Option<NodeId>,
    /// The sheet that imports it, by index.
    parent: Option<u32>,
    depth: u8,
    media: Media,
    /// The URL it is fetched from, as text, in the sheets term.
    url: Option<Held>,
    /// The final URL after a redirect. Without one the request URL
    /// is also the base for imports and resources.
    answered: Option<Held>,
    state: State,
    /// Had from another site than the page's, or imported by one that
    /// was: the caller's to say, and what it is fetched with.
    foreign: bool,
}

impl Entry {
    fn settled(&self) -> Result<Self, BudgetError> {
        let shared = |s: &Option<Held>| s.as_ref().map(BudgetShared::try_clone).transpose();
        let state = match &self.state {
            State::Ready { text, encoding } => State::Ready {
                text: match text {
                    Text::Own(s) => Text::Own(s.try_clone()?),
                    Text::Element(id) => Text::Element(*id),
                },
                encoding: *encoding,
            },
            State::Dropped => State::Dropped,
            State::Wanted | State::Asked => return Err(BudgetError::Limit),
        };
        let media = match &self.media {
            Media::None => Media::None,
            Media::Attribute(id) => Media::Attribute(*id),
            Media::Import {
                list,
                layer,
                ordinal,
            } => Media::Import {
                list: shared(list)?,
                layer: shared(layer)?,
                ordinal: *ordinal,
            },
        };
        Ok(Self {
            node: self.node,
            parent: self.parent,
            depth: self.depth,
            media,
            url: shared(&self.url)?,
            answered: shared(&self.answered)?,
            state,
            foreign: self.foreign,
        })
    }

    /// A dropped request no longer needs room in the URL budget.
    fn discard(&mut self) -> bool {
        if !matches!(self.state, State::Wanted | State::Asked) {
            return false;
        }
        self.state = State::Dropped;
        self.url = None;
        self.answered = None;
        true
    }
}

/// What became of the sheets a page linked and imported but did not
/// apply, for the status row.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Tally {
    /// Fetched and refused: a failed fetch, an answer other than `2xx`,
    /// a type not `text/css`, mixed content, an address td-web does not
    /// fetch, a URL past `MAX_URL`, a `data:` URL that is not CSS or
    /// does not decode.
    pub failed: usize,
    /// Left out: past `MAX_SHEET_FETCHES`, `MAX_IMPORT_DEPTH` or the
    /// bytes, an import of a sheet importing it, or an import naming
    /// `supports()`, which td-css does not apply.
    pub skipped: usize,
    /// Asked for or still to be, and not come by `STYLE_WAIT`.
    pub late: usize,
}

impl Tally {
    /// The sheets not applied but those that came late.
    pub fn not_applied(self) -> usize {
        self.failed.saturating_add(self.skipped)
    }
}

/// Why a sheet asked for was not taken.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refused {
    Failed,
    Skipped,
}

/// The most entries a page's sheets make: one for each sheet linked or
/// imported, and one for each `style` element importing, which is made
/// only with a sheet it imports taken.
const MAX_ENTRIES: usize = 2 * MAX_SHEET_FETCHES;
/// The longest URL a sheet is fetched from, as text.
pub const MAX_URL: usize = BROWSER.max_bytes();
/// Shared by all requests and their redirects, independently of the
/// size allowed for one address.
const MAX_URL_BYTES: usize = 248 << 10;
/// Entries, requests, redirect answers and budget metadata.
const BOOKKEEPING: usize = MAX_ENTRIES * core::mem::size_of::<Entry>()
    + MAX_SHEET_FETCHES * core::mem::size_of::<u32>()
    + MAX_URL_BYTES
    + 4 * 1024;
/// The most a page's sheets hold, of the sheets term: their text and
/// their bookkeeping.
pub const MAX_HELD: usize = MAX_TEXTS + BOOKKEEPING;

/// How a page with script has its sheets asked for.
#[derive(Clone, Copy, Debug)]
pub struct Scripted {
    /// Its `style` elements' imports are asked for.
    pub inline_imports: bool,
    /// An `http` sheet is asked for over `https`.
    pub upgrades: bool,
}

/// A page's sheets as they are gathered: an entry for each sheet linked
/// or imported and each `style` element that imports, in the order they
/// were found; the page's other `style` elements are its tree's. In
/// cascade order through `each`.
pub struct Sheets {
    entries: BudgetVec<Entry>,
    /// The entries an import made, in the order they were found.
    imports: BudgetVec<u32>,
    /// What the entries, the fetched and `data:` sheets' text and URLs
    /// and the imports' media lists are held in, the sheets term's: at
    /// most `MAX_TEXTS` of text beside `BOOKKEEPING`.
    texts: Budget,
    /// The part of the sheets term shared by all retained URLs.
    urls: Budget,
    /// URL resolution scratch and decoding scratch for data URLs.
    page: Budget,
    /// The page's encoding: a linked sheet's by default.
    encoding: Encoding,
    /// The page is `https`: an `http` sheet under it is mixed content.
    https: bool,
    /// A page with script: no `data:` sheet is taken.
    scripted: Option<Scripted>,
    /// The sheets linked and imported so far.
    taken: usize,
    tally: Tally,
}

impl Sheets {
    /// Whether `tree` names a sheet to gather: a `link`, or a `style`
    /// element that imports. A page that names none holds no `Sheets`.
    pub fn needed(tree: &Tree) -> bool {
        tree.sheets().iter().any(|&id| match tree.sheet(id) {
            Some(Sheet::Linked { .. }) => true,
            Some(Sheet::Inline { text, .. }) => {
                imports_in(text, tree.sheet_memory()) > 0 || unapplied_in(text) > 0
            }
            None => false,
        })
    }

    /// The sheets `tree` names, its `style` elements' imports found and
    /// its `data:` sheets decoded: `url` is the page's, `encoding` its
    /// text's. What is to be fetched is `wanted`.
    pub fn new(
        tree: &Tree,
        url: &Url,
        encoding: Encoding,
        page: &Budget,
    ) -> Result<Self, BudgetError> {
        Self::collect(tree, url, encoding, page, None)
    }

    /// Collect links and imports to be fetched only. A scripted host
    /// checks every URL against its policy before fetching, including
    /// redirects.
    pub fn for_script(
        tree: &Tree,
        url: &Url,
        encoding: Encoding,
        page: &Budget,
        scripted: Scripted,
    ) -> Result<Self, BudgetError> {
        Self::collect(tree, url, encoding, page, Some(scripted))
    }

    /// Equality of all inputs taken from a snapshot during collection.
    pub fn same_sources(old: &Tree, new: &Tree) -> bool {
        old.sheets().len() == new.sheets().len() && Self::preserves_sources(old, new)
    }

    /// Inserting sheets leaves the earlier inputs in relative order.
    /// A new link in the head can precede older sheets in the body.
    pub fn preserves_sources(old: &Tree, new: &Tree) -> bool {
        let mut nodes = new.sheets().iter();
        old.same_base(new)
            && old.sheets().iter().all(|&id| {
                nodes.any(|&next| next == id)
                    && old.sheet(id) == new.sheet(id)
                    && ["integrity", "crossorigin"]
                        .iter()
                        .all(|name| old.attribute(id, name) == new.attribute(id, name))
            })
    }

    /// A private continuation for a scripted page. The published
    /// snapshot stays immutable. Both spend the original sheet and
    /// address budgets, sharing all retained strings and entry indices.
    pub fn continued(&self) -> Result<Self, BudgetError> {
        if self.scripted.is_none() || self.unsettled() {
            return Err(BudgetError::Limit);
        }
        let mut entries = td_alloc::BudgetVec::with_capacity(&self.texts, MAX_ENTRIES)?;
        let mut imports = td_alloc::BudgetVec::with_capacity(&self.texts, MAX_SHEET_FETCHES)?;
        for entry in self.entries.iter() {
            entries.try_push(entry.settled()?)?;
        }
        for &index in self.imports.iter() {
            imports.try_push(index)?;
        }
        Ok(Self {
            entries,
            imports,
            texts: self.texts.try_clone()?,
            urls: self.urls.try_clone()?,
            page: self.page.try_clone()?,
            encoding: self.encoding,
            https: self.https,
            scripted: self.scripted,
            taken: self.taken,
            tally: self.tally,
        })
    }

    /// Add a new link from a snapshot preserving earlier inputs. Returns
    /// its entry for the caller to track across imports and redirects.
    pub fn append_link(
        &mut self,
        tree: &Tree,
        id: NodeId,
        url: &Url,
    ) -> Result<Option<usize>, BudgetError> {
        let Some(Sheet::Linked { href, media }) = tree.sheet(id) else {
            return Ok(None);
        };
        if self.scripted.is_none() || self.unsettled() {
            return Err(BudgetError::Limit);
        }
        let mut scratch = Scratch::new(&self.page)?;
        let base = tree.base(url, &mut scratch)?;
        let at = self.entries.len();
        let media = if media.is_some() {
            Media::Attribute(id)
        } else {
            Media::None
        };
        self.take(
            Some(id),
            None,
            0,
            media,
            href,
            Some(base.as_ref()),
            self.encoding,
        )?;
        Ok((self.entries.len() > at).then_some(at))
    }

    fn collect(
        tree: &Tree,
        url: &Url,
        encoding: Encoding,
        page: &Budget,
        scripted: Option<Scripted>,
    ) -> Result<Self, BudgetError> {
        let mut scratch = Scratch::new(page)?;
        let base = tree.base(url, &mut scratch)?;
        let base = base.as_ref();
        let texts = page.child(MAX_HELD.saturating_add(Budget::metadata_bytes()))?;
        let mut sheets = Self {
            entries: td_alloc::BudgetVec::with_capacity(&texts, MAX_ENTRIES)?,
            imports: td_alloc::BudgetVec::with_capacity(&texts, MAX_SHEET_FETCHES)?,
            scripted,
            urls: texts.child(MAX_URL_BYTES.saturating_add(Budget::metadata_bytes()))?,
            texts,
            page: page.try_clone()?,
            encoding,
            https: url.https,
            taken: 0,
            tally: Tally::default(),
        };
        for &id in tree.sheets() {
            let media = match tree.attribute(id, "media") {
                Some(_) => Media::Attribute(id),
                None => Media::None,
            };
            match tree.sheet(id) {
                // One that imports nothing is read from the tree.
                Some(Sheet::Inline { text, .. }) if imports_in(text, page) > 0 => {
                    if scripted.is_some_and(|s| !s.inline_imports) {
                        sheets.tally.skipped += imports_in(text, page) + unapplied_in(text);
                        continue;
                    }
                    // Past the count, read from the tree, its imports
                    // left out.
                    let made = (sheets.taken < MAX_SHEET_FETCHES)
                        .then(|| {
                            sheets
                                .add(Some(id), None, 0, media, None, State::Asked)
                                .ok()
                        })
                        .flatten();
                    let Some(at) = made else {
                        sheets.tally.skipped += imports_in(text, page) + unapplied_in(text);
                        continue;
                    };
                    sheets.imports_of(at, 0, text, Some(base), encoding)?;
                    sheets.settle(
                        at,
                        State::Ready {
                            text: Text::Element(id),
                            encoding,
                        },
                    );
                }
                Some(Sheet::Linked { href, .. }) => {
                    sheets.take(Some(id), None, 0, media, href, Some(base), encoding)?;
                }
                // Read from the tree, its imports td-css does not apply
                // counted.
                Some(Sheet::Inline { text, .. }) => sheets.tally.skipped += unapplied_in(text),
                None => {}
            }
        }
        Ok(sheets)
    }

    fn add(
        &mut self,
        node: Option<NodeId>,
        parent: Option<u32>,
        depth: u8,
        media: Media,
        url: Option<Held>,
        state: State,
    ) -> Result<u32, BudgetError> {
        // Within the reservation, never grown.
        if self.entries.len() >= MAX_ENTRIES {
            return Err(BudgetError::Limit);
        }
        let at = u32::try_from(self.entries.len()).map_err(|_| BudgetError::Limit)?;
        // An import of a foreign sheet is foreign, a `data:` one too.
        let foreign = parent
            .and_then(|parent| self.entries.get(parent as usize))
            .is_some_and(|parent| parent.foreign);
        self.entries.try_push(Entry {
            node,
            parent,
            depth,
            media,
            url,
            state,
            foreign,
            answered: None,
        })?;
        if parent.is_some() {
            self.imports.try_push(at)?;
        }
        Ok(at)
    }

    fn settle(&mut self, at: u32, state: State) {
        if let Some(entry) = self.entries.get_mut(at as usize) {
            entry.state = state;
        }
    }

    fn refuse(&mut self, why: Refused) {
        match why {
            Refused::Failed => self.tally.failed += 1,
            Refused::Skipped => self.tally.skipped += 1,
        }
    }

    /// Whether `url` is the URL of `parent` or of a sheet importing it.
    fn cycle(&self, parent: Option<u32>, url: &str) -> bool {
        let mut at = parent;
        while let Some(index) = at {
            let Some(entry) = self.entries.get(index as usize) else {
                return false;
            };
            if entry.url.as_deref().map(BudgetString::as_str) == Some(url) {
                return true;
            }
            at = entry.parent;
        }
        false
    }

    /// A linked or imported sheet, `href` as written: a `data:` one
    /// decoded at once, another to be fetched, joined against `base`
    /// (none: only an absolute URL is taken), or refused.
    #[allow(clippy::too_many_arguments)]
    fn take(
        &mut self,
        node: Option<NodeId>,
        parent: Option<u32>,
        depth: u8,
        media: Media,
        href: &str,
        base: Option<&Url>,
        encoding: Encoding,
    ) -> Result<(), BudgetError> {
        if self.taken >= MAX_SHEET_FETCHES {
            self.refuse(Refused::Skipped);
            return Ok(());
        }
        self.taken += 1;
        let data = (self.scripted.is_none())
            .then(|| data_url(href, &self.page))
            .flatten();
        if let Some(data) = data {
            let data = match data {
                Ok(Some(data)) if data.css => data,
                // Not CSS, or not decoded.
                Ok(_) => {
                    self.refuse(Refused::Failed);
                    return Ok(());
                }
                Err(_) => {
                    self.refuse(Refused::Skipped);
                    return Ok(());
                }
            };
            let label = data.label.as_ref().map(charset::Label::as_bytes);
            let Ok(at) = self.add(node, parent, depth, media, None, State::Asked) else {
                self.refuse(Refused::Skipped);
                return Ok(());
            };
            return self.decoded(at, depth, &data.bytes, label, None, encoding);
        }
        let text = match self.request_url(base, href) {
            Ok(text) => text,
            Err(why) => {
                self.refuse(why);
                return Ok(());
            }
        };
        if self.cycle(parent, &text)
            || self
                .add(node, parent, depth, media, Some(text), State::Wanted)
                .is_err()
        {
            self.refuse(Refused::Skipped);
        }
        Ok(())
    }

    fn request_url(&self, base: Option<&Url>, href: &str) -> Result<Held, Refused> {
        let mut scratch = Scratch::new(&self.page).map_err(|_| Refused::Skipped)?;
        let supply = |size| scratch.buffer(size, td_alloc::string_with_capacity_in);
        let reference = match base {
            Some(base) => BROWSER.resolve(base, href, supply),
            None => BROWSER
                .parse(href.trim_matches(|c: char| c <= ' '), supply)
                .map(|url| Reference::Fetch {
                    url,
                    fragment: None,
                }),
        };
        let url = match reference {
            Ok(Reference::Fetch { url, .. }) => url,
            Err(AddressError::Storage) => return Err(Refused::Skipped),
            Ok(Reference::Other { .. }) | Err(_) => return Err(Refused::Failed),
        };
        let url = if self.scripted.is_some_and(|s| s.upgrades) {
            url.upgraded()
        } else {
            url
        };
        if self.https && !url.https {
            return Err(Refused::Failed);
        }
        self.keep_url(&url)
    }

    fn keep_url(&self, url: &Url) -> Result<Held, Refused> {
        let length = url
            .origin()
            .len()
            .saturating_add(url.path_and_query().len());
        if length > MAX_URL {
            return Err(Refused::Failed);
        }
        let mut text = td_alloc::BudgetString::with_capacity(&self.urls, length)
            .map_err(|_| Refused::Skipped)?;
        text.push_str_within_capacity(url.origin())
            .map_err(|_| Refused::Skipped)?;
        text.push_str_within_capacity(url.path_and_query())
            .map_err(|_| Refused::Skipped)?;
        BudgetShared::new(&self.texts, text).map_err(|_| Refused::Skipped)
    }

    /// The imports at the head of sheet `at`'s `text`, each taken in turn.
    fn imports_of(
        &mut self,
        at: u32,
        depth: u8,
        text: &str,
        base: Option<&Url>,
        encoding: Encoding,
    ) -> Result<(), BudgetError> {
        let mut rest = text;
        let mut next = 0;
        while let Some((import, after)) = next_import(rest, rest.len() == text.len()) {
            let ordinal = next;
            next += 1;
            rest = after;
            let import = match import {
                Prelude::Import(import) => import,
                Prelude::Unapplied => {
                    self.refuse(Refused::Skipped);
                    continue;
                }
                Prelude::Malformed => continue,
            };
            if let Some(name) = import.layer.filter(|name| !name.is_empty()) {
                match td_css::cascade::valid_layer_name(name, &self.page) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(_) => {
                        self.refuse(Refused::Skipped);
                        continue;
                    }
                }
            }
            // Counted before anything of it is copied.
            if depth >= MAX_IMPORT_DEPTH || self.taken >= MAX_SHEET_FETCHES {
                self.refuse(Refused::Skipped);
                continue;
            }
            let keep =
                |s: &str| BudgetShared::new(&self.texts, BudgetString::copy(&self.texts, s)?);
            let (Ok(list), Ok(layer)) = (
                (!import.media.is_empty())
                    .then_some(import.media)
                    .map(keep)
                    .transpose(),
                import.layer.map(keep).transpose(),
            ) else {
                self.refuse(Refused::Skipped);
                continue;
            };
            let media = Media::Import {
                list,
                layer,
                ordinal,
            };
            let Ok(href) = unescape(import.url, &self.texts) else {
                self.refuse(Refused::Skipped);
                continue;
            };
            self.take(None, Some(at), depth + 1, media, &href, base, encoding)?;
        }
        Ok(())
    }

    /// `body` decoded as sheet `at`'s text and its imports taken; one past
    /// the bounds left out.
    fn decoded(
        &mut self,
        at: u32,
        depth: u8,
        body: &[u8],
        label: Option<&[u8]>,
        base: Option<&Url>,
        environment: Encoding,
    ) -> Result<(), BudgetError> {
        let Ok(Some((text, encoding))) = css_text(body, label, environment, &self.texts) else {
            self.refused(at as usize, Refused::Skipped);
            return Ok(());
        };
        let Ok(text) = BudgetShared::new(&self.texts, text) else {
            self.refused(at as usize, Refused::Skipped);
            return Ok(());
        };
        self.imports_of(at, depth, &text, base, encoding)?;
        self.settle(
            at,
            State::Ready {
                text: Text::Own(text),
                encoding,
            },
        );
        Ok(())
    }

    /// The first sheet still to be fetched, and its URL's text.
    pub fn wanted(&self) -> Option<(usize, &str)> {
        self.entries
            .iter()
            .enumerate()
            .find(|(_, entry)| matches!(entry.state, State::Wanted))
            .and_then(|(at, entry)| Some((at, entry.url.as_ref()?.as_str())))
    }

    /// Sheet `at` was had from another site than the page's: it and every
    /// sheet it imports are foreign. Said before its `arrived`.
    pub fn foreign(&mut self, at: usize) {
        if let Some(entry) = self.entries.get_mut(at) {
            entry.foreign = true;
        }
    }

    /// Whether sheet `at` is foreign: had from another site than the
    /// page's, or imported, at any depth, by one that was.
    pub fn is_foreign(&self, at: usize) -> bool {
        self.entries.get(at).is_some_and(|entry| entry.foreign)
    }

    /// The `link` sheet `at` is, whose attributes say how it is fetched;
    /// none for an import.
    pub fn link(&self, at: usize) -> Option<NodeId> {
        self.entries.get(at)?.node
    }

    /// Sheet `at` is being fetched.
    pub fn asked(&mut self, at: usize) {
        if let Some(entry) = self.entries.get_mut(at) {
            if matches!(entry.state, State::Wanted) {
                entry.state = State::Asked;
            }
        }
    }

    /// Sheet `at` was not had, and why.
    pub fn refused(&mut self, at: usize, why: Refused) {
        if self.entries.get_mut(at).is_some_and(Entry::discard) {
            self.refuse(why);
        }
    }

    /// Sheet `at` came from `answered` as `body`, `content_type` its
    /// type: decoded, its imports taken.
    pub fn arrived(
        &mut self,
        at: usize,
        answered: &Url,
        content_type: Option<&str>,
        body: &[u8],
    ) -> Result<(), BudgetError> {
        let Some(entry) = self.entries.get(at) else {
            return Ok(());
        };
        if !matches!(entry.state, State::Wanted | State::Asked) {
            return Ok(());
        }
        let depth = entry.depth;
        // A linked sheet's default is the page's encoding, an imported
        // one's the sheet importing it (CSS Syntax §3.2).
        let environment = entry
            .parent
            .and_then(|parent| match self.entries.get(parent as usize)?.state {
                State::Ready { encoding, .. } => Some(encoding),
                _ => None,
            })
            .unwrap_or(self.encoding);
        let label = content_type.and_then(charset::label);
        let label = label.as_ref().map(charset::Label::as_bytes);
        if entry
            .url
            .as_ref()
            .and_then(|s| s.strip_prefix(answered.origin()))
            != Some(answered.path_and_query())
        {
            let kept = match self.keep_url(answered) {
                Ok(kept) => kept,
                Err(why) => {
                    self.refused(at, why);
                    return Ok(());
                }
            };
            if let Some(entry) = self.entries.get_mut(at) {
                entry.answered = Some(kept);
            }
        }
        let at = u32::try_from(at).map_err(|_| BudgetError::Limit)?;
        self.decoded(at, depth, body, label, Some(answered), environment)
    }

    /// The URL sheet `at` answered from, after redirects: what the URLs
    /// in it are joined against. None for a `data:` sheet, which has no
    /// URL to join against, or one not come.
    pub fn answered(&self, at: usize) -> Option<&str> {
        let entry = self.entries.get(at)?;
        if !matches!(entry.state, State::Ready { .. }) {
            return None;
        }
        entry
            .answered
            .as_deref()
            .or(entry.url.as_deref())
            .map(BudgetString::as_str)
    }

    /// Whether a sheet is still to be fetched or being fetched.
    pub fn unsettled(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry.state, State::Wanted | State::Asked))
    }

    /// The sheets not yet come are late.
    pub fn finish(&mut self) {
        let mut late = 0usize;
        for entry in self.entries.iter_mut() {
            if entry.discard() {
                late += 1;
            }
        }
        self.tally.late = self.tally.late.saturating_add(late);
    }

    /// Each of the page's own sheets in cascade order, `tree`'s `style`
    /// elements and `link`s in tree order with each sheet's imports before
    /// it, given to `visit` with its chain of media lists.
    pub fn each<'a, E>(
        &'a self,
        tree: &'a Tree,
        mut visit: impl FnMut(Given<'a>) -> Result<(), E>,
    ) -> Result<(), E> {
        // A newly added link can precede earlier entries. Keep the
        // entry indices used by imports and relative resource URLs.
        let mut indices = [0u32; MAX_ENTRIES];
        let mut count = 0;
        let roots = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.parent.is_none());
        for (slot, (at, _)) in indices.iter_mut().zip(roots) {
            *slot = at as u32;
            count += 1;
        }
        let indices = indices.get_mut(..count).unwrap_or_default();
        let entry = |&index: &u32| {
            self.entries
                .get(index as usize)
                .map(|e| (index as usize, e))
        };
        indices
            .sort_unstable_by_key(|i| entry(i).and_then(|(_, e)| e.node).map(|id| tree.rank(id)));
        let mut tops = indices.iter().filter_map(entry).peekable();
        for &id in tree.sheets() {
            if let Some(&(at, _)) = tops.peek().filter(|(_, entry)| entry.node == Some(id)) {
                tops.next();
                self.emit(tree, at, 0, &mut visit)?;
                continue;
            }
            if let Some(Sheet::Inline { text, media }) = tree.sheet(id) {
                visit(Given::inline(text, media))?;
            }
        }
        Ok(())
    }

    /// Sheet `at`'s imports, each before its own, then `at`'s.
    fn emit<'a, E>(
        &'a self,
        tree: &'a Tree,
        at: usize,
        depth: u8,
        visit: &mut impl FnMut(Given<'a>) -> Result<(), E>,
    ) -> Result<(), E> {
        if depth <= MAX_IMPORT_DEPTH {
            for &child in self.imports.iter() {
                let mine = self
                    .entries
                    .get(child as usize)
                    .is_some_and(|entry| entry.parent.map(|p| p as usize) == Some(at));
                if mine {
                    self.emit(tree, child as usize, depth + 1, visit)?;
                }
            }
        }
        let Some(entry) = self.entries.get(at) else {
            return Ok(());
        };
        let (text, own) = match &entry.state {
            State::Ready {
                text: Text::Element(id),
                ..
            } => match tree.sheet(*id) {
                Some(Sheet::Inline { text, .. }) => (text, None),
                _ => return Ok(()),
            },
            State::Ready {
                text: Text::Own(text),
                ..
            } => (text.as_str(), u32::try_from(at).ok()),
            _ => return Ok(()),
        };
        let mut given = Given {
            text,
            lists: [""; MAX_CHAIN],
            scopes: [ImportScope {
                parent: 0,
                child: 0,
                ordinal: 0,
                layer: None,
            }; MAX_IMPORT_DEPTH as usize],
            scope_count: 0,
            count: 0,
            number: Some(at as u32),
            entry: own,
        };
        // Innermost first, then turned about.
        let mut child = at as u32;
        let mut on = Some(entry);
        while let Some(entry) = on {
            let list = match &entry.media {
                Media::None => None,
                Media::Attribute(id) => tree.attribute(*id, "media"),
                Media::Import {
                    list,
                    layer,
                    ordinal,
                } => {
                    if let (Some(parent), Some(slot)) =
                        (entry.parent, given.scopes.get_mut(given.scope_count))
                    {
                        *slot = ImportScope {
                            parent,
                            child,
                            ordinal: *ordinal,
                            layer: layer.as_deref().map(BudgetString::as_str),
                        };
                        given.scope_count += 1;
                        child = parent;
                    }
                    list.as_deref().map(BudgetString::as_str)
                }
            };
            if let Some(list) = list {
                if let Some(slot) = given.lists.get_mut(given.count) {
                    *slot = list;
                    given.count += 1;
                }
            }
            on = entry
                .parent
                .and_then(|parent| self.entries.get(parent as usize));
        }
        if let Some(chain) = given.lists.get_mut(..given.count) {
            chain.reverse();
        }
        if let Some(scopes) = given.scopes.get_mut(..given.scope_count) {
            scopes.reverse();
        }
        visit(given)
    }

    /// The sheets linked and imported. For tests and measurements.
    pub fn taken(&self) -> usize {
        self.taken
    }

    /// What became of the sheets not applied.
    pub fn tally(&self) -> Tally {
        self.tally
    }

    /// The bytes they hold, which the sheets term counts.
    pub fn bytes(&self) -> usize {
        self.texts.used()
    }

    /// The fetched and `data:` sheets' text.
    pub fn texts(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().filter_map(|entry| match &entry.state {
            State::Ready {
                text: Text::Own(text),
                ..
            } => Some(text.as_str()),
            _ => None,
        })
    }
}

/// One of the page's own sheets as the cascade takes it: its text and
/// its chain of media lists, outermost first.
#[derive(Clone, Copy, Debug)]
pub struct Given<'a> {
    pub text: &'a str,
    lists: [&'a str; MAX_CHAIN],
    scopes: [ImportScope<'a>; MAX_IMPORT_DEPTH as usize],
    scope_count: usize,
    pub(crate) number: Option<u32>,
    count: usize,
    /// The gathered sheet it is, by index, whose URL its own URLs are
    /// joined against; none for a `style` element's, joined against
    /// the document's base.
    pub entry: Option<u32>,
}

impl<'a> Given<'a> {
    /// A sheet under at most one media list: a `style` element's.
    pub fn inline(text: &'a str, media: Option<&'a str>) -> Self {
        let mut given = Self {
            text,
            lists: [""; MAX_CHAIN],
            scopes: [ImportScope {
                parent: 0,
                child: 0,
                ordinal: 0,
                layer: None,
            }; MAX_IMPORT_DEPTH as usize],
            scope_count: 0,
            count: 0,
            number: None,
            entry: None,
        };
        if let (Some(media), Some(slot)) = (media, given.lists.first_mut()) {
            *slot = media;
            given.count = 1;
        }
        given
    }

    pub(crate) fn imports(&self) -> &[ImportScope<'a>] {
        self.scopes.get(..self.scope_count).unwrap_or_default()
    }

    pub fn lists(&self) -> &[&'a str] {
        self.lists.get(..self.count).unwrap_or_default()
    }

    /// The bytes td-css counts it as: its text and each media list, a
    /// list at least one.
    pub fn bytes(&self) -> usize {
        let own = self.imports().iter().fold(self.text.len(), |sum, scope| {
            sum.saturating_add(scope.layer.map_or(0, str::len))
        });
        self.lists()
            .iter()
            .fold(own, |sum, list| sum.saturating_add(list.len().max(1)))
    }
}

/// An `@import` at a sheet's head.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Import<'a> {
    /// Its URL as written, escapes not yet undone.
    url: &'a str,
    /// Its media list as written, outer white space trimmed.
    media: &'a str,
    layer: Option<&'a str>,
}

/// CSS's white space.
fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

/// From `at`, past white space and comments, and `<!--` and `-->` at a
/// sheet's top level.
fn skip(bytes: &[u8], mut at: usize, top: bool) -> usize {
    loop {
        let Some(rest) = bytes.get(at..) else {
            return at;
        };
        if rest.first().copied().is_some_and(space) {
            at += 1;
        } else if rest.starts_with(b"/*") {
            at = comment_end(bytes, at);
        } else if top && rest.starts_with(b"<!--") {
            at += 4;
        } else if top && rest.starts_with(b"-->") {
            at += 3;
        } else {
            return at;
        }
    }
}

/// Past the comment starting at `at`; its end, or the text's.
fn comment_end(bytes: &[u8], at: usize) -> usize {
    let from = at + 2;
    bytes
        .get(from..)
        .and_then(|rest| rest.windows(2).position(|pair| pair == b"*/"))
        .map_or(bytes.len(), |end| from + end + 2)
}

/// Past the string whose quote is at `at`: its closing quote's index, or
/// the text's end; for a newline unescaped in it, a bad string, the
/// newline's index, where the tokenizer goes on (CSS Syntax §4.3.5).
fn string_end(bytes: &[u8], at: usize) -> Result<usize, usize> {
    let quote = bytes.get(at).copied().ok_or(at)?;
    let mut on = at + 1;
    while let Some(&byte) = bytes.get(on) {
        match byte {
            b'\\' => on += 2,
            b'\n' | b'\r' | 0x0c => return Err(on),
            _ if byte == quote => return Ok(on),
            _ => on += 1,
        }
    }
    Ok(bytes.len())
}

/// How a statement from `at` ends.
enum End {
    /// At this `;`.
    Semicolon(usize),
    /// At a `{`: a block.
    Block,
    /// With the text.
    Eof,
}

fn statement(bytes: &[u8], mut at: usize) -> End {
    let mut depth = 0usize;
    while let Some(&byte) = bytes.get(at) {
        match byte {
            b'"' | b'\'' => {
                at = string_end(bytes, at).map_or_else(|newline| newline, |end| end + 1);
            }
            b'/' if bytes.get(at + 1) == Some(&b'*') => at = comment_end(bytes, at),
            b'\\' => at += 2,
            b'(' | b'[' => {
                depth += 1;
                at += 1;
            }
            b'{' if depth > 0 => {
                depth += 1;
                at += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                at += 1;
            }
            b'{' => return End::Block,
            b';' if depth == 0 => return End::Semicolon(at),
            _ => at += 1,
        }
    }
    End::Eof
}

/// Whether `byte` continues a CSS name.
fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' || byte >= 0x80
}

/// The next `@import` at the head of `text` (CSS Cascade §2: after any
/// `@charset` and `@layer` statements, before any other rule), read, and
/// the text after it; `None` once the head ends.
fn next_import(text: &str, first: bool) -> Option<(Prelude<'_>, &str)> {
    let bytes = text.as_bytes();
    let mut from = 0;
    loop {
        let at = skip(bytes, from, true);
        let rest = bytes.get(at..)?;
        if rest.first() != Some(&b'@') {
            return None;
        }
        let name_end = at + 1 + rest.iter().skip(1).take_while(|&&b| name_byte(b)).count();
        let name = bytes.get(at + 1..name_end)?;
        let (end, after) = match statement(bytes, name_end) {
            End::Semicolon(end) => (end, end + 1),
            End::Eof => (bytes.len(), bytes.len()),
            // A block ends the head: an `@layer` block, an import with
            // one, which is invalid, or any other rule.
            End::Block => return None,
        };
        if first && (name.eq_ignore_ascii_case(b"charset") || name.eq_ignore_ascii_case(b"layer")) {
            from = after;
            continue;
        }
        if !name.eq_ignore_ascii_case(b"import") {
            return None;
        }
        let prelude = text.get(name_end..end)?;
        return Some((import(prelude), text.get(after..)?));
    }
}

/// How many sheets `text` imports at its head.
fn imports_in(text: &str, memory: &Budget) -> usize {
    preludes_in(text, |prelude| match prelude {
        Prelude::Import(import) => import.layer.is_none_or(|name| {
            name.is_empty() || !matches!(td_css::cascade::valid_layer_name(name, memory), Ok(false))
        }),
        _ => false,
    })
}

/// How many imports at `text`'s head name `supports()`.
fn unapplied_in(text: &str) -> usize {
    preludes_in(text, |prelude| matches!(prelude, Prelude::Unapplied))
}

fn preludes_in(text: &str, counted: impl Fn(&Prelude<'_>) -> bool) -> usize {
    let mut count = 0;
    let mut rest = text;
    while let Some((prelude, after)) = next_import(rest, rest.len() == text.len()) {
        count += usize::from(counted(&prelude));
        rest = after;
    }
    count
}

/// An `@import`'s prelude, read.
enum Prelude<'a> {
    Import(Import<'a>),
    /// Naming `supports()`, which td-css does not apply: a
    /// sheet left out.
    Unapplied,
    /// Not an import at all: an invalid rule, passed over.
    Malformed,
}

/// An import's URL, optional layer and media list.
fn import(prelude: &str) -> Prelude<'_> {
    import_of(prelude).unwrap_or(Prelude::Malformed)
}

fn import_of(prelude: &str) -> Option<Prelude<'_>> {
    let bytes = prelude.as_bytes();
    let at = skip(bytes, 0, false);
    let (url, after) = match bytes.get(at)? {
        b'"' | b'\'' => {
            let end = string_end(bytes, at).ok()?;
            (prelude.get(at + 1..end)?, (end + 1).min(bytes.len()))
        }
        _ => {
            let name = bytes.get(at..at + 4)?;
            if !name.eq_ignore_ascii_case(b"url(") {
                return None;
            }
            let mut on = at + 4;
            while bytes.get(on).copied().is_some_and(space) {
                on += 1;
            }
            let (url, end) = match bytes.get(on) {
                Some(b'"' | b'\'') => {
                    let end = string_end(bytes, on).ok()?;
                    let url = prelude.get(on + 1..end)?;
                    (url, skip(bytes, end + 1, false))
                }
                _ => {
                    let start = on;
                    while let Some(&byte) = bytes.get(on) {
                        match byte {
                            b')' => break,
                            b'\\' => on += 2,
                            b'"' | b'\'' | b'(' | 0..=0x08 | 0x0b | 0x0e..=0x1f | 0x7f => {
                                return None
                            }
                            _ if space(byte) => break,
                            _ => on += 1,
                        }
                    }
                    let url = prelude.get(start..on.min(bytes.len()))?;
                    while bytes.get(on).copied().is_some_and(space) {
                        on += 1;
                    }
                    (url, on)
                }
            };
            match bytes.get(end) {
                Some(b')') => (url, end + 1),
                // `url(` left open to the end of the rule.
                None => (url, end),
                Some(_) => return None,
            }
        }
    };
    let rest = prelude.get(skip(bytes, after, false)..)?;
    let named = |rest: &str, word: &[u8]| {
        rest.as_bytes()
            .get(..word.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(word))
            && !rest
                .as_bytes()
                .get(word.len())
                .copied()
                .is_some_and(name_byte)
    };
    let (layer, rest) = if named(rest, b"layer") {
        let bytes = rest.as_bytes();
        let (layer, at) = if bytes.get(5) == Some(&b'(') {
            let mut at = 6;
            while let Some(byte) = bytes.get(at) {
                match byte {
                    b')' => break,
                    b'\\' => at += 2,
                    b'/' if bytes.get(at + 1) == Some(&b'*') => at = comment_end(bytes, at),
                    _ => at += 1,
                }
            }
            let name = rest.get(6..at.min(rest.len()))?;
            if name.is_empty() {
                return None;
            }
            (name, (at + 1).min(rest.len()))
        } else {
            ("", 5)
        };
        (Some(layer), rest.get(skip(bytes, at, false)..)?)
    } else {
        (None, rest)
    };
    if named(rest, b"supports") {
        return Some(Prelude::Unapplied);
    }
    Some(Prelude::Import(Import {
        url,
        layer,
        media: rest.trim_matches(|c: char| c.is_ascii() && space(c as u8)),
    }))
}

/// `raw`, a URL as a sheet wrote it, its escapes undone (CSS Syntax §4.3.7):
/// a hexadecimal one and one space after it, a line continuation, any
/// other character escaped as itself.
fn unescape(raw: &str, memory: &Budget) -> Result<BudgetString, BudgetError> {
    let mut out = td_alloc::BudgetString::with_capacity(memory, raw.len())?;
    let mut scalars = raw.chars().peekable();
    while let Some(c) = scalars.next() {
        if c != '\\' {
            out.try_push(c)?;
            continue;
        }
        let Some(&next) = scalars.peek() else {
            break;
        };
        if next == '\n' || next == '\x0c' {
            scalars.next();
            continue;
        }
        if next == '\r' {
            scalars.next();
            if scalars.peek() == Some(&'\n') {
                scalars.next();
            }
            continue;
        }
        if !next.is_ascii_hexdigit() {
            scalars.next();
            out.try_push(next)?;
            continue;
        }
        let mut value = 0u32;
        for _ in 0..6 {
            match scalars.peek().and_then(|c| c.to_digit(16)) {
                Some(digit) => {
                    value = value * 16 + digit;
                    scalars.next();
                }
                None => break,
            }
        }
        if scalars
            .peek()
            .is_some_and(|&c| c.is_ascii() && space(c as u8))
        {
            scalars.next();
        }
        let scalar = match value {
            0 => '\u{fffd}',
            value => char::from_u32(value).unwrap_or('\u{fffd}'),
        };
        out.try_push(scalar)?;
    }
    Ok(out)
}

/// A `data:` URL's payload, decoded.
struct Data<'h> {
    /// Its media type's essence, as written.
    essence: &'h str,
    /// Its type is `text/css`.
    css: bool,
    label: Option<charset::Label>,
    bytes: BudgetVec<u8>,
}

/// `href` read as a `data:` URL (WHATWG Fetch, "data: URL processor"):
/// its media type, and its payload percent-decoded and, with `;base64`,
/// base64-decoded, its fragment left out as the URL parser leaves it;
/// `None` when it is no `data:` URL; within, none when it does not
/// decode, an error when it cannot be held. Its scratch is `memory`'s
/// while it is decoded, and so is what it decodes to, until copied.
fn data_url<'h>(href: &'h str, memory: &Budget) -> Option<Result<Option<Data<'h>>, BudgetError>> {
    let href = href.trim_matches(|c: char| c.is_ascii() && (space(c as u8) || c < ' '));
    let scheme = href.get(..5)?;
    if !scheme.eq_ignore_ascii_case("data:") {
        return None;
    }
    let rest = href.get(5..)?;
    let rest = rest.split('#').next().unwrap_or(rest);
    let Some(comma) = rest.find(',') else {
        return Some(Ok(None));
    };
    let (kind, payload) = (rest.get(..comma)?, rest.get(comma + 1..)?);
    let kind = kind.trim_matches(|c: char| c.is_ascii_whitespace());
    let (kind, base64) = base64_kind(kind);
    let essence = kind
        .split(';')
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| c.is_ascii_whitespace());
    let css = essence.eq_ignore_ascii_case("text/css");
    let label = charset::label(kind);
    let decoded = decode_data(payload, base64, memory);
    Some(decoded.map(|bytes| {
        bytes.map(|bytes| Data {
            essence,
            css,
            label,
            bytes,
        })
    }))
}

/// A `data:` URL's type, its whitespace trimmed, without its base64
/// marker, and whether it had one: `;`, any spaces, then `base64` in any
/// case, as Fetch's data: URL processor reads it.
fn base64_kind(kind: &str) -> (&str, bool) {
    let Some(head) = kind.len().checked_sub(6).and_then(|n| kind.get(..n)) else {
        return (kind, false);
    };
    let tail = kind.get(head.len()..).unwrap_or("");
    if !tail.eq_ignore_ascii_case("base64") {
        return (kind, false);
    }
    match head.trim_end_matches(' ').strip_suffix(';') {
        Some(kind) => (kind, true),
        None => (kind, false),
    }
}

/// A `data:` URL's media type essence, as written, and its payload.
pub type Payload<'h> = (&'h str, BudgetVec<u8>);

/// `href`'s media type essence and payload as a `data:` URL, whatever its
/// type: `None` when it is no `data:` URL; within, none when it does not
/// decode, an error when it cannot be held. A `data:` picture's
/// (td-web/DESIGN.md §10, "Requests"), whose essence says whether it is
/// an SVG.
pub fn data<'h>(
    href: &'h str,
    memory: &Budget,
) -> Option<Result<Option<Payload<'h>>, BudgetError>> {
    data_url(href, memory).map(|data| data.map(|data| data.map(|data| (data.essence, data.bytes))))
}

fn hex(byte: u8) -> Option<u8> {
    char::from(byte)
        .to_digit(16)
        .and_then(|d| u8::try_from(d).ok())
}

/// A `data:` URL's payload percent-decoded, then base64-decoded when it
/// says so, its ASCII white space dropped first (WHATWG's forgiving
/// base64); none when that does not decode.
fn decode_data(
    payload: &str,
    base64: bool,
    memory: &Budget,
) -> Result<Option<BudgetVec<u8>>, BudgetError> {
    let bytes = payload.as_bytes();
    let mut out = td_alloc::BudgetVec::with_capacity(memory, bytes.len())?;
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let pair = bytes
            .get(at + 1)
            .copied()
            .and_then(hex)
            .zip(bytes.get(at + 2).copied().and_then(hex));
        match (byte, pair) {
            (b'%', Some((high, low))) => {
                out.try_push(high * 16 + low)?;
                at += 3;
            }
            _ => {
                out.try_push(byte)?;
                at += 1;
            }
        }
    }
    if !base64 {
        return Ok(Some(out));
    }
    let mut decoded = td_alloc::BudgetVec::with_capacity(memory, out.len() / 4 * 3 + 3)?;
    let mut digits = 0usize;
    let mut held = 0u32;
    let mut padding = 0usize;
    for &byte in out.iter() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                padding += 1;
                continue;
            }
            _ if space(byte) => continue,
            _ => return Ok(None),
        };
        if padding > 0 {
            return Ok(None);
        }
        held = held << 6 | u32::from(value);
        digits += 1;
        if digits.is_multiple_of(4) {
            for shift in [16, 8, 0] {
                decoded.try_push((held >> shift) as u8)?;
            }
            held = 0;
        }
    }
    let left = digits % 4;
    if padding > 2 || (padding > 0 && !(left + padding).is_multiple_of(4)) || left == 1 {
        return Ok(None);
    }
    match left {
        2 => decoded.try_push((held >> 4) as u8)?,
        3 => {
            decoded.try_push((held >> 10) as u8)?;
            decoded.try_push((held >> 2) as u8)?;
        }
        _ => {}
    }
    Ok(Some(decoded))
}

/// The encoding an `@charset` rule at the very start of `bytes` names
/// (CSS Syntax §3.2): the first 1024 bytes beginning `@charset "`, a
/// label of no `"` or `;`, then `";`; UTF-8 for a UTF-16 one, none for a
/// label td-charset does not know.
fn charset_rule(bytes: &[u8]) -> Option<Encoding> {
    let window = bytes.get(..1024).unwrap_or(bytes);
    let rest = window.strip_prefix(b"@charset \"")?;
    let end = rest.iter().position(|&b| b == b'"' || b == b';')?;
    if rest.get(end..end + 2) != Some(b"\";".as_slice()) {
        return None;
    }
    let label = rest.get(..end)?;
    match Encoding::for_label(label)? {
        Encoding::Utf16Be | Encoding::Utf16Le => Some(Encoding::Utf8),
        encoding => Some(encoding),
    }
}

/// A sheet's `body` decoded as CSS Syntax §3.2 orders it: a byte order
/// mark, the `content-type`'s `label`, an `@charset` rule, the
/// `environment`, the page's or the importing sheet's encoding. At most
/// `MAX_SHEET` bytes of UTF-8 in `memory`, else `None`, counted before
/// the string is had.
fn css_text(
    body: &[u8],
    label: Option<&[u8]>,
    environment: Encoding,
    memory: &Budget,
) -> Result<Option<(BudgetString, Encoding)>, BudgetError> {
    let fallback = charset_rule(body).unwrap_or(environment);
    let chosen = sniff::sniff(body, label, false, fallback);
    let bytes = body.get(chosen.bom_len..).unwrap_or_default();
    let encoding = chosen.encoding;
    if encoding == Encoding::Utf8 {
        if let Ok(text) = core::str::from_utf8(bytes) {
            if text.len() > MAX_SHEET {
                return Ok(None);
            }
            return BudgetString::copy(memory, text).map(|text| Some((text, encoding)));
        }
    }
    let mut length = 0usize;
    each_scalar(bytes, encoding, |c| {
        length = length.saturating_add(c.len_utf8());
        Ok(())
    })?;
    if length > MAX_SHEET {
        return Ok(None);
    }
    let mut text = td_alloc::BudgetString::with_capacity(memory, length)?;
    each_scalar(bytes, encoding, |c| text.try_push(c))?;
    Ok(Some((text, encoding)))
}

/// Each scalar `bytes` decode to from `encoding`, malformed ones replaced.
fn each_scalar(
    bytes: &[u8],
    encoding: Encoding,
    mut each: impl FnMut(char) -> Result<(), BudgetError>,
) -> Result<(), BudgetError> {
    let mut decoder = Decoder::new(encoding);
    for &byte in bytes {
        // Called by path: the allocation guard counts every `.push(`.
        let Ok(scalars) = Decoder::push(&mut decoder, byte) else {
            break;
        };
        for c in scalars.chars() {
            each(c)?;
        }
    }
    for c in decoder.finish().chars() {
        each(c)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use crate::tree::Source;

    fn imports(text: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut rest = text;
        while let Some((import, after)) = next_import(rest, rest.len() == text.len()) {
            rest = after;
            if let Prelude::Import(import) = import {
                out.push((import.url.to_string(), import.media.to_string()));
            }
        }
        out
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn imports_are_read_at_the_head_only() {
        assert_eq!(
            imports(
                "@charset \"utf-8\";\n/* c */ <!-- @layer base, x;\n\
                 @import url(a.css);@IMPORT 'b.css' screen and (min-width: 1px) ;\
                 @import url( \"c;d.css\" ) print;\
                 @import url(e.css) layer(x) screen; @import \"f.css\" supports(display:grid);\
                 @import \"g.css\" layer;\
                 @import url(h\\).css)/**/ ;\
                 p{} @import 'late.css';"
            ),
            pairs(&[
                ("a.css", ""),
                ("b.css", "screen and (min-width: 1px)"),
                ("c;d.css", "print"),
                ("e.css", "screen"),
                ("g.css", ""),
                ("h\\).css", ""),
            ])
        );
        // A malformed import is passed over; a block or any other rule
        // ends the head.
        assert_eq!(
            imports("@import 3; @import url(a b); @import 'ok'; @media x {} @import 'no';"),
            pairs(&[("ok", "")])
        );
        assert_eq!(imports("@layer x { } @import 'no';"), pairs(&[]));
        assert_eq!(imports("@import 'last'"), pairs(&[("last", "")]));
        assert_eq!(imports("@import url(open"), pairs(&[("open", "")]));
        // A bad string ends at its newline, as CSS's tokenizer ends it.
        assert_eq!(imports("@import 'a\n; @import 'c';"), pairs(&[("c", "")]));
        assert_eq!(imports("@font-face{} @import 'x';"), pairs(&[]));
    }

    #[test]
    fn escapes_in_a_url_are_undone() {
        let memory = Budget::new(1 << 20).unwrap();
        let undone = |raw| unescape(raw, &memory).unwrap().as_str().to_string();
        assert_eq!(undone("a\\).css"), "a).css");
        assert_eq!(undone("\\61 b\\000063"), "abc");
        assert_eq!(undone("x\\\ny"), "xy");
        assert_eq!(undone("\\0 z"), "\u{fffd}z");
        assert_eq!(undone("\\110000"), "\u{fffd}");
    }

    fn data(href: &str) -> Option<(bool, Option<String>, Vec<u8>)> {
        let memory = Budget::new(1 << 20).unwrap();
        let data = data_url(href, &memory)?.ok()??;
        let label = data
            .label
            .map(|label| String::from_utf8(label.as_bytes().to_vec()).unwrap());
        Some((data.css, label, data.bytes.as_slice().to_vec()))
    }

    #[test]
    fn data_urls_are_percent_and_base64_decoded() {
        assert_eq!(
            data(" DATA:text/css,p%7Bcolor:red%7D"),
            Some((true, None, b"p{color:red}".to_vec()))
        );
        assert_eq!(
            data("data:Text/CSS;charset=windows-1252;base64,cHt9 wqk="),
            Some((true, Some("windows-1252".into()), b"p{}\xc2\xa9".to_vec()))
        );
        assert_eq!(data("data:,p{}"), Some((false, None, b"p{}".to_vec())));
        // Spaces may come between `;` and `base64`, but nothing else, and
        // the essence is the type's without them.
        let memory = Budget::new(1024).unwrap();
        for spaced in [
            "data:image/svg+xml;  BASE64,cHt9",
            "data:image/svg+xml ; base64 ,cHt9",
        ] {
            let (essence, bytes) = super::data(spaced, &memory).unwrap().unwrap().unwrap();
            assert_eq!(
                (essence, bytes.as_slice()),
                ("image/svg+xml", &b"p{}"[..]),
                "{spaced}"
            );
        }
        for plain in ["data:text/plain;xbase64,cHt9", "data:text/plainbase64,cHt9"] {
            let (_, bytes) = super::data(plain, &memory).unwrap().unwrap().unwrap();
            assert_eq!(bytes.as_slice(), b"cHt9", "{plain}");
        }
        assert_eq!(data("data:text/css;base64,cHt9="), None, "bad padding");
        assert_eq!(data("data:text/css;base64,c"), None);
        assert_eq!(data("data:text/css"), None, "no comma");
        assert!(data_url("https://example.org/", &Budget::new(1024).unwrap()).is_none());
    }

    fn text(body: &[u8], label: Option<&str>, environment: Encoding) -> Option<(String, Encoding)> {
        let memory = Budget::new(4 << 20).unwrap();
        css_text(body, label.map(str::as_bytes), environment, &memory)
            .unwrap()
            .map(|(text, encoding)| (text.as_str().to_string(), encoding))
    }

    #[test]
    fn a_sheet_is_decoded_by_mark_label_charset_rule_then_environment() {
        let utf8 = Encoding::Utf8;
        let latin = Encoding::Windows1252;
        assert_eq!(
            text(b"\xef\xbb\xbfp{}", Some("windows-1252"), latin),
            Some(("p{}".into(), utf8))
        );
        assert_eq!(
            text(b"a\xe9", Some("windows-1252"), utf8),
            Some(("a\u{e9}".into(), latin))
        );
        assert_eq!(
            text(b"@charset \"windows-1252\";\xe9", Some("bogus"), utf8),
            Some(("@charset \"windows-1252\";\u{e9}".into(), latin))
        );
        assert_eq!(
            text(b"@charset \"utf-16le\";a", None, latin),
            Some(("@charset \"utf-16le\";a".into(), utf8))
        );
        assert_eq!(text(b"\xe9", None, latin), Some(("\u{e9}".into(), latin)));
        assert_eq!(text(b"\xe9", None, utf8), Some(("\u{fffd}".into(), utf8)));
        // Past the bound once decoded: a byte of windows-1252 can take
        // two of UTF-8.
        let wide = vec![0xe9u8; MAX_SHEET / 2 + 1];
        assert_eq!(text(&wide, Some("windows-1252"), utf8), None);
        assert!(text(&vec![b'a'; MAX_SHEET + 1], None, utf8).is_none());
    }

    fn page(markup: &str, url: &str) -> (Tree, Sheets, Budget) {
        let budget = Budget::new(64 << 20).unwrap();
        let tree = Tree::parse(markup, Source::Markup, &budget).unwrap();
        let url = Url::parse(url).unwrap();
        let sheets = Sheets::new(&tree, &url, Encoding::Utf8, &budget).unwrap();
        (tree, sheets, budget)
    }

    fn browser_url(bytes: usize) -> String {
        let start = "https://example.org/";
        format!("{start}{}", "x".repeat(bytes - start.len()))
    }

    #[test]
    fn browser_addresses_allow_the_exact_limit_and_skip_the_next_byte() {
        let limit = td_url::BROWSER.max_bytes();
        for n in [6000, limit] {
            let long = browser_url(n);
            let (_, mut sheets, _) = page(
                &format!(
                    "<link rel=stylesheet href='{long}x{}'><link rel=stylesheet href='{long}'>",
                    "z".repeat(limit - n)
                ),
                "https://example.org/",
            );
            assert_eq!(sheets.tally().failed, 1, "{n}");
            let (at, wanted) = sheets.wanted().unwrap();
            assert!(wanted == long);
            let answered = Url::parse_within(&long, limit).unwrap();
            sheets.arrived(at, &answered, None, b"p{}").unwrap();
            assert!(sheets.answered(at) == Some(long.as_str()));
        }
    }

    #[test]
    fn browser_addresses_use_long_bases_but_mail_keeps_its_limit() {
        let base = format!("{}/", browser_url(6000));
        let (tree, sheets, _) = page(
            &format!("<base href='{base}'><link rel=stylesheet href=screen>"),
            "https://page.test/",
        );
        assert!(tree.absolute_base().is_none());
        let expected = format!("{base}screen");
        assert!(sheets.wanted().is_some_and(|(_, s)| s == expected));
    }

    #[test]
    fn browser_addresses_resolve_imports_against_the_long_answer() {
        let answer = format!("{}/screen", browser_url(6000));
        let parsed = Url::parse_within(&answer, td_url::BROWSER.max_bytes()).unwrap();
        let (_, mut sheets, _) = page("<link rel=stylesheet href=screen>", "https://page.test/");
        let (at, _) = sheets.wanted().unwrap();
        sheets
            .arrived(at, &parsed, None, b"@import 'nested';p{}")
            .unwrap();
        assert!(sheets.answered(at) == Some(answer.as_str()));
        let nested = format!("{}/nested", browser_url(6000));
        assert!(sheets.wanted().is_some_and(|(_, s)| s == nested));
    }

    #[test]
    fn browser_addresses_allow_absolute_imports_from_data_only() {
        let long = browser_url(6000);
        let markup = format!(
            "<link rel=stylesheet href='data:text/css,@import \"{long}\";@import \"relative\";'>"
        );
        let (_, sheets, _) = page(&markup, "https://page.test/");
        assert!(sheets.wanted().is_some_and(|(_, s)| s == long));
        assert_eq!(sheets.tally().failed, 1);
    }

    #[test]
    fn browser_addresses_bound_the_sum_and_keep_short_sheets() {
        let long = browser_url(td_url::BROWSER.max_bytes());
        let link = format!("<link rel=stylesheet href='{long}'>");
        let (_, mut sheets, _) = page(
            &format!("{}<link rel=stylesheet href=/ok>", link.repeat(4)),
            "https://page.test/",
        );
        assert_eq!(sheets.tally().skipped, 1);
        assert_eq!(sheets.tally().failed, 0);
        let redirect = Url::parse_within(
            &long.replacen("example.org", "example.net", 1),
            td_url::BROWSER.max_bytes(),
        )
        .unwrap();
        // Each refused request releases its URL, so the next redirect can fit.
        for kept in [false, true, false] {
            let (at, wanted) = sheets.wanted().unwrap();
            assert!(wanted == long);
            sheets.arrived(at, &redirect, None, b"p{}").unwrap();
            assert_eq!(sheets.answered(at).is_some(), kept);
        }
        assert_eq!(sheets.tally().skipped, 3);
        reply(&mut sheets, "https://page.test/ok", "a{}");
        assert_eq!(sheets.texts().collect::<Vec<_>>(), ["p{}", "a{}"]);
        assert!(sheets.bytes() <= MAX_HELD);
        const {
            assert!(
                MAX_HELD
                    <= MAX_TEXTS
                        + (248 << 10)
                        + MAX_ENTRIES * core::mem::size_of::<Entry>()
                        + MAX_SHEET_FETCHES * 4
                        + 4096
            );
        }
    }

    #[test]
    fn browser_addresses_check_the_upgraded_length_for_script() {
        let long = browser_url(td_url::BROWSER.max_bytes());
        let plain = long.replacen("https:", "http:", 1);
        let (tree, _, budget) = page(
            &format!("<link rel=stylesheet href='{plain}x'><link rel=stylesheet href='{plain}'>"),
            "https://page.test/",
        );
        let page = Url::parse("https://page.test/").unwrap();
        let scripted = Scripted {
            inline_imports: true,
            upgrades: true,
        };
        let sheets = Sheets::for_script(&tree, &page, Encoding::Utf8, &budget, scripted).unwrap();
        assert_eq!(sheets.tally().failed, 1);
        assert!(sheets.wanted().is_some_and(|(_, s)| s == long));
    }

    #[test]
    fn browser_addresses_do_not_copy_unchanged_answers_twice() {
        let long = browser_url(td_url::BROWSER.max_bytes());
        let link = format!("<link rel=stylesheet href='{long}'>");
        let (_, mut sheets, _) = page(&link.repeat(3), "https://page.test/");
        let parsed = Url::parse_within(&long, td_url::BROWSER.max_bytes()).unwrap();
        for _ in 0..3 {
            let (at, wanted) = sheets.wanted().unwrap();
            assert!(wanted == long);
            assert!(sheets.answered(at).is_none());
            sheets.arrived(at, &parsed, None, b"p{}").unwrap();
            assert!(sheets.answered(at) == Some(long.as_str()));
        }
        assert_eq!(sheets.tally(), Tally::default());
    }

    #[test]
    fn browser_addresses_charge_base_scratch_and_do_not_change_hosts_on_refusal() {
        let base = browser_url(td_url::BROWSER.max_bytes());
        let (tree, _, _) = page(&format!("<base href='{base}'>"), "https://page.test/");
        let page = Url::parse("https://page.test/").unwrap();
        let small = Budget::new(MAX_ENTRIES * core::mem::size_of::<Entry>() + 4096).unwrap();
        let before = small.used();
        assert!(Sheets::new(&tree, &page, Encoding::Utf8, &small).is_err());
        assert_eq!(small.used(), before);
    }

    #[test]
    fn a_scripted_tree_wants_other_sites_sheets_but_no_data() {
        let b = Budget::new(64 << 20).unwrap();
        let url = Url::parse("https://example.org/").unwrap();
        let markup = "<link rel=stylesheet href='data:text/css,p%7B%7D'>
            <link rel=stylesheet href='http://example.org/mixed.css'>
            <style>@import 'https://example.com/sheet';</style>
            <link rel=stylesheet href='/only.css' integrity=x>";
        let tree = Tree::parse(markup, Source::Markup, &b).unwrap();
        let mut scripted = Scripted {
            inline_imports: true,
            upgrades: false,
        };
        let mut sheets = Sheets::for_script(&tree, &url, Encoding::Utf8, &b, scripted).unwrap();
        for (at_link, from, text) in [
            (false, "https://example.com/sheet", "p{}"),
            (
                true,
                "https://example.org/only.css",
                "@import 'https://example.com/x';",
            ),
            (false, "https://example.com/x", "p{}"),
        ] {
            let (at, wanted) = sheets.wanted().unwrap();
            assert_eq!(wanted, from);
            assert_eq!(sheets.link(at).is_some(), at_link, "{from}");
            reply(&mut sheets, from, text);
        }
        assert!(!sheets.unsettled());
        assert_eq!(sheets.tally().failed + sheets.tally().skipped, 2);
        scripted.upgrades = true;
        let sheets = Sheets::for_script(&tree, &url, Encoding::Utf8, &b, scripted).unwrap();
        assert_eq!(sheets.wanted().unwrap().1, "https://example.org/mixed.css");
    }

    #[test]
    fn reuse_requires_the_same_sheet_inputs_and_order() {
        let b = Budget::new(64 << 20).unwrap();
        let parse = |markup| Tree::parse(markup, Source::Markup, &b).unwrap();
        let first = parse("<base href=/><link rel=stylesheet href=a><style>p{}</style><p>old");
        let same = parse("<base href=/><link rel=stylesheet href=a><style>p{}</style><p>new");
        assert!(Sheets::same_sources(&first, &same));
        for other in [
            "<base href=/x><link rel=stylesheet href=a><style>p{}</style>",
            "<base href=/><link rel=stylesheet href=b><style>p{}</style>",
            "<base href=/><link rel=stylesheet href=a media=print><style>p{}</style>",
            "<base href=/><link rel=stylesheet href=a integrity=bad><style>p{}</style>",
            "<base href=/><link rel=stylesheet href=a crossorigin><style>p{}</style>",
            "<base href=/><link rel=stylesheet href=a disabled><style>p{}</style>",
            "<base href=/><link rel=stylesheet href=a><style>q{}</style>",
            "<base href=/><style>p{}</style><link rel=stylesheet href=a>",
        ] {
            assert!(!Sheets::same_sources(&first, &parse(other)), "{other}");
            assert!(!Sheets::preserves_sources(&first, &parse(other)), "{other}");
        }
    }

    #[test]
    fn a_scripted_suffix_shares_text_but_commits_only_after_its_imports() {
        let b = Budget::new(64 << 20).unwrap();
        let url = Url::parse("https://page.test/start").unwrap();
        let parse = |markup| Tree::parse(markup, Source::Markup, &b).unwrap();
        let old = parse("<base href=/css/><link rel=stylesheet href=a>");
        let new =
            parse("<base href=/css/><link rel=stylesheet href=a><link rel=stylesheet href=b>");
        assert!(!Sheets::same_sources(&old, &new));
        assert!(Sheets::preserves_sources(&old, &new));
        let mut sheets = Sheets::for_script(
            &old,
            &url,
            Encoding::Utf8,
            &b,
            Scripted {
                inline_imports: true,
                upgrades: false,
            },
        )
        .unwrap();
        assert!(sheets.continued().is_err());
        reply(
            &mut sheets,
            "https://page.test/css/a",
            "@import 'c' screen; a{}",
        );
        reply(&mut sheets, "https://page.test/css/c", "c{}");
        let before = sheets.bytes();
        let mut next = sheets.continued().unwrap();
        let at = next
            .append_link(&new, *new.sheets().last().unwrap(), &url)
            .unwrap()
            .unwrap();
        assert_eq!(next.wanted(), Some((at, "https://page.test/css/b")));
        assert_eq!(order(&new, &sheets), order(&new, &next));
        assert!(core::ptr::eq(
            sheets.texts().next().unwrap(),
            next.texts().next().unwrap()
        ));
        reply(&mut next, "https://page.test/css/b", "@import 'd'; b{}");
        reply(&mut next, "https://page.test/css/d", "d{}");
        assert_eq!(order(&new, &next).len(), 4);
        assert_eq!(order(&new, &sheets).len(), 2);
        assert_eq!(next.taken(), 4);
        assert_eq!(sheets.taken(), 2);
        drop(next);
        assert_eq!(sheets.bytes(), before);
    }

    fn order(tree: &Tree, sheets: &Sheets) -> Vec<(String, Vec<String>)> {
        let mut out = Vec::new();
        sheets
            .each(tree, |given| {
                out.push((
                    given.text.to_string(),
                    given.lists().iter().map(|l| l.to_string()).collect(),
                ));
                Ok::<_, ()>(())
            })
            .unwrap();
        out
    }

    /// Sheet `url`, wanted, answered with `body`.
    fn reply(sheets: &mut Sheets, url: &str, body: &str) {
        let at = sheets
            .entries
            .iter()
            .position(|entry| {
                matches!(entry.state, State::Wanted)
                    && entry.url.as_deref().map(BudgetString::as_str) == Some(url)
            })
            .unwrap_or_else(|| panic!("{url} is not wanted"));
        let wanted = Url::parse(url).unwrap();
        sheets.asked(at);
        sheets
            .arrived(at, &wanted, Some("text/css"), body.as_bytes())
            .unwrap();
    }

    #[test]
    fn import_layer_names_match_the_css_grammar() {
        for name in [" ", "inherit", "revert-layer", "Default", "x..y"] {
            let markup = format!("<style>@import 'a' layer({name});</style>");
            let (tree, sheets, _) = page(&markup, "https://example.org/");
            assert!(!Sheets::needed(&tree));
            assert_eq!(sheets.tally(), Tally::default());
        }
        assert_eq!(imports("@import 'a' layer(open"), pairs(&[("a", "")]));
    }

    #[test]
    fn parent_headers_are_charged_to_the_parent_alone() {
        let head = "@layer x;".repeat(td_css::MAX_RULES + 1);
        let (tree, mut sheets, budget) = page(
            &format!("<style>{head}@import 'a' layer(y); @import 'b';</style>"),
            "https://example.org/",
        );
        reply(&mut sheets, "https://example.org/a", "p{color:red}");
        reply(&mut sheets, "https://example.org/b", "p{color:blue}");
        let (_, omitted, _) = crate::sheets::compile(
            &tree,
            Some(&sheets),
            true,
            &crate::sheets::environment(800., 600., 1),
            &budget,
        )
        .unwrap();
        assert_eq!(omitted.refused, 1);
    }

    #[test]
    fn layered_imports_keep_the_order_statement_and_enclose_the_whole_chain() {
        #[derive(Copy, Clone)]
        struct P;
        impl td_css::selectors::Element for P {
            fn tag_name(&self) -> &str {
                "p"
            }
            fn attribute(&self, _: &str) -> Option<&str> {
                None
            }
            fn parent(&self) -> Option<Self> {
                None
            }
            fn previous_sibling(&self) -> Option<Self> {
                None
            }
            fn next_sibling(&self) -> Option<Self> {
                None
            }
            fn first_child(&self) -> Option<Self> {
                None
            }
            fn has_text(&self) -> bool {
                true
            }
            fn is_link(&self) -> bool {
                false
            }
        }
        for (markup, outer, inner) in [
            ("@import 'http://example.org/blocked' layer(low); @import 'a' layer(high); @layer low{p{color:blue}}", "@import 'b';", "p{color:red}"),
            (
                "@layer base, ui; @import 'a' layer(ui) screen; @layer base{p{color:blue}}",
                "@import 'b' layer(x);",
                "p{color:red}",
            ),
            (
                "@layer ui,base; @import 'a' layer(ui); @layer base{p{color:blue!important}}",
                "@import 'b';",
                "p{color:red!important}",
            ),
            (
                "@import 'a' layer; @layer x{p{color:blue!important}}",
                "@import 'b'; p{color:red!important}",
                "p{color:blue!important}",
            ),
            (
                "@import 'a' layer(x.y); @layer x{p{color:blue!important}}",
                "@import 'b';",
                "p{color:red!important}",
            ),
        ] {
            let (tree, mut sheets, budget) = page(
                &format!("<style>{markup}</style><p>hi"),
                "https://example.org/",
            );
            reply(&mut sheets, "https://example.org/a", outer);
            reply(&mut sheets, "https://example.org/b", inner);
            let (set, omitted, _) = crate::sheets::compile(
                &tree,
                Some(&sheets),
                true,
                &crate::sheets::environment(800., 600., 1),
                &budget,
            )
            .unwrap();
            assert_eq!(omitted.count(), 0);
            let computed = set.compute(&P, None, 16.0, "").unwrap();
            assert_eq!(
                computed.get(td_css::Property::Color),
                Some(&td_css::ComputedValue::Color(td_css::values::Color {
                    red: 255,
                    green: 0,
                    blue: 0,
                    alpha: 255
                })),
                "{markup}"
            );
        }
    }

    #[test]
    fn imports_stand_at_their_rules_place_under_their_chains_media() {
        let (tree, mut sheets, _budget) = page(
            "<base href=/css/><style media=screen>@import 'a.css' print; s{}</style>\
             <link rel=stylesheet href=b.css media=all>\
             <link rel=stylesheet href='data:text/css,@import \"https://example.org/d.css\";d{}'>",
            "https://example.org/page",
        );
        reply(
            &mut sheets,
            "https://example.org/css/a.css",
            "@import 'c.css' (x); a{}",
        );
        reply(&mut sheets, "https://example.org/css/b.css", "b{}");
        reply(&mut sheets, "https://example.org/d.css", "dd{}");
        reply(&mut sheets, "https://example.org/css/c.css", "c{}");
        assert!(!sheets.unsettled());
        sheets.finish();
        let named = |text: &str, lists: &[&str]| {
            (
                text.to_string(),
                lists.iter().map(|l| l.to_string()).collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            order(&tree, &sheets),
            [
                named("c{}", &["screen", "print", "(x)"]),
                named("@import 'c.css' (x); a{}", &["screen", "print"]),
                named("@import 'a.css' print; s{}", &["screen"]),
                named("b{}", &["all"]),
                named("dd{}", &[]),
                named("@import \"https://example.org/d.css\";d{}", &[]),
            ]
        );
        assert_eq!(sheets.tally(), Tally::default());
    }

    #[test]
    fn imports_td_css_does_not_apply_are_counted_left_out() {
        let unapplied = "@import 'l.css' layer(x) supports(display:flex); @import url(s.css) supports(display:grid);";
        let skipped = |skipped| Tally {
            skipped,
            ..Tally::default()
        };
        // In a `<style>` importing nothing else: read from the tree.
        let markup = format!("<style>{unapplied} p{{}}</style>");
        let (tree, sheets, _budget) = page(&markup, "https://example.org/");
        assert!(Sheets::needed(&tree));
        assert!(!sheets.unsettled());
        assert_eq!(sheets.tally(), skipped(2));
        // In a sheet that came, beside an import that is fetched.
        let (_tree, mut sheets, _budget) =
            page("<link rel=stylesheet href=/a.css>", "https://example.org/");
        reply(
            &mut sheets,
            "https://example.org/a.css",
            &format!("{unapplied} @import 'b.css'; @import 3;"),
        );
        reply(&mut sheets, "https://example.org/b.css", "b{}");
        assert!(!sheets.unsettled());
        // The malformed one is an invalid rule, no sheet.
        assert_eq!(sheets.tally(), skipped(2));
    }

    #[test]
    fn imports_nest_four_deep_and_a_cycle_is_left_out() {
        let (tree, mut sheets, _budget) = page(
            "<link rel=stylesheet href=/0.css><link rel=stylesheet href=/x.css>",
            "https://example.org/",
        );
        for n in 0..5 {
            let url = format!("https://example.org/{n}.css");
            reply(
                &mut sheets,
                &url,
                &format!("@import '/{}.css'; s{n}{{}}", n + 1),
            );
        }
        // The fifth import, at depth five, is left out.
        reply(
            &mut sheets,
            "https://example.org/x.css",
            "@import '/x.css'; x{}",
        );
        assert!(!sheets.unsettled());
        sheets.finish();
        assert_eq!(order(&tree, &sheets).len(), 6);
        assert_eq!(
            sheets.tally(),
            Tally {
                skipped: 2,
                ..Tally::default()
            }
        );
    }

    #[test]
    fn past_the_count_mixed_content_and_other_schemes_are_refused() {
        let mut markup = String::new();
        for n in 0..MAX_SHEET_FETCHES + 2 {
            markup.push_str(&format!("<link rel=stylesheet href=/{n}.css>"));
        }
        let (_, sheets, _budget) = page(&markup, "https://example.org/");
        assert_eq!(sheets.tally().skipped, 2);
        let (_, sheets, _budget) = page(
            "<link rel=stylesheet href=http://example.org/a.css>\
             <link rel=stylesheet href=javascript:x>\
             <link rel=stylesheet href='data:text/plain,p{}'>\
             <link rel=stylesheet href='data:text/css;base64,%'>\
             <link rel=stylesheet href=//other.example/b.css>",
            "https://example.org/",
        );
        assert_eq!(
            sheets.tally(),
            Tally {
                failed: 4,
                skipped: 0,
                late: 0
            }
        );
        assert_eq!(
            sheets.wanted().map(|(_, url)| url),
            Some("https://other.example/b.css")
        );
        // Under an http page, an http sheet is no mixed content.
        let (_, sheets, _budget) = page(
            "<link rel=stylesheet href=http://example.org/a.css>",
            "http://example.org/",
        );
        assert!(sheets.wanted().is_some());
    }

    #[test]
    fn entries_stay_within_their_reservation_however_many_sheets_a_page_names() {
        // Style elements that import, data: links that import, and links,
        // a hundred of each: the count stops them all at its bound.
        let mut markup = String::new();
        for n in 0..100 {
            markup.push_str(&format!(
                "<style>@import 's{n}.css'; @import 't{n}.css'; s{n}{{}}</style>\
                 <link rel=stylesheet href='data:text/css,@import \"https://example.org/d{n}.css\";'>\
                 <link rel=stylesheet href=/l{n}.css><style>plain{n}{{}}</style>"
            ));
        }
        let (tree, mut sheets, _budget) = page(&markup, "https://example.org/");
        assert!(sheets.entries.len() <= MAX_ENTRIES);
        assert_eq!(sheets.entries.capacity(), MAX_ENTRIES, "never grown");
        assert_eq!(sheets.imports.capacity(), MAX_SHEET_FETCHES);
        assert_eq!(sheets.taken, MAX_SHEET_FETCHES);
        // Five sheets a style element, its two imports, a data: link, its
        // import and a link: the count is met in the thirteenth, its data:
        // link and link left out; past it each is counted but the data:
        // link's import, never read.
        assert_eq!(sheets.tally().skipped, 2 + 87 * 4);
        assert!(sheets.bytes() <= MAX_HELD);
        sheets.finish();
        // Every style element is still applied, in tree order, those past
        // the count from the tree.
        let order = order(&tree, &sheets);
        let plain = order
            .iter()
            .filter(|(text, _)| text.starts_with("plain"))
            .count();
        assert_eq!(plain, 100);
        let imported = order
            .iter()
            .filter(|(text, _)| text.starts_with("@import 's"))
            .count();
        assert_eq!(imported, 100);
    }

    #[test]
    fn a_sheet_not_come_is_late_and_one_refused_is_counted() {
        let (tree, mut sheets, _budget) = page(
            "<link rel=stylesheet href=a.css><link rel=stylesheet href=b.css><style>s{}</style>",
            "https://example.org/",
        );
        let (at, _) = sheets.wanted().unwrap();
        sheets.asked(at);
        sheets.refused(at, Refused::Failed);
        sheets.finish();
        assert_eq!(order(&tree, &sheets), [("s{}".to_string(), Vec::new())]);
        assert_eq!(
            sheets.tally(),
            Tally {
                failed: 1,
                skipped: 0,
                late: 1
            }
        );
    }

    #[test]
    fn an_imported_sheet_defaults_to_its_importers_encoding() {
        let (tree, mut sheets, _budget) =
            page("<link rel=stylesheet href=a.css>", "https://example.org/");
        let (at, url) = sheets.wanted().unwrap();
        let url = Url::parse(url).unwrap();
        sheets.asked(at);
        sheets
            .arrived(
                at,
                &url,
                Some("text/css; charset=windows-1252"),
                b"@import 'b.css';",
            )
            .unwrap();
        let (at, url) = sheets.wanted().unwrap();
        let url = Url::parse(url).unwrap();
        sheets
            .arrived(at, &url, Some("text/css"), b"b{content:'\xe9'}")
            .unwrap();
        sheets.finish();
        assert_eq!(order(&tree, &sheets)[0].0, "b{content:'\u{e9}'}");
        assert!(sheets.bytes() > 0);
    }

    /// Sheet `asked`, wanted, answered from `answered` as `body` of
    /// `kind`.
    fn answer(sheets: &mut Sheets, asked: &str, answered: &str, kind: Option<&str>, body: &[u8]) {
        let at = sheets
            .entries
            .iter()
            .position(|entry| {
                matches!(entry.state, State::Wanted)
                    && entry.url.as_deref().map(BudgetString::as_str) == Some(asked)
            })
            .unwrap_or_else(|| panic!("{asked} is not wanted"));
        sheets.asked(at);
        let answered = Url::parse(answered).unwrap();
        sheets.arrived(at, &answered, kind, body).unwrap();
    }

    #[test]
    fn sibling_imports_keep_their_order_whichever_comes_first() {
        let (tree, mut sheets, _budget) =
            page("<link rel=stylesheet href=a.css>", "https://example.org/");
        answer(
            &mut sheets,
            "https://example.org/a.css",
            "https://example.org/a.css",
            Some("text/css"),
            b"@import 'x.css'; @import 'y.css'; a{}",
        );
        // y comes before x; the cascade takes x, then y, then a.
        for name in ["y", "x"] {
            let url = format!("https://example.org/{name}.css");
            answer(
                &mut sheets,
                &url,
                &url,
                None,
                format!("{name}{{}}").as_bytes(),
            );
        }
        sheets.finish();
        let texts: Vec<_> = order(&tree, &sheets).into_iter().map(|(t, _)| t).collect();
        assert_eq!(
            texts,
            ["x{}", "y{}", "@import 'x.css'; @import 'y.css'; a{}"]
        );
    }

    /// A sheet the caller says is foreign makes its imports foreign, at
    /// any depth and through a `data:` sheet; the page's own sheets, and
    /// a `style` element's imports, are not.
    #[test]
    fn a_foreign_sheets_imports_are_foreign() {
        let (_, mut sheets, _budget) = page(
            "<link rel=stylesheet href=https://cdn.example/a.css>\
             <link rel=stylesheet href=/own.css>\
             <style>@import '/s.css';</style>",
            "https://example.org/",
        );
        let at = |sheets: &Sheets, url: &str| {
            sheets
                .entries
                .iter()
                .position(|entry| entry.url.as_ref().is_some_and(|u| u.as_str() == url))
                .unwrap()
        };
        let cdn = at(&sheets, "https://cdn.example/a.css");
        sheets.foreign(cdn);
        reply(
            &mut sheets,
            "https://cdn.example/a.css",
            "@import 'https://example.org/me.css'; \
             @import 'data:text/css,@import \"https://example.org/deep.css\";';",
        );
        reply(
            &mut sheets,
            "https://example.org/own.css",
            "@import '/o.css';",
        );
        for (url, foreign) in [
            ("https://cdn.example/a.css", true),
            ("https://example.org/me.css", true),
            ("https://example.org/deep.css", true),
            ("https://example.org/own.css", false),
            ("https://example.org/o.css", false),
            ("https://example.org/s.css", false),
        ] {
            assert_eq!(sheets.is_foreign(at(&sheets, url)), foreign, "{url}");
        }
        assert!(!sheets.is_foreign(usize::MAX), "none past the entries");
    }

    #[test]
    fn an_import_is_joined_against_the_url_its_sheet_answered_from() {
        let (_, mut sheets, _budget) =
            page("<link rel=stylesheet href=/a.css>", "https://example.org/");
        answer(
            &mut sheets,
            "https://example.org/a.css",
            "https://example.org/css/a.css",
            Some("text/css"),
            b"@import 'b.css';",
        );
        assert_eq!(
            sheets.wanted().map(|(_, url)| url),
            Some("https://example.org/css/b.css")
        );
    }

    #[test]
    fn a_link_defaults_to_the_pages_encoding_and_a_label_beats_a_charset_rule() {
        let budget = Budget::new(64 << 20).unwrap();
        let tree = Tree::parse(
            "<link rel=stylesheet href=a.css><link rel=stylesheet href=b.css>",
            Source::Markup,
            &budget,
        )
        .unwrap();
        let url = Url::parse("https://example.org/").unwrap();
        let mut sheets = Sheets::new(&tree, &url, Encoding::Windows1252, &budget).unwrap();
        // No label, no rule: the page's windows-1252.
        answer(
            &mut sheets,
            "https://example.org/a.css",
            "https://example.org/a.css",
            Some("text/css"),
            b"a{content:'\xe9'}",
        );
        // The content-type's label before the sheet's own rule.
        answer(
            &mut sheets,
            "https://example.org/b.css",
            "https://example.org/b.css",
            Some("text/css; charset=utf-8"),
            b"@charset \"windows-1252\"; b{content:'\xc3\xa9'}",
        );
        sheets.finish();
        let texts: Vec<_> = order(&tree, &sheets).into_iter().map(|(t, _)| t).collect();
        assert_eq!(
            texts,
            [
                "a{content:'\u{e9}'}",
                "@charset \"windows-1252\"; b{content:'\u{e9}'}"
            ]
        );
    }

    #[test]
    fn the_head_ends_at_another_statement_and_a_bad_string_resumes_at_its_newline() {
        assert!(imports("@namespace svg url(x); @import 'a.css';").is_empty());
        assert_eq!(imports("@layer x; @import 'a.css';").len(), 1);
        // The bad string ends at the newline; the statement at the `;`
        // after it, so neither `a` nor anything of it is fetched.
        assert_eq!(
            imports("@import 'a;b\n c; @import 'd.css';"),
            [("d.css".to_string(), String::new())]
        );
    }

    #[test]
    fn a_charset_rule_is_read_exactly_as_css_syntax_has_it() {
        assert_eq!(
            charset_rule(b"@charset \"utf-16le\";"),
            Some(Encoding::Utf8)
        );
        assert_eq!(
            charset_rule(b"@charset \"windows-1252\"; a{}"),
            Some(Encoding::Windows1252)
        );
        // A label holding `;` or `"`, or a rule past the first 1024 bytes.
        assert_eq!(charset_rule(b"@charset \"windows-1252;x\";"), None);
        assert_eq!(charset_rule(b"@charset \"a\"b\";"), None);
        let mut far = b"@charset \"".to_vec();
        far.extend(std::iter::repeat_n(b'x', 1020));
        far.extend(b"\";");
        assert_eq!(charset_rule(&far), None);
        assert_eq!(charset_rule(b"@charset 'utf-8';"), None);
    }

    #[test]
    fn a_data_urls_fragment_is_left_out_and_a_page_naming_no_sheet_needs_none() {
        assert_eq!(data("data:text/css,a{}#frag").unwrap().2, b"a{}");
        let tree = |markup: &str| {
            let budget = Budget::new(1 << 20).unwrap();
            Tree::parse(markup, Source::Markup, &budget).unwrap()
        };
        assert!(!Sheets::needed(&tree("<style>a{}</style><p>x")));
        assert!(Sheets::needed(&tree("<style>@import 'a.css';</style>")));
        assert!(Sheets::needed(&tree("<link rel=stylesheet href=a.css>")));
    }
}
