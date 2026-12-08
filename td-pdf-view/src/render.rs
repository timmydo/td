//! The render thread (DESIGN.md, "The render thread"): it owns the
//! document's bytes and the `Document` over them for the window's
//! lifetime, and paints one tile at a time into a picture for the window.
//! They meet in one mailbox under the window's budget, a tile asked and a
//! tile done, so nothing queues and neither waits on the other's work.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

use td_alloc::{Budget, BudgetShared, BudgetVec, Charge};
use td_pdf::{Document, Effort};
use td_pdf_paint::view::{Key, Layout};
use td_pdf_paint::{draw_tile, extent, Error, Faces, Request, Tile};
use td_ui::face_file::{self, Family};
use td_ui::picture::Fitted;

/// The document's budget: its bytes, at most td-pdf's `MAX_INPUT`, and
/// its object store, which grows as pages are read (td-pdf/DESIGN.md §2).
pub const DOCUMENT_BYTES: usize = 768 << 20;
/// Each tile's budget: td-pdf's interpreter, its content streams at
/// eight times `STREAM_LIMIT` (td-pdf/DESIGN.md §2), and the painter's
/// scratch, masks and layers.
pub const TILE_BYTES: usize = 192 << 20;
/// One stream's decoded bytes at most.
pub const STREAM_LIMIT: usize = 16 << 20;
/// td-pdf's work for one tile, and the painter's own.
pub const TILE_WORK: u64 = 1 << 34;
/// td-pdf's work to open the document and lay out its pages, before
/// any window: its cross-reference, repaired if it must be, and its page
/// tree.
pub const OPEN_WORK: u64 = 1 << 32;

/// A tile painted, its pixels charged to the window's cache.
pub struct Painted {
    pub picture: Fitted,
    pub charge: Charge,
}

pub struct Done {
    pub key: Key,
    pub result: Result<Painted, Error>,
}

struct State {
    asked: Option<(Key, Tile)>,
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
    mailbox: BudgetShared<Mailbox>,
    /// Joined when the window lets it go, once it has stopped.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Renderer {
    /// Asks for `tile` of the page `key` names; the one asked before must
    /// be taken first.
    pub fn ask(&self, key: Key, tile: Tile) {
        self.mailbox.cancel.store(false, Ordering::Relaxed);
        self.mailbox.lock().asked = Some((key, tile));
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
    let renderer = Renderer {
        mailbox,
        thread: Some(thread),
    };
    let layout = opened.wait()?;
    Ok((renderer, layout))
}

/// The document's opening, told once.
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
    let never = AtomicBool::new(false);
    let mut effort = Effort::new(OPEN_WORK, &never);
    let mut doc = match Document::open(&bytes, &document, STREAM_LIMIT, &mut effort) {
        Ok(doc) => doc,
        Err(error) => return opened.tell(Err(Refused::Pdf(error))),
    };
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
    // The faces are read once the window first asks for a tile, so a
    // window that never opens reads and says nothing of them.
    let Some(first) = next(mailbox) else {
        return;
    };
    let sans = face(Family::SANS, true);
    let serif = face(Family::SERIF, false);
    let mono = face(Family::MONO, false);
    let faces = Faces::new(sans.as_deref(), serif.as_deref(), mono.as_deref());
    let mut asked = Some(first);
    while let Some((key, tile)) = asked.take().or_else(|| next(mailbox)) {
        let result = paint(&mut doc, key, tile, &faces, &cache, &mailbox.cancel);
        mailbox.lock().done = Some(Done { key, result });
    }
}

/// The next tile asked, waiting for one; none once the window has gone.
fn next(mailbox: &Mailbox) -> Option<(Key, Tile)> {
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
    let mut effort = Effort::new(TILE_WORK, cancel);
    draw_tile(doc, &request, &mut effort, &mut picture.bgra)?;
    Ok(Painted { picture, charge })
}

#[cfg(test)]
mod tests {
    use super::*;
    use td_pdf_paint::view::{Layout, View};

    /// One 100 by 100 page, red over its bottom half.
    fn document() -> Vec<u8> {
        let content = b"1 0 0 rg 0 0 100 50 re f";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R >>".to_string(),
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

    #[test]
    fn a_document_that_does_not_open_says_why() {
        match started(b"not a document") {
            Err(Refused::Pdf(td_pdf::Error::NotPdf)) => {}
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("opened"),
        }
    }
}
