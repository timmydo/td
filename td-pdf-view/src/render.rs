//! The render thread (DESIGN.md, "The render thread"): it owns the
//! document's bytes and the `Document` over them until the window lets
//! it go, for a handed document or at its end, and paints one tile or reads one page's text at a
//! time into a picture for the window.
//! They meet in one mailbox under the window's budget, one job asked and one
//! answer, so nothing queues and neither waits on the other's work.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

use crate::security::Password;
use crate::text::PageText;
use td_alloc::{Budget, BudgetShared, BudgetVec, Charge};
use td_pdf::{Document, Effort};
use td_pdf_paint::view::{Key, Layout};
use td_pdf_paint::{draw_list, draw_tile, extent, Error, Faces, List, Request, Tile};
use td_ui::face_file::{self, Family};
use td_ui::picture::Fitted;

/// A document's object store, which grows as pages are read
/// (td-pdf/DESIGN.md §2).
const STORE_BYTES: usize = 512 << 20;
/// The budget of the document the program is given: its bytes, at most
/// what `main` reads on this machine, its store, and the budget's own
/// account, which it charges to itself.
pub const DOCUMENT_BYTES: usize = td_pdf::MAX_INPUT + STORE_BYTES + Budget::metadata_bytes();

/// A budget for the document the program is given.
pub fn document_budget() -> Result<Budget, td_alloc::BudgetError> {
    Budget::new(DOCUMENT_BYTES)
}
/// The largest document the portal hands over that is read; the portal's
/// own bound is lower.
pub const HANDED: usize = 256 << 20;
/// A handed document's budget. The application's memory limit is reckoned
/// from two of these (recipes/src/recipes/pdf.rs).
pub const HANDED_BYTES: usize = HANDED + STORE_BYTES;
/// Each tile's budget: td-pdf's interpreter, its content streams at
/// eight times `STREAM_LIMIT` (td-pdf/DESIGN.md §2), and the painter's
/// scratch, masks and layers; or the largest picture on a page, whose
/// lossless data and pixels take thirteen bytes a pixel in colour: an A4
/// page scanned at 600 dots an inch is 452 MB.
pub const TILE_BYTES: usize = 512 << 20;
/// One stream's decoded bytes at most.
pub const STREAM_LIMIT: usize = 16 << 20;
/// td-pdf's work for one tile, and the painter's own.
pub const TILE_WORK: u64 = 1 << 34;
/// td-pdf's work to open the document and lay out its pages, before
/// any window: its cross-reference, repaired if it must be, and its page
/// tree.
pub const OPEN_WORK: u64 = 1 << 32;
/// The display lists' budget: the pages near the view, each played once
/// and kept so its tiles are painted without playing it again
/// (td-pdf-paint/DESIGN.md §4).
pub const LIST_BYTES: usize = 128 << 20;
/// The pages whose lists are kept at most, and whose lists did not fit
/// are remembered at most.
pub const MAX_LISTS: usize = 16;

/// A tile painted, its pixels charged to the window's cache.
pub struct Painted {
    pub picture: Fitted,
    pub charge: Charge,
}

pub struct Done {
    pub key: Key,
    pub result: Result<Painted, Error>,
}

enum Job {
    Tile(Key, Tile),
    Text(usize),
}

struct State {
    password: Option<Password>,
    copy: bool,
    asked: Option<Job>,
    text: Option<Result<PageText, td_pdf::Error>>,
    done: Option<Done>,
    quit: bool,
}

struct Mailbox {
    state: Mutex<State>,
    wake: Condvar,
    cancel: AtomicBool,
}

impl Mailbox {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The window's end of the mailbox.
pub struct Renderer {
    locked: Option<BudgetShared<Opened>>,
    mailbox: BudgetShared<Mailbox>,
    /// Joined when the window lets it go, once it has stopped.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Renderer {
    pub fn locked(&self) -> bool {
        self.locked.is_some()
    }

    pub fn copy_allowed(&self) -> bool {
        self.mailbox.lock().copy
    }

    pub fn submit(&self, password: Password) {
        self.mailbox.lock().password = Some(password);
        self.mailbox.wake.notify_one();
    }

    pub fn unlock(&mut self) -> Option<Result<Layout, Refused>> {
        let result = self
            .locked
            .as_ref()?
            .result
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()?;
        if result.is_ok() {
            self.locked = None;
        }
        Some(result)
    }

    /// Asks for `tile` of the page `key` names; the one asked before must
    /// be taken first.
    pub fn ask(&self, key: Key, tile: Tile) {
        self.mailbox.cancel.store(false, Ordering::Relaxed);
        self.mailbox.lock().asked = Some(Job::Tile(key, tile));
        self.mailbox.wake.notify_one();
    }

    pub fn take_text(&self) -> Option<Result<PageText, td_pdf::Error>> {
        self.mailbox.lock().text.take()
    }

    pub fn ask_text(&self, page: usize) {
        self.mailbox.cancel.store(false, Ordering::Relaxed);
        self.mailbox.lock().asked = Some(Job::Text(page));
        self.mailbox.wake.notify_one();
    }

    /// Stops the tile being painted: it comes back `Cancelled`.
    pub fn cancel(&self) {
        self.mailbox.cancel.store(true, Ordering::Relaxed);
    }

    /// The tile painted, if one is.
    pub fn take(&self) -> Option<Done> {
        self.mailbox.lock().done.take()
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.cancel();
        self.mailbox.lock().quit = true;
        self.mailbox.wake.notify_one();
        if let Some(thread) = self.thread.take() {
            // A tile it was painting stops at its next primitive.
            let _ = std::thread::JoinHandle::join(thread);
        }
    }
}

/// Why the document did not open.
#[derive(Debug)]
pub enum Refused {
    Pdf(td_pdf::Error),
    Resources,
    Thread,
}

impl core::fmt::Display for Refused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Pdf(error) => error.fmt(f),
            Self::Resources => f.write_str("not enough memory for the document"),
            Self::Thread => f.write_str("the render thread did not start"),
        }
    }
}

/// Starts the render thread over `bytes`: it opens the document and
/// gives its pages' sizes, laid out under `window`, before it takes any
/// tile. `cache` takes each painted tile's pixels.
pub fn start(
    bytes: BudgetVec<u8>,
    document: Budget,
    window: &Budget,
    cache: Budget,
) -> Result<(Renderer, Layout), Refused> {
    let mailbox = BudgetShared::new(
        window,
        Mailbox {
            state: Mutex::new(State {
                asked: None,
                password: None,
                copy: false,
                text: None,
                done: None,
                quit: false,
            }),
            wake: Condvar::new(),
            cancel: AtomicBool::new(false),
        },
    )
    .map_err(|_| Refused::Resources)?;
    let theirs = mailbox.try_clone().map_err(|_| Refused::Resources)?;
    let opened = BudgetShared::new(window, Opened::new()).map_err(|_| Refused::Resources)?;
    let told = opened.try_clone().map_err(|_| Refused::Resources)?;
    let layout_budget = window.try_clone().map_err(|_| Refused::Resources)?;
    let spawned = std::thread::Builder::new().spawn(move || {
        run(bytes, document, layout_budget, cache, &theirs, &told);
    });
    let thread = spawned.map_err(|_| Refused::Thread)?;
    // Let go on a refusal below, it stops the thread and joins it.
    let mut renderer = Renderer {
        locked: None,
        mailbox,
        thread: Some(thread),
    };
    let layout = match opened.wait() {
        Err(Refused::Pdf(td_pdf::Error::Password)) => {
            renderer.locked = Some(opened);
            Layout::new(window).map_err(|_| Refused::Resources)?
        }
        result => result?,
    };
    Ok((renderer, layout))
}

/// The document's opening, told once per attempt.
struct Opened {
    result: Mutex<Option<Result<Layout, Refused>>>,
    wake: Condvar,
}

impl Opened {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            wake: Condvar::new(),
        }
    }

    fn tell(&self, result: Result<Layout, Refused>) {
        let mut slot = self.result.lock().unwrap_or_else(|p| p.into_inner());
        *slot = Some(result);
        self.wake.notify_one();
    }

    fn wait(&self) -> Result<Layout, Refused> {
        let mut slot = self.result.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(result) = slot.take() {
                return result;
            }
            slot = self.wake.wait(slot).unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// The pinned face of `family`'s regular style, or none, said once.
fn face(family: Family, sans: bool) -> Option<Vec<u8>> {
    let read = family
        .find(&family.host_places())
        .and_then(|dir| face_file::read(&dir, family.regular));
    match read {
        Ok(bytes) => Some(bytes),
        Err(why) => {
            eprintln!(
                "td-pdf-view: {why}; {} ({})",
                if sans {
                    "text in fonts the document does not embed is not drawn"
                } else {
                    "Noto Sans stands in for it where it can"
                },
                face_file::INSTALL_HINT
            );
            None
        }
    }
}

fn run(
    bytes: BudgetVec<u8>,
    document: Budget,
    layout: Budget,
    cache: Budget,
    mailbox: &Mailbox,
    opened: &Opened,
) {
    let mut password = Password::new();
    let mut doc = loop {
        let mut effort = Effort::new(OPEN_WORK, &mailbox.cancel);
        match Document::open_with(
            &bytes,
            &document,
            STREAM_LIMIT,
            &mut effort,
            Some(&password),
        ) {
            Ok(doc) => break doc,
            Err(td_pdf::Error::Password) => {
                drop(password);
                opened.tell(Err(Refused::Pdf(td_pdf::Error::Password)));
                let mut state = mailbox.lock();
                password = loop {
                    if state.quit {
                        return;
                    }
                    if let Some(next) = state.password.take() {
                        break next;
                    }
                    state = mailbox.wake.wait(state).unwrap_or_else(|p| p.into_inner());
                };
            }
            Err(error) => return opened.tell(Err(Refused::Pdf(error))),
        }
    };
    drop(password);
    mailbox.lock().copy = doc.copy_allowed();
    let laid = (|| {
        let mut laid = Layout::new(&layout).ok()?;
        for index in 0..doc.page_count() {
            let (width, height) = doc
                .page(index)
                .map_or((0.0, 0.0), |page| extent(&page, 1.0));
            laid.add(width, height).ok()?;
        }
        Some(laid)
    })();
    match laid {
        Some(laid) => opened.tell(Ok(laid)),
        None => return opened.tell(Err(Refused::Resources)),
    }
    // The faces are read once the window asks for its first job, so a
    // window that never opens reads and says nothing of them.
    let Some(first) = next(mailbox) else {
        return;
    };
    let sans = face(Family::SANS, true);
    let serif = face(Family::SERIF, false);
    let mono = face(Family::MONO, false);
    let faces = Faces::new(sans.as_deref(), serif.as_deref(), mono.as_deref());
    // None without room for any list: then each tile plays its page.
    let mut lists = Lists::new();
    let mut asked = Some(first);
    while let Some(job) = asked.take().or_else(|| next(mailbox)) {
        let (key, tile) = match job {
            Job::Tile(key, tile) => (key, tile),
            Job::Text(index) => {
                let list = lists
                    .as_ref()
                    .and_then(|lists| lists.kept.iter().find(|(at, _)| *at == index))
                    .map(|(_, list)| list);
                let result = read_text(&mut doc, index, list, &faces, &layout, &mailbox.cancel);
                mailbox.lock().text = Some(result);
                continue;
            }
        };
        let result = paint(
            &mut doc,
            key,
            tile,
            &faces,
            &cache,
            lists.as_mut(),
            &mailbox.cancel,
        );
        mailbox.lock().done = Some(Done { key, result });
    }
}

fn read_text(
    doc: &mut Document<'_>,
    index: usize,
    list: Option<&List>,
    faces: &Faces<'_>,
    window: &Budget,
    cancel: &AtomicBool,
) -> Result<PageText, td_pdf::Error> {
    if cancel.load(Ordering::Relaxed) {
        return Err(td_pdf::Error::Cancelled);
    }
    let page = doc.page(index).ok_or(td_pdf::Error::Resources)?;
    PageText::read(&page, faces, window, cancel, |reader| {
        if let Some(list) = list {
            return list.play(reader);
        }
        let scratch = Budget::new(TILE_BYTES)?;
        let mut effort = Effort::new(TILE_WORK, cancel);
        doc.draw_page(&page, reader, &scratch, STREAM_LIMIT, &mut effort)?;
        Ok(())
    })
}

/// The next job asked, waiting for one; none once the window has gone.
fn next(mailbox: &Mailbox) -> Option<Job> {
    let mut state = mailbox.lock();
    loop {
        if state.quit {
            return None;
        }
        if let Some(asked) = state.asked.take() {
            return Some(asked);
        }
        state = mailbox.wake.wait(state).unwrap_or_else(|p| p.into_inner());
    }
}

fn paint(
    doc: &mut Document<'_>,
    key: Key,
    tile: Tile,
    faces: &Faces<'_>,
    cache: &Budget,
    lists: Option<&mut Lists>,
    cancel: &AtomicBool,
) -> Result<Painted, Error> {
    // A tile cancelled while it waited takes nothing.
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Pdf(td_pdf::Error::Cancelled));
    }
    let resources = Error::Pdf(td_pdf::Error::Resources);
    let page = doc.page(key.page).ok_or(Error::Tile)?;
    let bytes = tile
        .width
        .checked_mul(tile.height)
        .and_then(|n| n.checked_mul(4))
        .ok_or(Error::Tile)?;
    let charge = cache.charge(bytes).map_err(|_| resources)?;
    let mut picture = Fitted::transparent(cache, tile.width, tile.height).ok_or(resources)?;
    let budget = Budget::new(TILE_BYTES).map_err(|_| resources)?;
    let list = match lists {
        Some(lists) => lists.list(doc, key.page, &page, faces, &budget, cancel)?,
        None => None,
    };
    let request = Request {
        page: &page,
        scale: f64::from_bits(key.zoom),
        tile,
        faces,
        budget: &budget,
        stream_limit: STREAM_LIMIT,
        work: TILE_WORK,
        cancel,
    };
    match list {
        Some(list) => draw_list(list, &request, &mut picture.bgra)?,
        None => {
            let mut effort = Effort::new(TILE_WORK, cancel);
            draw_tile(doc, &request, &mut effort, &mut picture.bgra)?
        }
    };
    Ok(Painted { picture, charge })
}

/// The pages' display lists the render thread keeps, under their own
/// budget.
struct Lists {
    budget: Budget,
    /// Each page's list, the one used last at the end.
    kept: BudgetVec<(usize, List)>,
    /// Pages whose list did not fit with no other kept, which are painted
    /// from the document, the one met last at the end.
    unfit: BudgetVec<usize>,
}

impl Lists {
    fn new() -> Option<Self> {
        Self::within(LIST_BYTES)
    }

    fn within(bytes: usize) -> Option<Self> {
        let budget = Budget::new(bytes).ok()?;
        // Spelled through td_alloc, as the allocation guard reads it.
        let kept = td_alloc::BudgetVec::with_capacity(&budget, MAX_LISTS).ok()?;
        let unfit = td_alloc::BudgetVec::with_capacity(&budget, MAX_LISTS).ok()?;
        Some(Self {
            budget,
            kept,
            unfit,
        })
    }

    /// The list of page `index`, played into the cache the first time it
    /// is asked, with `scratch` for the play; none for a page whose list
    /// does not fit even alone, which is painted from the document.
    fn list(
        &mut self,
        doc: &mut Document<'_>,
        index: usize,
        page: &td_pdf::Page,
        faces: &Faces<'_>,
        scratch: &Budget,
        cancel: &AtomicBool,
    ) -> Result<Option<&List>, Error> {
        let held = self.kept.as_slice().iter().position(|(at, _)| *at == index);
        if let Some(entry) = held.and_then(|at| self.kept.remove(at)) {
            // Within the capacity its removal left.
            let _ = self.kept.push_within_capacity(entry);
            return Ok(self.kept.as_slice().last().map(|(_, list)| list));
        }
        if self.unfit.as_slice().contains(&index) {
            return Ok(None);
        }
        loop {
            let mut effort = Effort::new(TILE_WORK, cancel);
            let played = List::record(
                doc,
                page,
                faces,
                &self.budget,
                scratch,
                STREAM_LIMIT,
                &mut effort,
            )?;
            match played {
                Some(list) => {
                    // The oldest goes only for a list played whole, not
                    // for a play cancelled or refused.
                    if self.kept.len() >= MAX_LISTS {
                        self.kept.remove(0);
                    }
                    let _ = self.kept.push_within_capacity((index, list));
                    return Ok(self.kept.as_slice().last().map(|(_, list)| list));
                }
                // The others let go make room for it, once.
                None if !self.kept.is_empty() => self.kept.clear(),
                None => break,
            }
        }
        if self.unfit.len() >= MAX_LISTS {
            self.unfit.remove(0);
        }
        let _ = self.unfit.push_within_capacity(index);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_pdf_paint::view::{Layout, View};

    /// One 100 by 100 page, red over its bottom half.
    fn document() -> Vec<u8> {
        fixture(b"1 0 0 rg 0 0 100 50 re f", "")
    }

    fn fixture(content: &[u8], settings: &str) -> Vec<u8> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R {settings} >>"),
            format!(
                "<< /Length {} >>\nstream\n{}\nendstream",
                content.len(),
                String::from_utf8_lossy(content)
            ),
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let at = out.len();
        let mut table = format!("xref\n0 {}\n0000000000 65535 f\r\n", offsets.len() + 1);
        for offset in offsets {
            table += &format!("{offset:010} 00000 n\r\n");
        }
        table += &format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{at}\n%%EOF\n",);
        out.extend_from_slice(table.as_bytes());
        out
    }

    #[test]
    fn rotated_replacement_text_covers_the_span_with_and_without_a_list() {
        let data = fixture(b"BT /F 10 Tf 3 Tr 10 70 Td /Span << /ActualText (word) >> BDC (xxx) Tj EMC (!) Tj ET",
            "/Rotate 90 /CropBox [5 20 95 95] /UserUnit 2 /Resources << /Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>");
        opened(&data, |doc, page| {
            let mut lists = Lists::new().unwrap();
            let window = Budget::new(4 << 20).unwrap();
            let cancel = AtomicBool::new(false);
            let faces = Faces::none();
            let list = lists
                .list(doc, 0, page, &faces, &window, &cancel)
                .unwrap()
                .unwrap();
            for source in [None, Some(list)] {
                let text = read_text(doc, 0, source, &faces, &window, &cancel).unwrap();
                assert_eq!(text.value, "word!");
                // Start of the first and end of the third glyph.
                for y in [11.0, 39.0] {
                    let span = text.at(0, 103.0, y, false).unwrap();
                    assert_eq!(text.value.get(span.start..span.end), Some("word"));
                }
                assert!(text.at(0, 80.0, 11.0, false).is_none());
            }
            cancel.store(true, Ordering::Relaxed);
            assert!(matches!(
                read_text(doc, 0, Some(list), &faces, &window, &cancel),
                Err(td_pdf::Error::Cancelled)
            ));
        });
    }

    #[test]
    fn a_replacement_needs_one_visible_glyph_anywhere_in_its_span() {
        let data = fixture(b"BT /F 10 Tf 3 Tr 10 70 Td /Span << /ActualText (word) >> BDC (xxx) Tj EMC (!) Tj 0 -60 Td /Span << /ActualText (hidden) >> BDC (x) Tj EMC ET",
            "/CropBox [16 20 95 95] /Resources << /Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>");
        opened(&data, |doc, _| {
            let text = read_text(
                doc,
                0,
                None,
                &Faces::none(),
                &Budget::new(4 << 20).unwrap(),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(text.value, "word!");
            assert_eq!(text.at(0, 1.0, 24.0, false).unwrap().end, 4);
        });
    }

    #[test]
    fn only_visible_text_sets_the_baseline_for_spacing() {
        let data = fixture(b"BT /F 10 Tf 3 Tr 10 70 Td (A) Tj /Span << /ActualText () >> BDC (x) Tj EMC (B) Tj 1 0 0 1 200 190 Tm (x) Tj 1 0 0 1 25 70 Tm (C) Tj ET",
            "/Resources << /Font << /F << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>");
        opened(&data, |doc, _| {
            let text = read_text(
                doc,
                0,
                None,
                &Faces::none(),
                &Budget::new(4 << 20).unwrap(),
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(text.value, "A BC");
        });
    }

    fn started(data: &[u8]) -> Result<(Renderer, Layout), Refused> {
        let document = Budget::new(16 << 20).unwrap();
        let mut bytes = BudgetVec::new(&document).unwrap();
        bytes.try_extend_from_slice(data).unwrap();
        let window = Budget::new(1 << 20).unwrap();
        let cache = Budget::new(16 << 20).unwrap();
        start(bytes, document, &window, cache)
    }

    fn wait(renderer: &Renderer) -> Done {
        loop {
            if let Some(done) = renderer.take() {
                return done;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn a_tile_asked_comes_back_painted() {
        let (renderer, layout) = started(&document()).unwrap();
        assert_eq!(layout.size(0), Some((100.0, 100.0)));
        let view = View::new(&layout, 124, 124, 1.0);
        let mut first = None;
        view.tiles(&layout, &mut |placed| {
            first.get_or_insert(placed);
        });
        let placed = first.unwrap();
        renderer.ask(placed.key, placed.tile);
        let done = wait(&renderer);
        assert_eq!(done.key, placed.key);
        let painted = done.result.unwrap();
        assert_eq!((painted.picture.width, painted.picture.height), (100, 100));
        assert_eq!(painted.picture.pixel(50, 25), Some([255, 255, 255, 255]));
        assert_eq!(painted.picture.pixel(50, 75), Some([0, 0, 255, 255]));
        assert_eq!(painted.charge.bytes(), 100 * 100 * 4);
    }

    #[test]
    fn a_tile_cancelled_comes_back_cancelled_or_painted() {
        let (renderer, layout) = started(&document()).unwrap();
        let view = View::new(&layout, 124, 124, 1.0);
        let mut first = None;
        view.tiles(&layout, &mut |placed| {
            first.get_or_insert(placed);
        });
        let placed = first.unwrap();
        renderer.ask(placed.key, placed.tile);
        renderer.cancel();
        match wait(&renderer).result {
            Ok(_) | Err(Error::Pdf(td_pdf::Error::Cancelled)) => {}
            Err(other) => panic!("{other:?}"),
        }
        // Asked again, it paints.
        renderer.ask(placed.key, placed.tile);
        assert!(wait(&renderer).result.is_ok());
    }

    /// The document's first page, with what painting a tile of it needs.
    fn opened(data: &[u8], run: impl FnOnce(&mut Document<'_>, &td_pdf::Page)) {
        let document = Budget::new(16 << 20).unwrap();
        let never = AtomicBool::new(false);
        let mut effort = Effort::new(OPEN_WORK, &never);
        let mut doc = Document::open(data, &document, STREAM_LIMIT, &mut effort).unwrap();
        let page = doc.page(0).unwrap();
        run(&mut doc, &page);
    }

    #[test]
    fn a_page_is_played_once_and_its_list_kept() {
        opened(&document(), |doc, page| {
            let mut lists = Lists::new().unwrap();
            let scratch = Budget::new(TILE_BYTES).unwrap();
            let cancel = AtomicBool::new(false);
            let faces = Faces::none();
            let first = lists
                .list(doc, 0, page, &faces, &scratch, &cancel)
                .unwrap()
                .map(|list| list as *const List);
            assert!(first.is_some());
            let again = lists
                .list(doc, 0, page, &faces, &scratch, &cancel)
                .unwrap()
                .map(|list| list as *const List);
            assert_eq!(first, again, "the list kept, not played again");
            assert_eq!(lists.kept.len(), 1);
        });
    }

    #[test]
    fn a_page_whose_list_does_not_fit_is_painted_from_the_document() {
        opened(&document(), |doc, page| {
            // Room for the stores of lists kept and pages unfit, and for
            // no list.
            let stores =
                MAX_LISTS * (core::mem::size_of::<(usize, List)>() + core::mem::size_of::<usize>());
            let mut lists = Lists::within(Budget::metadata_bytes() + stores + 64).unwrap();
            let scratch = Budget::new(TILE_BYTES).unwrap();
            let cancel = AtomicBool::new(false);
            let faces = Faces::none();
            let list = lists.list(doc, 0, page, &faces, &scratch, &cancel).unwrap();
            assert!(list.is_none());
            assert_eq!(lists.unfit.as_slice(), [0]);
            let key = Key {
                page: 0,
                zoom: 1f64.to_bits(),
                column: 0,
                row: 0,
            };
            let tile = Tile {
                left: 0,
                top: 0,
                width: 100,
                height: 100,
            };
            let cache = Budget::new(1 << 20).unwrap();
            let painted = paint(doc, key, tile, &faces, &cache, Some(&mut lists), &cancel).unwrap();
            assert_eq!(painted.picture.pixel(50, 75), Some([0, 0, 255, 255]));
        });
    }

    /// Asks `lists` for page `index` (each a play of the same page), and
    /// says whether it came back a list.
    fn ask(lists: &mut Lists, doc: &mut Document<'_>, page: &td_pdf::Page, index: usize) -> bool {
        let scratch = Budget::new(TILE_BYTES).unwrap();
        let cancel = AtomicBool::new(false);
        lists
            .list(doc, index, page, &Faces::none(), &scratch, &cancel)
            .unwrap()
            .is_some()
    }

    fn kept(lists: &Lists) -> Vec<usize> {
        lists.kept.as_slice().iter().map(|(at, _)| *at).collect()
    }

    #[test]
    fn the_list_used_least_lately_goes_first() {
        opened(&document(), |doc, page| {
            let mut lists = Lists::new().unwrap();
            for index in 0..MAX_LISTS {
                assert!(ask(&mut lists, doc, page, index));
            }
            // Page 0 used again goes to the end; page 1 is then the oldest.
            assert!(ask(&mut lists, doc, page, 0));
            assert!(ask(&mut lists, doc, page, MAX_LISTS));
            let mut expected: Vec<usize> = (2..MAX_LISTS).collect();
            expected.extend([0, MAX_LISTS]);
            assert_eq!(kept(&lists), expected);
        });
    }

    #[test]
    fn a_list_refused_lets_the_others_go_and_plays_once_more() {
        opened(&document(), |doc, page| {
            // The least room one list fits in: its stores grow by what
            // the budget has, so a list takes more where there is more.
            let stores =
                MAX_LISTS * (core::mem::size_of::<(usize, List)>() + core::mem::size_of::<usize>());
            let base = Budget::metadata_bytes() + stores;
            let least = (0..1 << 16)
                .step_by(8)
                .find(|&extra| ask(&mut Lists::within(base + extra).unwrap(), doc, page, 0))
                .unwrap();
            // Room for one list and half another: the second is refused
            // beside the first, and fits once the first is let go.
            let mut lists = Lists::within(base + least + least / 2).unwrap();
            assert!(ask(&mut lists, doc, page, 0));
            assert!(ask(&mut lists, doc, page, 1));
            assert_eq!(kept(&lists), [1]);
            assert!(lists.unfit.is_empty());
        });
    }

    #[test]
    fn a_play_cancelled_lets_no_list_go() {
        opened(&document(), |doc, page| {
            let mut lists = Lists::new().unwrap();
            for index in 0..MAX_LISTS {
                assert!(ask(&mut lists, doc, page, index));
            }
            let scratch = Budget::new(TILE_BYTES).unwrap();
            let cancel = AtomicBool::new(true);
            let played = lists.list(doc, MAX_LISTS, page, &Faces::none(), &scratch, &cancel);
            assert!(matches!(played, Err(Error::Pdf(td_pdf::Error::Cancelled))));
            let all: Vec<usize> = (0..MAX_LISTS).collect();
            assert_eq!(kept(&lists), all);
        });
    }

    #[test]
    fn pages_remembered_unfit_are_the_last_sixteen() {
        opened(&document(), |doc, page| {
            let stores =
                MAX_LISTS * (core::mem::size_of::<(usize, List)>() + core::mem::size_of::<usize>());
            let mut lists = Lists::within(Budget::metadata_bytes() + stores + 64).unwrap();
            for index in 0..=MAX_LISTS {
                assert!(!ask(&mut lists, doc, page, index));
            }
            let expected: Vec<usize> = (1..=MAX_LISTS).collect();
            assert_eq!(lists.unfit.as_slice(), expected.as_slice());
        });
    }

    #[test]
    fn a_tile_is_painted_from_its_pages_list() {
        opened(&document(), |doc, _| {
            let mut lists = Lists::new().unwrap();
            let cancel = AtomicBool::new(false);
            let cache = Budget::new(1 << 20).unwrap();
            let key = Key {
                page: 0,
                zoom: 1f64.to_bits(),
                column: 0,
                row: 0,
            };
            // The bottom half's tile, then the top half's, both of one list.
            for (top, colour) in [(50, [0, 0, 255, 255]), (0, [255, 255, 255, 255])] {
                let tile = Tile {
                    left: 0,
                    top,
                    width: 100,
                    height: 50,
                };
                let painted = paint(
                    doc,
                    key,
                    tile,
                    &Faces::none(),
                    &cache,
                    Some(&mut lists),
                    &cancel,
                )
                .unwrap();
                assert_eq!(painted.picture.pixel(50, 25), Some(colour), "{top}");
            }
            assert_eq!(kept(&lists), [0]);
        });
    }

    #[test]
    fn a_document_that_does_not_open_says_why() {
        match started(b"not a document") {
            Err(Refused::Pdf(td_pdf::Error::NotPdf)) => {}
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("opened"),
        }
    }
}
