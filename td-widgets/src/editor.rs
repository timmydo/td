//! Display-independent input controller. Adapters supply events, never mutable
//! model access; replay and the future Wayland adapter share this dispatcher.

use crate::editor_error::{Error, Result};
use crate::editor_keys::{Action, Keymap, Profile};
use crate::editor_layout::{Affinity, Caret, Metrics, Viewport, CELL_HEIGHT, CELL_WIDTH};
use crate::editor_model::{Command, Editor, Selection, TabId};
use crate::editor_render::{Geometry, Label, Scene, View};
use crate::editor_text as text;
use td_draw::{Rect, Scrollbar, Surface};
use td_font::prose::Scale;
use td_std::collections::BTreeMap;

const MULTI_CLICK_MILLIS: u64 = 500;
const MULTI_CLICK_SLOP: u64 = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerPhase {
    Press,
    Move,
    Release,
}

pub enum Event<'a> {
    New,
    /// Byte fixture or already-authorized file-adapter completion, not a path.
    Load(&'a [u8]),
    /// Authorized file/directory completion, including directory navigation.
    Open(crate::editor_model::Open<'a>),
    /// Authorized file completion: an absent file must not appear saved.
    MissingFile,
    /// Opaque token for the exact state successfully published by the adapter.
    Saved(crate::editor_model::SavePoint),
    /// A save may or may not have reached the disk: no state of this tab may
    /// read as saved until one is confirmed.
    SaveUnconfirmed(crate::editor_model::TabId),
    /// Single-use, editor/revision-bound approval from the dialog coordinator.
    Discard(crate::editor_dialog::Discard),
    Reload {
        permit: crate::editor_dialog::Reload,
        bytes: &'a [u8],
        missing: bool,
    },
    SelectTab(TabId),
    Close {
        tab: TabId,
        revision: u64,
    },
    Edit {
        tab: TabId,
        revision: u64,
        command: Command,
    },
    /// Complete a successful EOF transfer; admission rechecks its selection.
    Paste(crate::editor_clipboard::Paste),
    /// Delete the captured selection or line after the adapter retains its copy.
    Cut(crate::editor_clipboard::Snapshot),
    Key {
        tab: TabId,
        revision: u64,
        chord: &'a str,
    },
    Resize {
        width: usize,
        height: usize,
        scale: u8,
    },
    /// A pane's place on its host's surface: the document and its
    /// scrollbars within `rect` of `surface`, no bands. Replaces the
    /// geometry whole, as `Resize` does for a window; each is refused on
    /// the other kind of controller.
    Frame {
        rect: Rect,
        surface: Surface,
    },
    /// Show a document without editing it: the dispatcher then admits
    /// selection, motion, go-to-line and find, and typing is ignored.
    ReadOnly {
        tab: TabId,
        enabled: bool,
    },
    /// Let filling rewrap a document, or not: without it Fill Paragraph
    /// and turning Auto Fill on are refused, and their keys ignored.
    Fillable {
        tab: TabId,
        enabled: bool,
    },
    /// Forget every document with its history, views and input state, for
    /// a host's lock: a host then loads afresh, and every revision point
    /// and dialog it held is stale.
    Clear,
    Profile(Profile),
    LineNumbers(bool),
    /// Native minibuffer space above the tabs, not a document overlay.
    PromptRows(usize),
    Wrap {
        tab: TabId,
        revision: u64,
        enabled: bool,
    },
    Scroll {
        tab: TabId,
        revision: u64,
        rows: isize,
        columns: isize,
    },
    Pointer {
        tab: TabId,
        revision: u64,
        phase: PointerPhase,
        /// Caret coordinate; native fractional positions round up.
        x: i64,
        /// Containing-cell coordinate; native fractional positions round down.
        cell_x: i64,
        y: i64,
        extend: bool,
    },
    /// End a native drag without changing focus, selection or key prefixes.
    CancelPointer,
    /// Cancel pending prefix/mark/drag without editing the current selection.
    CancelInput,
    Focus(bool),
    /// Milliseconds since controller creation. Supply a tick immediately before
    /// each timed input event as well as on timer wakes; there is no ambient clock.
    Tick(u64),
}

/// Maximum byte length of a request name returned by Controller::dispatch.
pub const REQUEST_NAME_BYTES: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Changed,
    Created(TabId),
    Prefix,
    /// A request is not successful I/O or a visible menu/dialog.
    Request {
        name: &'static str,
        tab: TabId,
        revision: u64,
    },
    Ignored,
}

impl Outcome {
    fn request(name: &'static str, tab: TabId, revision: u64) -> Result<Self> {
        if name.len() > REQUEST_NAME_BYTES {
            return Err(Error::Limit);
        }
        Ok(Self::Request {
            name,
            tab,
            revision,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TabView {
    pub viewport: Viewport,
    pub affinity: Affinity,
    pub desired_column: Option<usize>,
    pub soft_wrap: bool,
    pub metrics: Metrics,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Drag {
    Text(TabId, usize),
    Scrollbar {
        tab: TabId,
        grab: i64,
        bar: Scrollbar,
        origin: usize,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Click {
    tab: TabId,
    revision: u64,
    x: i64,
    y: i64,
    at: u64,
    count: u8,
    pressed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PointerPosition {
    x: i64,
    cell_x: i64,
    y: i64,
}

impl Click {
    fn near(self, x: i64, y: i64, scale: usize) -> bool {
        let slop = MULTI_CLICK_SLOP.saturating_mul(scale as u64);
        self.x.abs_diff(x) <= slop && self.y.abs_diff(y) <= slop
    }
}

pub struct Controller {
    editor: Editor,
    keys: Keymap,
    tabs: BTreeMap<TabId, TabView>,
    geometry: Geometry,
    line_numbers: bool,
    line_count: Option<(TabId, u64, usize)>,
    mark: Option<TabId>,
    drag: Option<Drag>,
    click: Option<Click>,
    focused: bool,
    caret_visible: bool,
    clock: u64,
    blink_start: u64,
    generation: u64,
    /// The surface pixel whose link the scene underlines (`hover_link`).
    hover: Hover,
}

/// The point `hover_link` was last given and the link `link_at` found
/// under it at `key`: the generation, active tab and revision, so motion
/// walks the layout once per point and a scene of the same state none.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Hover {
    at: Option<(i64, i64)>,
    key: Option<(u64, TabId, u64)>,
    link: Option<core::ops::Range<usize>>,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            editor: Editor::default(),
            keys: Keymap::default(),
            tabs: BTreeMap::new(),
            geometry: Geometry::default().with_line_numbers(Some(1)),
            line_numbers: true,
            line_count: None,
            mark: None,
            drag: None,
            click: None,
            focused: true,
            caret_visible: true,
            clock: 0,
            blink_start: 0,
            generation: 0,
            hover: Hover::default(),
        }
    }
}

impl Controller {
    /// A controller for a pane a host lays out, without line numbers,
    /// placed by `Event::Frame`; until then it is laid out over the
    /// default extent's surface, whole.
    pub fn pane() -> Result<Self> {
        let surface = Surface::new(800, 600, Scale::default())?;
        let geometry = Geometry::pane(surface.bounds(), surface)?;
        Ok(Self {
            geometry,
            line_numbers: false,
            ..Self::default()
        })
    }
    pub fn editor(&self) -> &Editor {
        &self.editor
    }
    pub fn keys(&self) -> &Keymap {
        &self.keys
    }
    pub fn geometry(&self) -> Geometry {
        self.geometry
    }
    pub fn line_numbers(&self) -> bool {
        self.line_numbers
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn focused(&self) -> bool {
        self.focused
    }
    pub fn tab_view(&self, tab: TabId) -> Result<TabView> {
        self.tabs.get(&tab).copied().ok_or(Error::MissingTab)
    }
    /// The link (`td_draw::links`) over the glyph under the surface pixel
    /// `x`, `y` in the active tab's text, which a Control-press follows;
    /// none over anything else, a directory listing or a scrollbar.
    pub fn link_at(
        &self,
        tab: TabId,
        revision: u64,
        x: i64,
        y: i64,
    ) -> Result<Option<core::ops::Range<usize>>> {
        self.checked(tab, revision, true)?;
        let doc = self.editor.document(tab)?;
        let (columns, rows) = self.geometry.grid();
        if doc.directory() || columns == 0 || rows == 0 {
            return Ok(None);
        }
        let state = self.tab_view(tab)?;
        let origin = state.viewport.origin();
        let bars = [
            self.geometry.scrollbar(state.metrics.rows, origin.row),
            self.geometry
                .horizontal_scrollbar(state.metrics.columns, origin.column),
        ];
        // Status is painted last and wins overlaps, as for a press.
        if self.geometry.status().contains(x, y)
            || bars
                .into_iter()
                .flatten()
                .any(|bar| bar.track.contains(x, y))
        {
            return Ok(None);
        }
        let s = self.geometry.scale().value();
        let mut area = self.geometry.document();
        area.width = (columns * CELL_WIDTH * s) as u32;
        area.height = (rows * CELL_HEIGHT * s) as u32;
        if !area.contains(x, y) {
            return Ok(None);
        }
        let (Ok(dx), Ok(dy)) = (usize::try_from(x - area.x), usize::try_from(y - area.y)) else {
            return Ok(None);
        };
        let row = origin.row.saturating_add(dy / s / CELL_HEIGHT);
        let cell_x = origin
            .column
            .saturating_mul(CELL_WIDTH)
            .saturating_add(dx / s);
        let layout = state.viewport.layout(doc, state.soft_wrap)?;
        let Some(visual) = layout.rows().nth(row) else {
            return Ok(None);
        };
        let cell = visual.cells().find(|cell| {
            let left = cell.column.saturating_mul(CELL_WIDTH);
            let right = cell
                .column
                .saturating_add(cell.width)
                .saturating_mul(CELL_WIDTH);
            cell_x >= left && cell_x < right
        });
        Ok(cell.and_then(|cell| td_draw::links::at(doc.text(), cell.bytes.start)))
    }
    /// Points the underline at the link under the surface pixel `x`, `y`
    /// in the active tab's text, or at none: the host's pointer while
    /// Control is held, so the link a Control-press would follow shows
    /// before the press. Whether the link under `at` differs from the one
    /// under the point before, both in the text as it is now: a change
    /// of the text under a still point is that change's own redraw. The
    /// generation does not move.
    pub fn hover_link(&mut self, at: Option<(i64, i64)>) -> bool {
        if at == self.hover.at {
            return false;
        }
        let before = self.hovered_link();
        let link = self.link_under(at);
        let changed = link != before;
        self.hover = Hover {
            at,
            key: self.hover_key(),
            link,
        };
        changed
    }
    /// The link `hover_link` points at, as `link_at` finds it in the
    /// active tab's text now.
    pub fn hovered_link(&self) -> Option<core::ops::Range<usize>> {
        match self.hover_key() {
            Some(key) if self.hover.key == Some(key) => self.hover.link.clone(),
            _ => self.link_under(self.hover.at),
        }
    }
    fn hover_key(&self) -> Option<(u64, TabId, u64)> {
        let tab = self.editor.active()?;
        let revision = self.editor.document(tab).ok()?.revision();
        Some((self.generation, tab, revision))
    }
    fn link_under(&self, at: Option<(i64, i64)>) -> Option<core::ops::Range<usize>> {
        let (x, y) = at?;
        let tab = self.editor.active()?;
        let revision = self.editor.document(tab).ok()?.revision();
        self.link_at(tab, revision, x, y).ok().flatten()
    }
    pub fn scene<'a>(&'a self, labels: &'a [Label<'a>]) -> Result<Scene<'a>> {
        let mut view = View {
            focused: self.focused,
            caret_visible: self.caret_visible,
            ..View::default()
        };
        let mut cached_metrics = None;
        if let Some(tab) = self.editor.active() {
            let state = self.tab_view(tab)?;
            view.origin = state.viewport.origin();
            view.soft_wrap = state.soft_wrap;
            view.affinity = state.affinity;
            cached_metrics = Some(state.metrics);
        }
        Ok(Scene::with_metrics(
            &self.editor,
            self.geometry,
            view,
            labels,
            self.keys.profile(),
            cached_metrics,
        )?
        .link(self.hovered_link()))
    }

    /// Successful commands conservatively dirty the window. Ignored input and
    /// rejected commands do not advance its generation. Check exhaustion first.
    pub fn dispatch(&mut self, event: Event<'_>) -> Result<Outcome> {
        let next = self.generation.checked_add(1).ok_or(Error::Exhausted)?;
        let outcome = self.apply(event)?;
        if outcome != Outcome::Ignored {
            self.generation = next;
        }
        Ok(outcome)
    }

    /// Incidental listing replacement must not switch geometry or reset input
    /// belonging to an unrelated tab while a filesystem job was running.
    pub fn refresh_directory(
        &mut self,
        point: crate::editor_model::RevisionPoint,
        bytes: &[u8],
        caret: usize,
    ) -> Result<()> {
        let generation = self.generation.checked_add(1).ok_or(Error::Exhausted)?;
        let active = self.editor.active().ok_or(Error::MissingTab)?;
        let tab = point.tab;
        let revision = point.revision.checked_add(1).ok_or(Error::Exhausted)?;
        // Listing bytes are escaped ASCII, so decoding cannot move a caret
        // boundary. All remaining admission is inside the atomic model Open.
        if !bytes.is_ascii() || bytes.contains(&b'\r') || caret > bytes.len() {
            return Err(Error::InvalidArgument);
        }
        self.editor.open(crate::editor_model::Open {
            source: Some(point),
            bytes,
            missing: false,
            directory: true,
            existing: None,
        })?;
        self.editor.select_tab(active)?;
        self.editor.dispatch(
            tab,
            revision,
            Command::Select(Selection {
                anchor: caret,
                caret,
            }),
        )?;
        self.tabs.remove(&tab);
        if active == tab {
            self.reset_input();
            self.wake_caret();
        }
        // Active identity/geometry never changed at the controller boundary.
        self.refresh(Some(tab))?;
        self.generation = generation;
        Ok(())
    }

    fn checked(&self, tab: TabId, revision: u64, active: bool) -> Result<()> {
        if self.editor.document(tab)?.revision() != revision {
            return Err(Error::StaleRevision);
        }
        if active && self.editor.active() != Some(tab) {
            return Err(Error::InvalidArgument);
        }
        Ok(())
    }

    fn edit(&mut self, tab: TabId, revision: u64, command: Command) -> Result<Outcome> {
        self.editor.dispatch(tab, revision, command)?;
        self.reset_input();
        self.nonvertical(tab)?;
        Ok(Outcome::Changed)
    }

    /// The tab a text or scrollbar drag in progress belongs to.
    pub fn pointer_drag(&self) -> Option<TabId> {
        self.drag.map(|drag| match drag {
            Drag::Text(tab, _) | Drag::Scrollbar { tab, .. } => tab,
        })
    }

    fn reset_input(&mut self) {
        self.reset_pointer_input();
        self.click = None;
    }
    fn reset_pointer_input(&mut self) {
        self.keys.reset();
        self.mark = None;
        self.drag = None;
    }
    /// Whether the drag in progress is a scrollbar's.
    pub fn scrollbar_drag(&self) -> bool {
        matches!(self.drag, Some(Drag::Scrollbar { .. }))
    }
    fn wake_caret(&mut self) {
        self.blink_start = self.clock;
        self.caret_visible = self.focused;
    }

    // All geometry comes from Geometry; all text comes from private Editor.
    // Thus these checked constructors cannot reject an admitted controller
    // state. Cache metrics by revision, wrap mode and full-cell width.
    fn refresh(&mut self, reveal: Option<TabId>) -> Result<()> {
        let numbers = self.line_numbers
            && !self
                .editor
                .active()
                .and_then(|id| self.editor.document(id).ok())
                .is_some_and(|doc| doc.directory());
        let lines = if !numbers {
            1
        } else if let Some(tab) = self.editor.active() {
            let doc = self.editor.document(tab)?;
            if !self
                .line_count
                .is_some_and(|(id, rev, _)| id == tab && rev == doc.revision())
            {
                let count = doc.text().bytes().filter(|b| *b == b'\n').count() + 1;
                self.line_count = Some((tab, doc.revision(), count));
            }
            self.line_count.map_or(1, |(_, _, count)| count)
        } else {
            self.line_count = None;
            1
        };
        self.geometry = self.geometry.with_line_numbers(numbers.then_some(lines));
        let horizontal = if let Some(tab) = self.editor.active() {
            let doc = self.editor.document(tab)?;
            !self
                .tabs
                .get(&tab)
                .map_or(!doc.directory(), |state| state.soft_wrap)
        } else {
            false
        };
        self.geometry = self.geometry.with_horizontal_scrollbar(horizontal);
        self.tabs.retain(|id, _| self.editor.document(*id).is_ok());
        for (id, doc) in self.editor.tabs() {
            let soft_wrap = self
                .tabs
                .get(&id)
                .map_or(!doc.directory(), |state| state.soft_wrap);
            let (columns, rows) = self.geometry.with_horizontal_scrollbar(!soft_wrap).grid();
            let columns = columns.max(1);
            let rows = rows.max(1);
            let new_view = Viewport::new(columns, rows)?;
            let state = self.tabs.entry(id).or_insert(TabView {
                viewport: new_view,
                affinity: Affinity::Downstream,
                desired_column: None,
                soft_wrap,
                metrics: Metrics {
                    rows: 0,
                    columns: 0,
                },
                revision: doc.revision(),
            });
            let reflow = state.revision != doc.revision()
                || state.viewport.dimensions().0 != columns
                || state.metrics.rows == 0;
            if reflow {
                let layout = new_view.layout(doc, state.soft_wrap)?;
                state.metrics = layout.metrics();
                state.desired_column = None;
                if state.revision != doc.revision() {
                    state.affinity = Affinity::Downstream;
                }
                state.revision = doc.revision();
            }
            if reflow || state.viewport.dimensions() != (columns, rows) {
                state.viewport.resize(
                    columns,
                    rows,
                    state.metrics.rows,
                    state.metrics.columns,
                    state.soft_wrap,
                )?;
            }
            if reveal == Some(id) && self.geometry.grid().0 != 0 && self.geometry.grid().1 != 0 {
                let position = state
                    .viewport
                    .layout(doc, state.soft_wrap)?
                    .position(Caret {
                        byte: doc.selection().caret,
                        affinity: state.affinity,
                    })?;
                state
                    .viewport
                    .reveal(position, state.metrics.rows, state.soft_wrap);
            }
        }
        Ok(())
    }

    fn apply(&mut self, event: Event<'_>) -> Result<Outcome> {
        match event {
            Event::Open(open) => {
                let existing = open.existing.is_some();
                let tab = self.editor.open(open)?;
                if !existing {
                    self.tabs.remove(&tab);
                }
                self.reset_input();
                self.refresh((!existing).then_some(tab))?;
                self.wake_caret();
                Ok(Outcome::Created(tab))
            }
            Event::New | Event::Load(_) | Event::MissingFile => {
                let id = match event {
                    Event::Load(bytes) => self.editor.load_bytes(bytes)?,
                    Event::MissingFile => self.editor.missing_file()?,
                    _ => self.editor.new_tab()?,
                };
                self.reset_input();
                self.refresh(Some(id))?;
                self.wake_caret();
                Ok(Outcome::Created(id))
            }
            Event::Saved(point) => {
                self.editor.acknowledge_saved(point)?;
                Ok(Outcome::Changed)
            }
            Event::SaveUnconfirmed(tab) => {
                self.editor.forget_saved(tab)?;
                Ok(Outcome::Changed)
            }
            Event::Reload {
                permit,
                bytes,
                missing,
            } => {
                let tab = permit.tab();
                permit.apply(&mut self.editor, bytes, missing)?;
                self.reset_input();
                // Keep wrap preferences; the origin selection reveals row zero.
                self.refresh(Some(tab))?;
                self.wake_caret();
                Ok(Outcome::Changed)
            }
            Event::SelectTab(id) => {
                self.editor.select_tab(id)?;
                self.reset_input();
                self.refresh(None)?;
                self.wake_caret();
                Ok(Outcome::Changed)
            }
            Event::Close { .. } | Event::Discard(_) => {
                match event {
                    Event::Close { tab, revision } => self.editor.close_tab(tab, revision)?,
                    Event::Discard(permit) => permit.apply(&mut self.editor)?,
                    _ => return Err(Error::InvalidArgument),
                }
                self.reset_input();
                self.refresh(None)?;
                self.wake_caret();
                Ok(Outcome::Changed)
            }
            Event::Edit {
                tab,
                revision,
                command,
            } => self.edit(tab, revision, command),
            Event::Paste(paste) => {
                let Some((tab, revision, command)) = paste.finish(&self.editor)? else {
                    return Ok(Outcome::Ignored);
                };
                self.edit(tab, revision, command)
            }
            Event::Cut(snapshot) => {
                let (tab, revision, command) = snapshot.cut(&self.editor)?;
                self.edit(tab, revision, command)
            }
            Event::Key {
                tab,
                revision,
                chord,
            } => self.key(tab, revision, chord),
            Event::Resize {
                width,
                height,
                scale,
            } => {
                // A pane is placed by its host's `Frame`, never resized.
                if self.geometry.is_pane() {
                    return Err(Error::Unavailable);
                }
                let geometry = Geometry::new(width, height, Scale::new(scale)?)?
                    .with_prompt_rows(self.geometry.prompt_rows())?;
                if geometry.dimensions() == self.geometry.dimensions()
                    && geometry.scale() == self.geometry.scale()
                {
                    return Ok(Outcome::Ignored);
                }
                self.geometry = geometry;
                self.drag = None;
                self.click = None;
                self.refresh(None)?;
                Ok(Outcome::Changed)
            }
            Event::Frame { rect, surface } => {
                if !self.geometry.is_pane() {
                    return Err(Error::Unavailable);
                }
                let geometry = Geometry::pane(rect, surface)?;
                if geometry.bounds() == self.geometry.bounds()
                    && geometry.surface() == self.geometry.surface()
                {
                    return Ok(Outcome::Ignored);
                }
                self.geometry = geometry;
                self.drag = None;
                self.click = None;
                self.refresh(None)?;
                Ok(Outcome::Changed)
            }
            Event::ReadOnly { tab, enabled } => {
                if self.editor.document(tab)?.read_only() == enabled {
                    return Ok(Outcome::Ignored);
                }
                self.editor.set_read_only(tab, enabled)?;
                self.reset_input();
                Ok(Outcome::Changed)
            }
            Event::Fillable { tab, enabled } => {
                if self.editor.document(tab)?.fillable() == enabled {
                    return Ok(Outcome::Ignored);
                }
                self.editor.set_fillable(tab, enabled)?;
                Ok(Outcome::Changed)
            }
            Event::Clear => {
                if self.editor.tabs().next().is_none() {
                    return Ok(Outcome::Ignored);
                }
                self.editor.clear();
                self.tabs.clear();
                self.line_count = None;
                self.hover = Hover::default();
                self.reset_input();
                // As after closing the last tab: the gutter and scrollbars
                // carry nothing derived from the text forgotten.
                self.refresh(None)?;
                self.wake_caret();
                Ok(Outcome::Changed)
            }
            Event::Profile(profile) => {
                self.reset_input();
                self.keys.set_profile(profile);
                Ok(Outcome::Changed)
            }
            Event::LineNumbers(enabled) => {
                if self.line_numbers == enabled {
                    return Ok(Outcome::Ignored);
                }
                self.line_numbers = enabled;
                self.reset_input();
                self.refresh(self.editor.active())?;
                Ok(Outcome::Changed)
            }
            Event::PromptRows(rows) => {
                let geometry = self.geometry.with_prompt_rows(rows)?;
                // A pane has no minibuffer, so rows change nothing in it.
                if geometry == self.geometry || self.geometry.is_pane() {
                    return Ok(Outcome::Ignored);
                }
                self.geometry = geometry;
                self.drag = None;
                self.click = None;
                self.refresh(None)?;
                Ok(Outcome::Changed)
            }
            Event::Wrap {
                tab,
                revision,
                enabled,
            } => {
                self.checked(tab, revision, false)?;
                if self.editor.document(tab)?.directory() {
                    return Err(Error::Unavailable);
                }
                let state = self.tabs.get_mut(&tab).ok_or(Error::MissingTab)?;
                if state.soft_wrap == enabled {
                    return Ok(Outcome::Ignored);
                }
                state.soft_wrap = enabled;
                state.metrics.rows = 0;
                state.affinity = Affinity::Downstream;
                self.drag = None;
                self.click = None;
                self.refresh(Some(tab))?;
                Ok(Outcome::Changed)
            }
            Event::Scroll {
                tab,
                revision,
                rows,
                columns,
            } => {
                self.checked(tab, revision, false)?;
                let state = self.tabs.get_mut(&tab).ok_or(Error::MissingTab)?;
                let before = state.viewport;
                state.viewport.scroll(rows, state.metrics.rows);
                state
                    .viewport
                    .scroll_horizontal(columns, state.metrics.columns, state.soft_wrap);
                if state.viewport == before {
                    return Ok(Outcome::Ignored);
                }
                self.drag = None;
                self.click = None;
                Ok(Outcome::Changed)
            }
            Event::Pointer {
                tab,
                revision,
                phase,
                x,
                cell_x,
                y,
                extend,
            } => self.pointer(
                tab,
                revision,
                phase,
                PointerPosition { x, cell_x, y },
                extend,
            ),
            Event::CancelPointer => {
                let changed = self.drag.take().is_some();
                self.click = None;
                Ok(if changed {
                    Outcome::Changed
                } else {
                    Outcome::Ignored
                })
            }
            Event::CancelInput => {
                let changed = self.keys.pending() || self.mark.is_some() || self.drag.is_some();
                self.reset_input();
                Ok(if changed {
                    Outcome::Changed
                } else {
                    Outcome::Ignored
                })
            }
            Event::Focus(focused) => {
                if focused == self.focused {
                    return Ok(Outcome::Ignored);
                }
                self.focused = focused;
                if !focused {
                    self.reset_input();
                }
                self.wake_caret();
                Ok(Outcome::Changed)
            }
            Event::Tick(now) => {
                if now < self.clock {
                    return Err(Error::InvalidArgument);
                }
                let visible = self.focused && ((now - self.blink_start) / 500).is_multiple_of(2);
                self.clock = now;
                let changed = visible != self.caret_visible;
                self.caret_visible = visible;
                Ok(if changed {
                    Outcome::Changed
                } else {
                    Outcome::Ignored
                })
            }
        }
    }

    fn nonvertical(&mut self, tab: TabId) -> Result<()> {
        let state = self.tabs.get_mut(&tab).ok_or(Error::MissingTab)?;
        state.affinity = Affinity::Downstream;
        state.desired_column = None;
        self.drag = None;
        self.click = None;
        self.refresh(Some(tab))?;
        self.wake_caret();
        Ok(())
    }

    fn key(&mut self, tab: TabId, revision: u64, chord: &str) -> Result<Outcome> {
        self.checked(tab, revision, true)?;
        if !self.focused {
            return Err(Error::Unavailable);
        }
        let mut keys = self.keys.clone();
        let action = keys.translate(chord)?;
        let result = match action {
            // A read-only document ignores the keys that would edit it,
            // as a reader's typing is nothing; motion and selection stay,
            // and as for any ignored input the keymap, drag, click
            // sequence and caret phase are left as they were.
            Action::Edit(command) if self.editor.document(tab)?.read_only() && !command.views() => {
                return Ok(Outcome::Ignored);
            }
            // So is a fill key on a document filling may not rewrap.
            Action::Edit(Command::FillParagraph | Command::AutoFill(true))
                if !self.editor.document(tab)?.fillable() =>
            {
                return Ok(Outcome::Ignored);
            }
            // The host of a pane loads, selects and closes its documents
            // through events; a key that would open or switch one behind
            // it is nothing.
            Action::New | Action::NextTab(_) if self.geometry.is_pane() => {
                return Ok(Outcome::Ignored);
            }
            Action::Edit(mut command) => {
                let moving = matches!(command, Command::Move { .. });
                if let Command::Move { extend, .. } = &mut command {
                    *extend |= self.mark == Some(tab);
                }
                self.editor.dispatch(tab, revision, command)?;
                if !moving {
                    self.mark = None;
                }
                self.nonvertical(tab)?;
                Outcome::Changed
            }
            Action::New => {
                let id = self.editor.new_tab()?;
                self.mark = None;
                self.refresh(Some(id))?;
                Outcome::Created(id)
            }
            Action::NextTab(backward) => {
                self.editor.next_tab(backward)?;
                self.refresh(None)?;
                self.mark = None;
                keys.reset();
                Outcome::Changed
            }
            Action::SelectAll => {
                let caret = self.editor.document(tab)?.text().len();
                self.editor.dispatch(
                    tab,
                    revision,
                    Command::Select(Selection { anchor: 0, caret }),
                )?;
                self.mark = None;
                self.nonvertical(tab)?;
                Outcome::Changed
            }
            Action::Cancel if keys.profile() == Profile::Windows => {
                self.mark = None;
                Outcome::Changed
            }
            Action::SetMark | Action::Cancel => {
                let caret = self.editor.document(tab)?.selection().caret;
                self.editor.dispatch(
                    tab,
                    revision,
                    Command::Select(Selection {
                        anchor: caret,
                        caret,
                    }),
                )?;
                self.mark = if chord == "C-Space" { Some(tab) } else { None };
                self.nonvertical(tab)?;
                Outcome::Changed
            }
            Action::Prefix => Outcome::Prefix,
            Action::Request(name) => match name {
                "center-caret" => {
                    if self.geometry.grid().0 == 0 || self.geometry.grid().1 == 0 {
                        return Err(Error::Unavailable);
                    }
                    let state = self.tab_view(tab)?;
                    let doc = self.editor.document(tab)?;
                    let position =
                        state
                            .viewport
                            .layout(doc, state.soft_wrap)?
                            .position(Caret {
                                byte: doc.selection().caret,
                                affinity: state.affinity,
                            })?;
                    let state = self.tabs.get_mut(&tab).ok_or(Error::MissingTab)?;
                    state.viewport.center(position.row, state.metrics.rows);
                    state
                        .viewport
                        .reveal(position, state.metrics.rows, state.soft_wrap);
                    Outcome::Changed
                }
                "up" | "down" | "select-up" | "select-down" | "page-up" | "page-down"
                | "select-page-up" | "select-page-down" => {
                    let page = name.contains("page");
                    let amount = if page {
                        self.tab_view(tab)?.viewport.dimensions().1 as isize
                    } else {
                        1
                    };
                    let delta = if name.ends_with("up") {
                        -amount
                    } else {
                        amount
                    };
                    self.vertical(
                        tab,
                        revision,
                        delta,
                        name.starts_with("select-") || self.mark == Some(tab),
                    )?;
                    Outcome::Changed
                }
                _ => Outcome::request(name, tab, revision)?,
            },
        };
        self.keys = keys;
        self.drag = None;
        self.click = None;
        self.wake_caret();
        Ok(result)
    }

    fn vertical(&mut self, tab: TabId, revision: u64, delta: isize, extend: bool) -> Result<()> {
        if self.geometry.grid().0 == 0 || self.geometry.grid().1 == 0 {
            return Err(Error::Unavailable);
        }
        let state = self.tab_view(tab)?;
        let doc = self.editor.document(tab)?;
        let layout = state.viewport.layout(doc, state.soft_wrap)?;
        let caret = Caret {
            byte: doc.selection().caret,
            affinity: state.affinity,
        };
        let desired = match state.desired_column {
            Some(column) => column,
            None => layout.position(caret)?.column,
        };
        let next = layout.vertical(caret, delta, desired)?;
        let anchor = if extend {
            doc.selection().anchor
        } else {
            next.byte
        };
        self.editor.dispatch(
            tab,
            revision,
            Command::Select(Selection {
                anchor,
                caret: next.byte,
            }),
        )?;
        let state = self.tabs.get_mut(&tab).ok_or(Error::MissingTab)?;
        state.affinity = next.affinity;
        state.desired_column = Some(desired);
        self.refresh(Some(tab))?;
        Ok(())
    }

    fn pointer(
        &mut self,
        tab: TabId,
        revision: u64,
        phase: PointerPhase,
        position: PointerPosition,
        extend: bool,
    ) -> Result<Outcome> {
        let PointerPosition { x, cell_x, y } = position;
        self.checked(tab, revision, true)?;
        let pointer_x = x;
        let pointer_y = y;
        let scale = self.geometry.scale().value();
        let prior_click = if phase == PointerPhase::Press {
            self.click.take()
        } else {
            None
        };
        if phase != PointerPhase::Press {
            if let Some(click) = self.click.filter(|click| click.tab == tab) {
                if !click.near(x, y, scale) {
                    self.click = None;
                } else if phase == PointerPhase::Release && click.pressed {
                    self.click = Some(Click {
                        pressed: false,
                        ..click
                    });
                }
            }
        }
        if phase == PointerPhase::Press {
            if !self.geometry.bounds().contains(x, y) {
                return Ok(Outcome::Ignored);
            }
            let count = self.editor.tabs().count();
            let active = self
                .editor
                .tabs()
                .position(|(id, _)| id == tab)
                .ok_or(Error::MissingTab)?;
            let hit = self
                .editor
                .tabs()
                .enumerate()
                .find_map(|(index, (id, doc))| {
                    let rect = self.geometry.tab(index, active, count)?;
                    let close = self.geometry.tab_close(index, active, count)?;
                    rect.contains(x, y).then_some((id, doc.revision(), close))
                });
            // Status is painted last and wins overlaps on tiny surfaces.
            if self.geometry.status().contains(x, y) {
                return Ok(Outcome::Ignored);
            }
            if let Some((id, revision, close)) = hit {
                let request = close
                    .contains(x, y)
                    .then(|| Outcome::request("close-tab", id, revision))
                    .transpose()?;
                self.reset_input();
                if let Some(request) = request {
                    return Ok(request);
                }
                self.editor.select_tab(id)?;
                self.refresh(None)?;
                self.wake_caret();
                return Ok(Outcome::Changed);
            }
        } else if self.drag.is_none() {
            return Ok(Outcome::Ignored);
        }
        let (columns, rows) = self.geometry.grid();
        if columns == 0 || rows == 0 {
            return Ok(Outcome::Ignored);
        }
        let state = self.tab_view(tab)?;
        let origin = state.viewport.origin();
        let bars = [
            self.geometry.scrollbar(state.metrics.rows, origin.row),
            self.geometry
                .horizontal_scrollbar(state.metrics.columns, origin.column),
        ];
        for bar in bars.into_iter().flatten() {
            if phase == PointerPhase::Press && bar.track.contains(x, y) {
                self.reset_input();
                if !bar.enabled() {
                    return Ok(Outcome::Changed);
                }
                if bar.thumb.contains(x, y) {
                    self.drag = Some(Drag::Scrollbar {
                        tab,
                        grab: bar.coordinate(x, y) - bar.coordinate(bar.thumb.x, bar.thumb.y),
                        bar,
                        origin: if bar.horizontal() {
                            origin.column
                        } else {
                            origin.row
                        },
                    });
                } else {
                    let page = if bar.horizontal() {
                        columns as isize
                    } else {
                        rows as isize
                    };
                    let delta = if bar.coordinate(x, y) < bar.coordinate(bar.thumb.x, bar.thumb.y) {
                        -page
                    } else {
                        page
                    };
                    self.scrollbar_scroll(tab, bar, delta)?;
                }
                return Ok(Outcome::Changed);
            }
            if let (
                PointerPhase::Move | PointerPhase::Release,
                Some(Drag::Scrollbar {
                    tab: owner,
                    grab,
                    bar,
                    origin,
                }),
            ) = (phase, self.drag)
            {
                if owner != tab {
                    return Err(Error::InvalidArgument);
                }
                let position = bar.position_at(bar.coordinate(x, y), grab, origin);
                let current = state.viewport.origin();
                let current = if bar.horizontal() {
                    current.column
                } else {
                    current.row
                };
                self.scrollbar_scroll(tab, bar, position as isize - current as isize)?;
                if phase == PointerPhase::Release {
                    self.drag = None;
                }
                return Ok(Outcome::Changed);
            }
        }
        let s = scale;
        let mut area = self.geometry.document();
        area.width = (columns * CELL_WIDTH * s) as u32;
        area.height = (rows * CELL_HEIGHT * s) as u32;
        if phase == PointerPhase::Press && !area.contains(cell_x, y) {
            return Ok(Outcome::Ignored);
        }
        // All cell midpoints are integral font pixels. Ceiling preserves the
        // strict "past midpoint" decision for scaled subpixel coordinates.
        let physical_x = x.saturating_sub(area.x).clamp(0, i64::from(area.width) - 1) as usize;
        let cell_physical_x = cell_x
            .saturating_sub(area.x)
            .clamp(0, i64::from(area.width) - 1) as usize;
        let px = physical_x.div_ceil(s);
        let py = y
            .saturating_sub(area.y)
            .clamp(0, i64::from(area.height) - 1) as usize
            / s;
        let state = self.tab_view(tab)?;
        let doc = self.editor.document(tab)?;
        let layout = state.viewport.layout(doc, state.soft_wrap)?;
        let row = state.viewport.origin().row + py / CELL_HEIGHT;
        let x = state.viewport.origin().column * CELL_WIDTH + px;
        let cell_x = state.viewport.origin().column * CELL_WIDTH + cell_physical_x / s;
        let visual = layout.rows().nth(row);
        let clicked = visual.as_ref().and_then(|row| {
            row.cells().find(|cell| {
                let left = cell.column.saturating_mul(CELL_WIDTH);
                let right = cell
                    .column
                    .saturating_add(cell.width)
                    .saturating_mul(CELL_WIDTH);
                cell_x >= left && cell_x < right
            })
        });
        let caret = visual.as_ref().map_or(
            Caret {
                byte: doc.text().len(),
                affinity: Affinity::Downstream,
            },
            |row| row.hit_test(x),
        );
        let clicks = if phase == PointerPhase::Press && !extend && !doc.directory() {
            let count = prior_click
                .filter(|click| {
                    !click.pressed
                        && click.tab == tab
                        && click.revision == revision
                        && self.clock.saturating_sub(click.at) <= MULTI_CLICK_MILLIS
                        && click.near(pointer_x, pointer_y, scale)
                })
                .map_or(
                    1,
                    |click| if click.count == 3 { 1 } else { click.count + 1 },
                );
            self.click = Some(Click {
                tab,
                revision,
                x: pointer_x,
                y: pointer_y,
                at: self.clock,
                count,
                pressed: true,
            });
            count
        } else {
            1
        };
        let selected = if clicks == 2 {
            clicked
                .filter(|cell| cell.scalar.is_alphanumeric())
                .map(|cell| word_selection(doc.text(), cell.bytes.start))
                .transpose()?
        } else if clicks == 3 {
            Some(line_selection(doc.text(), caret.byte)?)
        } else {
            None
        };
        let selection = if let Some(selection) = selected {
            selection
        } else if phase == PointerPhase::Press {
            Selection {
                anchor: if extend {
                    doc.selection().anchor
                } else {
                    caret.byte
                },
                caret: caret.byte,
            }
        } else {
            let Some(Drag::Text(id, anchor)) = self.drag else {
                return Err(Error::InvalidArgument);
            };
            if id != tab {
                return Err(Error::InvalidArgument);
            }
            Selection {
                anchor,
                caret: caret.byte,
            }
        };
        self.editor
            .dispatch(tab, revision, Command::Select(selection))?;
        self.reset_pointer_input();
        self.drag = if phase == PointerPhase::Release || selected.is_some() {
            None
        } else {
            Some(Drag::Text(tab, selection.anchor))
        };
        let state = self.tabs.get_mut(&tab).ok_or(Error::MissingTab)?;
        state.affinity = if selected.is_some() {
            Affinity::Downstream
        } else {
            caret.affinity
        };
        state.desired_column = None;
        self.wake_caret();
        Ok(Outcome::Changed)
    }

    fn scrollbar_scroll(&mut self, tab: TabId, bar: Scrollbar, delta: isize) -> Result<()> {
        let state = self.tabs.get_mut(&tab).ok_or(Error::MissingTab)?;
        if bar.horizontal() {
            state
                .viewport
                .scroll_horizontal(delta, state.metrics.columns, state.soft_wrap);
        } else {
            state.viewport.scroll(delta, state.metrics.rows);
        }
        Ok(())
    }
}

fn word_selection(text: &str, at: usize) -> Result<Selection> {
    let before = text.get(..at).ok_or(Error::InvalidPosition)?;
    let after = text.get(at..).ok_or(Error::InvalidPosition)?;
    if !after.chars().next().is_some_and(char::is_alphanumeric) {
        return Ok(Selection {
            anchor: at,
            caret: at,
        });
    }
    let mut start = at;
    for (offset, scalar) in before.char_indices().rev() {
        if !scalar.is_alphanumeric() {
            break;
        }
        start = offset;
    }
    let mut end = at;
    for (offset, scalar) in after.char_indices() {
        if !scalar.is_alphanumeric() {
            break;
        }
        end = at
            .checked_add(offset)
            .and_then(|byte| byte.checked_add(scalar.len_utf8()))
            .ok_or(Error::Exhausted)?;
    }
    Ok(Selection {
        anchor: start,
        caret: end,
    })
}

fn line_selection(text: &str, at: usize) -> Result<Selection> {
    let range = text::line(text, at)?;
    let caret = if text.as_bytes().get(range.end) == Some(&b'\n') {
        range.end.checked_add(1).ok_or(Error::Exhausted)?
    } else {
        range.end
    };
    Ok(Selection {
        anchor: range.start,
        caret,
    })
}

impl Controller {
    /// Test support, public because a consumer's tests are another crate:
    /// sets the generation counter so a consumer can reach its exhaustion.
    /// Production advances it only through `dispatch`.
    #[doc(hidden)]
    pub fn generation_for_test(&mut self, value: u64) {
        self.generation = value;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::editor_clipboard::{Paste, Snapshot};
    use crate::editor_model::Limits;

    #[test]
    fn incidental_directory_refresh_preserves_other_view_input_and_refuses_atomically() {
        let mut ui = Controller::default();
        ui.dispatch(Event::Resize {
            width: 280,
            height: 160,
            scale: 1,
        })
        .unwrap();
        ui.dispatch(Event::Load("x".repeat(200).as_bytes()))
            .unwrap();
        ui.dispatch(Event::Open(crate::editor_model::Open {
            source: None,
            bytes: b"old",
            missing: false,
            directory: true,
            existing: None,
        }))
        .unwrap();
        ui.dispatch(Event::SelectTab(1)).unwrap();
        ui.dispatch(Event::Wrap {
            tab: 1,
            revision: 0,
            enabled: false,
        })
        .unwrap();
        ui.dispatch(Event::Edit {
            tab: 1,
            revision: 0,
            command: Command::Select(Selection {
                anchor: 200,
                caret: 200,
            }),
        })
        .unwrap();
        ui.dispatch(Event::Profile(Profile::Emacs)).unwrap();
        for chord in ["C-Space", "C-x"] {
            ui.dispatch(Event::Key {
                tab: 1,
                revision: 0,
                chord,
            })
            .unwrap();
        }
        ui.drag = Some(Drag::Text(1, 200));
        assert!(ui.keys.pending());
        assert_eq!(ui.mark, Some(1));
        let view = ui.tab_view(1).unwrap();
        assert!(view.viewport.origin().column > 0);
        let geometry = ui.geometry;
        let doc = format!("{:?}", ui.editor.document(1).unwrap());
        let generation = ui.generation;
        let point = ui.editor.revision_point(2, 0).unwrap();
        ui.refresh_directory(point, b"renamed", 3).unwrap();
        assert_eq!(ui.editor.active(), Some(1));
        assert_eq!(ui.tab_view(1).unwrap(), view);
        assert_eq!(ui.geometry, geometry);
        assert_eq!(format!("{:?}", ui.editor.document(1).unwrap()), doc);
        assert!(ui.keys.pending());
        assert_eq!(ui.mark, Some(1));
        assert_eq!(ui.drag, Some(Drag::Text(1, 200)));
        assert_eq!(ui.generation, generation + 1);
        assert_eq!(ui.editor.document(2).unwrap().selection().caret, 3);
        for bytes in [b"\xc3\xa9".as_slice(), b"x\r\n", b"\0"] {
            let point = ui.editor.revision_point(2, 1).unwrap();
            assert!(ui.refresh_directory(point, bytes, 0).is_err());
            assert_eq!(ui.editor.document(2).unwrap().text(), "renamed");
            assert_eq!(ui.tab_view(1).unwrap(), view);
            assert!(ui.keys.pending());
        }
        let point = ui.editor.revision_point(2, 1).unwrap();
        ui.generation = u64::MAX;
        assert_eq!(
            ui.refresh_directory(point, b"new", 0),
            Err(Error::Exhausted)
        );
        assert_eq!(ui.editor.document(2).unwrap().text(), "renamed");
    }

    #[test]
    fn clipboard_generation_and_encoded_file_budgets_refuse_without_mutation() {
        let mut ui = Controller {
            editor: Editor::with_limits(Limits {
                file_bytes: 5,
                ..Limits::default()
            })
            .unwrap(),
            ..Controller::default()
        };
        let Outcome::Created(tab) = ui.dispatch(Event::Load(b"a\r\n")).unwrap() else {
            panic!("fixture");
        };
        let mut paste = Paste::begin(ui.editor(), tab, 0).unwrap();
        paste.push(b"\n\n").unwrap();
        let before = format!("{:?}", ui.editor());
        let generation = ui.generation;
        assert_eq!(ui.dispatch(Event::Paste(paste)), Err(Error::Limit));
        assert_eq!(format!("{:?}", ui.editor()), before);
        assert_eq!(ui.generation, generation);
        ui.dispatch(Event::Edit {
            tab,
            revision: 0,
            command: Command::Select(Selection {
                anchor: 0,
                caret: 1,
            }),
        })
        .unwrap();
        let snapshot = Snapshot::capture(ui.editor(), tab, 0).unwrap().unwrap();
        let mut paste = Paste::begin(ui.editor(), tab, 0).unwrap();
        paste.push(b"b").unwrap();
        ui.generation = u64::MAX;
        let before = format!("{:?}", ui.editor());
        assert_eq!(ui.dispatch(Event::Paste(paste)), Err(Error::Exhausted));
        assert_eq!(ui.dispatch(Event::Cut(snapshot)), Err(Error::Exhausted));
        assert_eq!(format!("{:?}", ui.editor()), before);
        assert_eq!(ui.generation, u64::MAX);
    }

    #[test]
    fn request_name_size_is_known_before_a_controller_receipt() {
        let full = "0123456789abcdef0123456789abcdef";
        assert_eq!(full.len(), REQUEST_NAME_BYTES);
        assert_eq!(
            Outcome::request(full, 7, 9),
            Ok(Outcome::Request {
                name: full,
                tab: 7,
                revision: 9
            })
        );
        assert_eq!(
            Outcome::request("0123456789abcdef0123456789abcdefx", 7, 9),
            Err(Error::Limit)
        );
    }
}
