//! The window (DESIGN.md, "The window"): td-ui's widget window over the
//! view, asking the render thread for the tiles it shows one at a time,
//! keeping those painted in a cache of `MAX_CACHED`, and drawing each
//! page's tiles as pictures over the page's paper.

use core::fmt::Write;

use td_alloc::{Budget, BudgetString, BudgetVec};
use td_pdf_paint::view::{Key, Layout, Placed, View};
use td_ui::picture::Fitted;
use td_ui::raster::{Composition, Draw, Primitive, Raster, Rect, Surface, CHROME};
use td_ui::window::{Clipboard, Flow, Handler, Input};

use crate::render::{Done, Renderer};

/// Tiles kept painted at most: a 512-pixel tile is a mebibyte.
pub const MAX_CACHED: usize = 64;
/// The bytes those tiles are charged to.
pub const CACHE_BYTES: usize = (MAX_CACHED + 1) << 20;
/// How far a line's scroll moves, in pixels at scale one.
const LINE: f64 = 48.0;
/// A page's paper until its tiles are painted.
const PAPER: u32 = 0xffffff;
/// The title's room past the name: `" — page N of M"` at td-pdf's
/// `MAX_PAGES` is 28 bytes.
const TITLE_ROOM: usize = 48;
/// The keys the window binds, as its key list (F1) shows them.
const KEYS: &[(&str, &str)] = &[
    ("Up/Down/j/k/wheel", "scroll a line"),
    ("Left/Right/h/l", "scroll a line across"),
    ("PageDown/Space", "scroll down a window less a line"),
    ("PageUp/Backspace", "scroll up a window less a line"),
    ("Home/g/End/G", "go to the top or the end"),
    ("n/C-PageDown", "go to the next page"),
    ("p/C-PageUp", "go to the previous page"),
    ("+/=/C-+/C-=", "zoom in"),
    ("-/C--", "zoom out"),
    ("0/w/C-0", "fit the width"),
    ("drag", "pan"),
    ("q/Escape/C-q/C-w", "quit"),
];

/// One tile kept: painted, or refused and not asked for again.
struct Cached {
    key: Key,
    picture: Option<Fitted>,
    _charge: Option<td_alloc::Charge>,
    used: u64,
}

pub struct Viewer {
    name: BudgetString,
    title: BudgetString,
    layout: Layout,
    view: View,
    surface: Surface,
    renderer: Renderer,
    cache: BudgetVec<Cached>,
    asked: Option<Key>,
    clock: u64,
    redraw: bool,
    drag: Option<(i64, i64)>,
    quit: bool,
    /// The window's budget, which its key list and what it says of a
    /// failed paint are written under.
    admission: Budget,
}

impl Viewer {
    pub fn new(
        name: BudgetString,
        layout: Layout,
        renderer: Renderer,
        surface: Surface,
        budget: &Budget,
    ) -> Result<Self, td_alloc::BudgetError> {
        let view = View::new(
            &layout,
            surface.width,
            surface.height,
            surface.scale.value() as f64,
        );
        let mut viewer = Self {
            title: td_alloc::BudgetString::with_capacity(budget, name.len() + TITLE_ROOM)?,
            name,
            layout,
            view,
            surface,
            renderer,
            cache: td_alloc::BudgetVec::with_capacity(budget, MAX_CACHED)?,
            asked: None,
            clock: 0,
            redraw: true,
            drag: None,
            quit: false,
            admission: budget.try_clone()?,
        };
        viewer.retitle();
        Ok(viewer)
    }

    /// `name — page N of M`, or `no pages`, within the capacity the title
    /// was given.
    fn retitle(&mut self) {
        let pages = self.layout.pages();
        let current = self.view.current(&self.layout) + 1;
        self.title.clear();
        let _ = self.title.push_str_within_capacity(self.name.as_str());
        let mut digits = [0u8; TITLE_ROOM];
        let mut text = Text {
            bytes: &mut digits,
            len: 0,
        };
        let _ = match pages {
            0 => write!(text, " \u{2014} no pages"),
            _ => write!(text, " \u{2014} page {current} of {pages}"),
        };
        let len = text.len;
        if let Some(said) = digits.get(..len).and_then(|b| core::str::from_utf8(b).ok()) {
            let _ = self.title.push_str_within_capacity(said);
        }
    }

    fn moved(&mut self) {
        self.redraw = true;
        self.retitle();
        self.schedule();
    }

    fn scroll(&mut self, dx: f64, dy: f64) {
        self.view.scroll(&self.layout, dx, dy);
        self.moved();
    }

    fn line(&self) -> f64 {
        LINE * self.view.scale
    }

    fn page_step(&self) -> f64 {
        (self.view.height as f64 - self.line()).max(self.line())
    }

    fn key(&mut self, chord: &str) {
        let (line, page) = (self.line(), self.page_step());
        match chord {
            "Down" | "j" => self.scroll(0.0, line),
            "Up" | "k" => self.scroll(0.0, -line),
            "Right" | "l" => self.scroll(line, 0.0),
            "Left" | "h" => self.scroll(-line, 0.0),
            "PageDown" | " " => self.scroll(0.0, page),
            "PageUp" | "Backspace" => self.scroll(0.0, -page),
            "Home" | "g" => self.scroll(0.0, -self.view.y),
            "End" | "G" => {
                let (_, height) = self.view.extent(&self.layout);
                self.scroll(0.0, height)
            }
            "n" | "C-PageDown" => self.turn(1),
            "p" | "C-PageUp" => self.turn(-1),
            "+" | "=" | "C-+" | "C-=" => {
                self.view.step(&self.layout, true);
                self.moved();
            }
            "-" | "C--" => {
                self.view.step(&self.layout, false);
                self.moved();
            }
            "0" | "w" | "C-0" => {
                self.view.fit_width(&self.layout);
                self.moved();
            }
            "q" | "C-q" | "C-w" | "Escape" => self.quit = true,
            _ => {}
        }
    }

    /// To the top of the page `by` from the current one.
    fn turn(&mut self, by: isize) {
        // From the page at the top, where `go_to` puts the page it turns
        // to, so a turn back undoes a turn on, whatever the pages' size.
        let current = self.view.top(&self.layout);
        let last = self.layout.pages().saturating_sub(1);
        let page = current.saturating_add_signed(by).min(last);
        self.view.go_to(&self.layout, page);
        self.moved();
    }

    fn cached(&self, key: &Key) -> Option<usize> {
        self.cache.iter().position(|cached| cached.key == *key)
    }

    /// Takes a painted tile into the room `schedule` made for it.
    fn keep(&mut self, done: Done) {
        if self.asked == Some(done.key) {
            self.asked = None;
        }
        let (picture, charge) = match done.result {
            Ok(painted) => (Some(painted.picture), Some(painted.charge)),
            // A tile stopped because the view moved on is asked again
            // when it is shown.
            Err(td_pdf_paint::Error::Pdf(td_pdf::Error::Cancelled)) => return,
            Err(error) => {
                eprintln!(
                    "td-pdf-view: page {} could not be drawn: {error}",
                    done.key.page + 1
                );
                (None, None)
            }
        };
        let entry = Cached {
            key: done.key,
            picture,
            _charge: charge,
            used: self.clock,
        };
        if self.cache.len() >= MAX_CACHED && !self.evict() {
            return;
        }
        if let Err(entry) = self.cache.push_within_capacity(entry) {
            drop(entry);
        }
        self.redraw = true;
    }

    /// Lets the tile shown least recently go, if one is not shown now;
    /// whether one went.
    fn evict(&mut self) -> bool {
        let clock = self.clock;
        let oldest = (0..self.cache.len())
            .filter(|&i| self.cache.get(i).is_some_and(|c| c.used != clock))
            .min_by_key(|&i| self.cache.get(i).map(|c| c.used));
        match oldest {
            Some(index) => self.cache.remove(index).is_some(),
            None => false,
        }
    }

    /// Marks the tiles shown as used, asks for the first shown that is
    /// not painted, and cancels a tile asked that is no longer shown.
    /// A tile is asked only once there is room for it among tiles not
    /// shown now, so the cache never lets go of a tile in view to make
    /// room for another, and the tiles of a viewport showing more than
    /// it holds are painted as far as it holds and no further.
    fn schedule(&mut self) {
        self.clock += 1;
        let mut wanted: Option<Placed> = None;
        let mut asked_shown = false;
        let (view, layout) = (self.view, &self.layout);
        let (cache, clock, asked) = (&mut self.cache, self.clock, self.asked);
        view.tiles(layout, &mut |placed| {
            if asked == Some(placed.key) {
                asked_shown = true;
            }
            match cache.iter_mut().find(|cached| cached.key == placed.key) {
                Some(cached) => cached.used = clock,
                None => {
                    if wanted.is_none() && asked != Some(placed.key) {
                        wanted = Some(placed);
                    }
                }
            }
        });
        match (self.asked, wanted) {
            (Some(_), _) if !asked_shown => self.renderer.cancel(),
            (None, Some(placed)) => {
                if self.cache.len() >= MAX_CACHED && !self.evict() {
                    return;
                }
                self.asked = Some(placed.key);
                self.renderer.ask(placed.key, placed.tile);
            }
            _ => {}
        }
    }
}

/// The key list's sections under `admission`: room for the one section
/// is taken before its rows are made, so a list that cannot be held
/// makes nothing and shows the window's own keys alone.
fn key_sections(admission: &impl td_alloc::Reservations) -> Vec<td_ui::keys::Section> {
    let mut sections = Vec::new();
    if td_alloc::reserve_vec_exact(admission, &mut sections, 1).is_err() {
        return sections;
    }
    // Its rows under the same admission, as the section itself.
    let Ok(mut rows) = td_alloc::with_capacity_in(admission, KEYS.len()) else {
        return Vec::new();
    };
    for &pair in KEYS {
        // Within the room just taken, so none takes more.
        let _ = td_alloc::push_in(admission, &mut rows, td_ui::keys::row(pair));
    }
    let section = td_ui::keys::Section { title: "PDF", rows };
    let _ = td_alloc::push_in(admission, &mut sections, section);
    sections
}

/// A fixed buffer `write!` fills, as much as fits.
struct Text<'b> {
    bytes: &'b mut [u8],
    len: usize,
}

impl core::fmt::Write for Text<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let end = self.len.checked_add(s.len()).ok_or(core::fmt::Error)?;
        let room = self.bytes.get_mut(self.len..end).ok_or(core::fmt::Error)?;
        room.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

impl Handler for Viewer {
    fn app_id(&self) -> &str {
        "td-pdf-view"
    }

    fn title(&self) -> &str {
        self.title.as_str()
    }

    fn input(&mut self, input: Input<'_>, _clipboard: &mut dyn Clipboard) -> Flow {
        match input {
            Input::Key { chord, .. } => self.key(chord),
            Input::Wheel { rows, columns } => {
                let line = self.line();
                self.scroll(columns as f64 * line, rows as f64 * line);
            }
            Input::Pointer { phase, x, y, .. } => {
                use td_ui::driven::PointerPhase;
                match phase {
                    PointerPhase::Press => self.drag = Some((x, y)),
                    PointerPhase::Move => {
                        // Only a drag a press began.
                        if let Some((from_x, from_y)) = self.drag {
                            self.drag = Some((x, y));
                            self.scroll((from_x - x) as f64, (from_y - y) as f64);
                        }
                    }
                    PointerPhase::Release => self.drag = None,
                }
            }
            Input::CancelPointer => self.drag = None,
            Input::Resize(surface) => {
                self.surface = surface;
                let scale = surface.scale.value() as f64;
                self.view
                    .fit_to(&self.layout, surface.width, surface.height, scale);
                self.moved();
            }
            Input::Close => self.quit = true,
            _ => {}
        }
        match self.quit {
            true => Flow::Quit,
            false => Flow::Continue,
        }
    }

    fn poll(&mut self, _now: u64) -> Flow {
        if let Some(done) = self.renderer.take() {
            self.keep(done);
            self.schedule();
        }
        match self.quit {
            true => Flow::Quit,
            false => Flow::Continue,
        }
    }

    fn wait_ms(&self, _now: u64) -> u64 {
        if self.asked.is_some() {
            8
        } else {
            100
        }
    }

    fn needs_redraw(&self) -> bool {
        self.redraw
    }

    fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<(), String> {
        self.redraw = false;
        raster
            .paint(&Frame { viewer: self }, surface.bounds())
            .map_err(|error| {
                td_alloc::format_in(&self.admission, format_args!("{error}")).unwrap_or_default()
            })
    }

    fn keys(&self) -> Vec<td_ui::keys::Section> {
        key_sections(&self.admission)
    }

    fn notice(&mut self, message: &str) {
        eprintln!("td-pdf-view: window: {message}");
    }
}

struct Frame<'v> {
    viewer: &'v Viewer,
}

fn rect(x: i64, y: i64, width: usize, height: usize) -> Rect {
    Rect {
        x,
        y,
        width: u32::try_from(width).unwrap_or(u32::MAX),
        height: u32::try_from(height).unwrap_or(u32::MAX),
    }
}

impl Composition for Frame<'_> {
    fn surface(&self) -> Surface {
        self.viewer.surface
    }

    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let viewer = self.viewer;
        let bounds = viewer.surface.bounds();
        td_ui::raster::fill(bounds, CHROME, damage, sink);
        let (view, layout) = (&viewer.view, &viewer.layout);
        view.pages(layout, &mut |_, x, y, w, h| {
            td_ui::raster::fill(rect(x, y, w, h), PAPER, damage, sink);
        });
        view.tiles(layout, &mut |placed| {
            let Some(index) = viewer.cached(&placed.key) else {
                return;
            };
            let place = rect(placed.x, placed.y, placed.tile.width, placed.tile.height);
            if let Some(clip) = place.intersection(damage) {
                sink(Draw {
                    clip,
                    primitive: Primitive::Image {
                        id: index as u64,
                        rect: place,
                    },
                });
            }
        });
    }

    fn picture(&self, id: u64, with: &mut dyn FnMut(&Fitted)) {
        let index = usize::try_from(id).unwrap_or(usize::MAX);
        if let Some(picture) = self
            .viewer
            .cache
            .get(index)
            .and_then(|cached| cached.picture.as_ref())
        {
            with(picture);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_list_is_spelled_as_the_keymap_spells_it() {
        let sections = [td_ui::keys::Section::new("PDF", KEYS)];
        assert_eq!(td_ui::keys::check(&sections), Vec::<String>::new());
    }

    #[test]
    fn the_title_suffix_fits_its_room_at_the_most_pages() {
        let mut bytes = [0u8; TITLE_ROOM];
        let mut text = Text {
            bytes: &mut bytes,
            len: 0,
        };
        let pages = td_pdf::MAX_PAGES;
        assert!(write!(text, " \u{2014} page {pages} of {pages}").is_ok());
        // Past its room, nothing more is written.
        let mut tiny = [0u8; 4];
        let mut text = Text {
            bytes: &mut tiny,
            len: 0,
        };
        assert!(write!(text, "page 1").is_err());
    }

    #[test]
    fn the_key_list_is_made_under_its_admission_or_not_at_all() {
        // The section and its rows are two reservations: either refused,
        // the list is empty.
        for attempts in [0, 1] {
            let refusing = Budget::with_reservation_limit(1 << 20, attempts).unwrap();
            assert!(key_sections(&refusing).is_empty(), "{attempts}");
        }
        let admitting = Budget::with_reservation_limit(1 << 20, 2).unwrap();
        let sections = key_sections(&admitting);
        assert_eq!(sections.len(), 1);
        assert_eq!(td_ui::keys::check(&sections), Vec::<String>::new());
    }
}
