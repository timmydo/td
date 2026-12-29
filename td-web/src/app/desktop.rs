//! Super+A gets a bounded view of the painted page, never the DOM.
use super::*;
use std::fmt::Write;
use td_ui::window::FrameText;

mod draft;
pub(super) use draft::Draft;

#[derive(Clone, Copy)]
struct Anchor {
    node: NodeId,
    at: (i64, i64),
    label: Label,
}

#[derive(Clone, Copy)]
struct Label {
    bytes: [u8; 90],
    len: usize,
    gap: bool,
}

impl Label {
    fn new() -> Self {
        Self {
            bytes: [0; 90],
            len: 0,
            gap: false,
        }
    }

    fn record(&mut self, c: char, wrap: bool) {
        if c.is_whitespace() {
            self.gap = true;
            return;
        }
        if (self.gap || wrap) && self.len != 0 {
            self.put(b' ');
        }
        self.gap = false;
        if c.is_ascii() {
            self.put(c as u8);
        } else {
            self.len = self.bytes.len() + 1;
        }
    }

    fn put(&mut self, b: u8) {
        if let Some(dst) = self.bytes.get_mut(self.len) {
            *dst = b.to_ascii_lowercase();
            self.len += 1;
        } else {
            self.len = self.bytes.len() + 1;
        }
    }

    fn text(&self) -> Option<&[u8]> {
        self.bytes.get(..self.len).filter(|s| !s.is_empty())
    }
}

#[derive(Default)]
pub(super) struct Snapshot {
    serial: u64,
    links: [Option<Anchor>; 24],
    labels_complete: bool,
    down_step: Option<i64>,
    next_excerpt: Option<usize>,
}

pub(super) struct Continuation {
    pane: Pane,
    scroll: (i64, i64),
    boxes: u64,
    skip: usize,
}

pub(super) struct Reading<'a> {
    text: &'a mut FrameText,
    last_y: Option<i64>,
    link: Option<NodeId>,
    links: &'a mut [Option<Anchor>],
    active: Option<usize>,
    skip: usize,
    read: usize,
    labels_complete: &'a mut bool,
}

impl Reading<'_> {
    pub(super) fn glyph(&mut self, c: paint::PageChar) -> bool {
        if !td_ui::reportable::reportable(c.scalar) {
            return true;
        }
        if self.skip > 0 {
            self.skip -= 1;
            return true;
        }
        let wrap = self.last_y.is_some_and(|y| y != c.at.1);
        if wrap && self.text.write_char('\n').is_err() {
            return false;
        }
        if self.link != c.link {
            self.link = c.link;
            self.active = None;
            if let Some(node) = c.link {
                if let Some((index, slot)) = self
                    .links
                    .iter_mut()
                    .enumerate()
                    .find(|(_, link)| link.is_none_or(|a| a.node == node))
                {
                    if write!(self.text, " [{}] ", index + 1).is_err() {
                        return false;
                    }
                    slot.get_or_insert_with(|| Anchor {
                        node,
                        at: c.at,
                        label: Label::new(),
                    });
                    self.active = Some(index);
                } else {
                    *self.labels_complete = false;
                }
            }
        }
        if self.text.write_char(c.scalar).is_err() {
            return false;
        }
        self.last_y = Some(c.at.1);
        self.read += 1;
        if let Some(Some(anchor)) = self.active.and_then(|i| self.links.get_mut(i)) {
            anchor.label.record(c.scalar, wrap);
        }
        true
    }
}

impl Snapshot {
    fn unique_link(&self, value: &str) -> Option<usize> {
        if !self.labels_complete {
            return None;
        }
        let mut label = Label::new();
        for c in value.chars() {
            label.record(c, false);
        }
        let wanted = label.text()?;
        let mut links = self.links.iter().enumerate().filter(|(_, link)| {
            link.as_ref()
                .is_some_and(|a| a.label.text() == Some(wanted))
        });
        let (first, _) = links.next()?;
        links.next().is_none().then_some(first)
    }

    // A script may change only a link destination without dirtying pixels.
    pub(super) fn links_changed(
        &self,
        before: &td_page::tree::Tree,
        after: &td_page::tree::Tree,
    ) -> bool {
        fn target(tree: &td_page::tree::Tree, node: NodeId) -> Option<&str> {
            tree.document().node(node)?.element()?.attribute("target")
        }
        self.links.iter().flatten().any(|link| {
            let node = link.node;
            !before.same_base(after)
                || before.href(node) != after.href(node)
                || before.document().edited_link(node) != after.document().edited_link(node)
                || target(before, node) != target(after, node)
        })
    }
}

fn number(value: &str) -> Option<usize> {
    if value.starts_with('0') || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<usize>().ok()?.checked_sub(1)
}

impl App {
    fn desktop_uncovered(&self) -> bool {
        !self.private
            && !self.current.doc.own_list
            && !self.current.doc.source
            && self.menu.is_none()
            && self.switcher.is_none()
            && self.suggestions.is_none()
            && self.loading.is_none()
            && self.current.pending.is_none()
            && self.current.picking.is_none()
            && self.importing.is_none()
            && self.pressed.is_none()
    }

    fn desktop_available(&self) -> bool {
        self.desktop_uncovered()
            && self.current.field.is_none()
            && (matches!(self.focus, Focus::Page | Focus::Find)
                || self.focus == Focus::Address && self.address.text().is_empty())
    }

    pub(super) fn describe_frame(
        &mut self,
        surface: Surface,
        canvas: &mut dyn Canvas,
        text: Option<&mut FrameText>,
    ) {
        let mut snapshot = std::mem::take(&mut self.desktop);
        snapshot.serial = snapshot.serial.saturating_add(1);
        snapshot.links.fill(None);
        snapshot.labels_complete = false;
        snapshot.down_step = None;
        snapshot.next_excerpt = None;
        let continuation = self.current.excerpt.take().filter(|c| {
            c.pane == self.pane()
                && c.scroll == (self.current.view.x, self.current.view.y)
                && self
                    .current
                    .shown()
                    .is_some_and(|laid| c.boxes == laid.scroll_revision())
        });
        let skip = continuation.as_ref().map_or(0, |c| c.skip);
        if let Some(mut reading) = text
            .filter(|_| self.surface == surface)
            .and_then(|out| self.begin_reading(out, &mut snapshot, skip))
        {
            let mut full = false;
            let truncated = self.draw_frame(
                surface,
                canvas,
                Some(&mut |c| {
                    full = !reading.glyph(c);
                    !full
                }),
            );
            if !self.current.cut {
                self.current.excerpt = continuation;
            }
            if self.current.cut {
                reading.text.clear();
                reading.links.fill(None);
            } else if truncated {
                *reading.labels_complete = false;
                let pane = self.pane();
                let bottom = reading.last_y.unwrap_or(pane.rect.y);
                let read = reading.read;
                snapshot.down_step = Some((bottom - pane.rect.y - pane.line).max(1));
                if full && read > 0 {
                    snapshot.next_excerpt = skip.checked_add(read);
                }
            }
        } else {
            self.frame(surface, canvas);
        }
        self.desktop = snapshot;
    }

    fn desktop_strip(&self) -> Option<Strip> {
        self.strip()
            .filter(|s| s.rect().y + i64::from(s.rect().height) <= self.status().rect().y)
    }

    fn begin_reading<'a>(
        &self,
        text: &'a mut FrameText,
        snapshot: &'a mut Snapshot,
        skip: usize,
    ) -> Option<Reading<'a>> {
        let serial = snapshot.serial;
        if serial == u64::MAX {
            return None;
        }
        if let Some(limit) = self.draft_requested() {
            writeln!(text, "Web view {serial}\nDraft requested for an empty text field. Only draft up to {limit} bytes.").ok()?;
            return None;
        }
        if !self.desktop_available() {
            return None;
        }
        writeln!(text, "Web view {serial}").ok()?;
        writeln!(
            text,
            "Page tab {} offset {}",
            self.tabs.active() + 1,
            self.current.view.y
        )
        .ok()?;
        if let Some(strip) = self.desktop_strip() {
            for (i, parked) in self.tabs.iter().enumerate() {
                let Some(columns) = strip.title_columns(i, self.tab_icon(i).is_some()) else {
                    continue;
                };
                let mut name = [0; STRIP_NAME];
                let room = columns.saturating_sub(usize::from(self.tabs.pinned(i)));
                let title = self.strip_name(parked, room, &mut name);
                let active = if self.tabs.active() == i { "*" } else { "" };
                write!(text, "Tab {}{active} ", i + 1).ok()?;
                for c in self
                    .tabs
                    .pinned(i)
                    .then_some('*')
                    .into_iter()
                    .chain(title.chars())
                    .take(columns)
                    .filter(|&c| td_ui::reportable::reportable(c))
                {
                    text.write_char(c).ok()?;
                }
                text.write_char('\n').ok()?;
            }
        }
        if skip > 0 {
            writeln!(text, "Continuing after {skip} visible characters").ok()?;
        }
        writeln!(text, "Page text (numbered links)").ok()?;
        snapshot.labels_complete = skip == 0;
        Some(Reading {
            text,
            last_y: None,
            link: None,
            links: &mut snapshot.links,
            labels_complete: &mut snapshot.labels_complete,
            active: None,
            skip,
            read: 0,
        })
    }

    fn desktop_link(
        &mut self,
        index: usize,
    ) -> Option<(crate::address::Held<Reference>, bool, Chooser)> {
        let Anchor {
            node, at: (x, y), ..
        } = (*self.desktop.links.get(index)?)?;
        let link = self.link_at(x, y)?;
        if !self.link_on_path(link, x, y) {
            return None;
        }
        let laid = self.current.laid()?;
        if self.current.view.ring(laid).get(link)?.0 != node {
            return None;
        }
        let target = self.link_target(link)?.ok()?;
        matches!(*target, Reference::Fetch { .. }).then_some((
            target,
            self.targets_blank(link),
            self.page_link_chooser(node),
        ))
    }

    fn desktop_background(&mut self, value: &str) -> Option<usize> {
        let mut choices = [None; 4];
        let mut count = 0;
        for part in value.split(',') {
            let index = number(part)?;
            if choices.contains(&Some(index)) {
                return None;
            }
            *choices.get_mut(count)? = Some(index);
            count += 1;
        }
        if count + self.tabs.len() > MAX_TABS {
            return None;
        }
        // Resolve against the original pane before the tab strip appears.
        let mut targets = [const { None }; 4];
        for (target, index) in targets.iter_mut().zip(choices.into_iter().flatten()) {
            *target = Some(self.desktop_link(index)?);
        }
        let before = self.tabs.len();
        for (target, _, by) in targets.into_iter().flatten() {
            let (target, _room) = target.into_charged();
            let len = self.tabs.len();
            self.open_tab(target, false, by);
            if self.tabs.len() == len {
                break;
            }
        }
        Some(self.tabs.len().saturating_sub(before))
    }

    fn desktop_action(&mut self, command: &str, out: &mut FrameText) -> Option<()> {
        let (verb, value) = command.split_once(' ')?;
        match verb {
            "tab" => {
                let index = number(value)?;
                self.desktop_strip()?.tab(index)?;
                self.show_tab(index);
                if self.tabs.active() != index {
                    return None;
                }
                let _ = write!(out, "Tab {value} selected.");
            }
            "scroll" => {
                let pane = self.pane();
                let (laid, view) = self.current.shown_view()?;
                let step = (pane.height() - pane.line).max(1);
                let delta = match value {
                    "up" => -step,
                    "down" => step.min(self.desktop.down_step.unwrap_or(step)),
                    "top" => i64::MIN,
                    "bottom" => i64::MAX,
                    _ => return None,
                };
                let start = view.y;
                view.scroll(laid, &pane, delta, 0);
                let end = view.y;
                let scroll = (view.x, end);
                let boxes = laid.scroll_revision();
                self.current.inner.wheel = Default::default();
                if value != "down" || end != start {
                    self.current.excerpt = None;
                }
                if end == start && value == "down" && self.desktop.down_step.is_some() {
                    // At the physical bottom we can still page through the
                    // remaining visible text. Never extend the coverage budget.
                    if let Some(skip) = self.desktop.next_excerpt {
                        self.current.excerpt = Some(Continuation {
                            pane,
                            scroll,
                            boxes,
                            skip,
                        });
                        let _ = write!(out, "More visible text. Read the next excerpt.");
                    } else {
                        let _ = write!(out, "Reading limit reached. Coverage is incomplete.");
                    }
                } else if end == start {
                    let edge = if delta < 0 { "top" } else { "bottom" };
                    let _ = write!(out, "Already at the {edge}.");
                } else {
                    self.refresh_hover();
                    let _ = write!(out, "Scrolled to offset {end}. Read the window again.");
                }
            }
            "follow" | "label" => {
                let index = if verb == "label" {
                    self.desktop.unique_link(value)?
                } else {
                    number(value)?
                };
                let (target, blank, by) = self.desktop_link(index)?;
                let (target, _room) = target.into_charged();
                if blank {
                    let before = self.tabs.len();
                    self.open_tab(target, true, by);
                    if self.tabs.len() == before {
                        return None;
                    }
                } else {
                    self.follow(target, by);
                }
                let _ = write!(out, "Navigation requested. Read the window to verify.");
            }
            "background" => {
                let count = self.desktop_background(value)?;
                let _ = write!(out, "Opened {count} background tabs.");
            }
            "find" if !value.trim().is_empty() && self.current.laid().is_some() => {
                self.query.set_text(value).ok()?;
                self.current.inner.wheel = Default::default();
                self.focus_find();
                self.query_changed();
                let (count, limit) = self.find_total()?;
                let _ = write!(out, "Matches: {count}{limit}");
            }
            _ => return None,
        }
        Some(())
    }

    pub(super) fn desktop_request(&mut self, query: &str, out: &mut FrameText) {
        // The compositor admits only printable ASCII to ordinary SEARCH.
        let Some((serial, command)) = query
            .strip_prefix('\u{e000}')
            .and_then(|s| s.split_once(' '))
        else {
            let _ = write!(out, "History search unavailable in td-web.");
            return;
        };
        let drafting = self.draft_requested().is_some();
        if matches!(self.desktop.serial, 0 | u64::MAX)
            || serial.parse::<u64>().ok() != Some(self.desktop.serial)
            || self.redraw
            || (!drafting && !self.desktop_available())
            || self.current.task.is_some()
            || command.len() > 100
            || !command.bytes().all(|b| (32..=126).contains(&b))
        {
            let _ = write!(out, "Read the available browser window again.");
            return;
        }
        self.message = None;
        let acted = if drafting {
            self.offer_draft(command, out)
        } else {
            self.desktop_action(command, out)
        };
        if acted.is_none() {
            let _ = write!(out, "Action unavailable. Read the window again.");
        }
        self.track_field();
        self.redraw = true;
    }
}
