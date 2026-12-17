//! Super+A gets a bounded view of the painted page, never the DOM.
use super::*;
use std::fmt::Write;
use td_ui::window::FrameText;

#[derive(Clone, Copy)]
struct Anchor {
    node: NodeId,
    at: (i64, i64),
}

#[derive(Default)]
pub(super) struct Snapshot {
    serial: u64,
    links: [Option<Anchor>; 24],
}

pub(super) struct Reading<'a> {
    text: &'a mut FrameText,
    last_y: Option<i64>,
    link: Option<NodeId>,
    links: &'a mut [Option<Anchor>],
}

impl Reading<'_> {
    pub(super) fn glyph(&mut self, c: paint::PageChar) -> bool {
        if !td_ui::reportable::reportable(c.scalar) {
            return true;
        }
        if self.last_y.is_some_and(|y| y != c.at.1) && self.text.write_char('\n').is_err() {
            return false;
        }
        self.last_y = Some(c.at.1);
        if self.link != c.link {
            self.link = c.link;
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
                    slot.get_or_insert(Anchor { node, at: c.at });
                }
            }
        }
        self.text.write_char(c.scalar).is_ok()
    }
}

impl Snapshot {
    // A script may change only a link destination without dirtying pixels.
    pub(super) fn links_changed(
        &self,
        before: &td_page::tree::Tree,
        after: &td_page::tree::Tree,
    ) -> bool {
        self.links.iter().flatten().any(|link| {
            before.base() != after.base() || before.href(link.node) != after.href(link.node)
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
    fn desktop_available(&self) -> bool {
        !self.private
            && !self.current.doc.own_list
            && !self.current.doc.source
            && self.menu.is_none()
            && self.switcher.is_none()
            && self.suggestions.is_none()
            && self.loading.is_none()
            && self.current.pending.is_none()
            && self.current.picking.is_none()
            && self.current.field.is_none()
            && self.importing.is_none()
            && self.pressed.is_none()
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
        if let Some(mut reading) = text
            .filter(|_| self.surface == surface)
            .and_then(|out| self.begin_reading(out, &mut snapshot))
        {
            self.draw_frame(surface, canvas, Some(&mut |c| reading.glyph(c)));
            if self.current.cut {
                reading.text.clear();
                reading.links.fill(None);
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
    ) -> Option<Reading<'a>> {
        if !self.desktop_available() {
            return None;
        }
        let serial = snapshot.serial;
        if serial == u64::MAX {
            return None;
        }
        writeln!(text, "Web view {serial}").ok()?;
        if let Some(strip) = self.desktop_strip() {
            for (i, parked) in self.tabs.iter().enumerate() {
                let Some(tab) = strip.tab(i) else { continue };
                let scale = self.surface.scale.value();
                let right = strip.close(i)?.x.min(self.surface.width as i64);
                let columns = usize::try_from(right.saturating_sub(tab.x))
                    .ok()?
                    .saturating_sub(8 * scale)
                    / (CELL_WIDTH * scale);
                let title =
                    parked.map_or_else(|| tab_label(self.tab_name()), |tab| tab.label.as_str());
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
        writeln!(text, "Page text (numbered links)").ok()?;
        Some(Reading {
            text,
            last_y: None,
            link: None,
            links: &mut snapshot.links,
        })
    }

    fn desktop_link(&mut self, index: usize) -> Option<(Reference, bool)> {
        let Anchor { node, at: (x, y) } = (*self.desktop.links.get(index)?)?;
        let link = self.link_at(x, y)?;
        if !self.link_on_path(link, x, y) {
            return None;
        }
        let laid = self.current.laid()?;
        if self.current.view.ring(laid).get(link)?.0 != node {
            return None;
        }
        let target = self.link_target(link)?.ok()?;
        matches!(target, Reference::Fetch { .. }).then_some((target, self.targets_blank(link)))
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
            *target = Some(self.desktop_link(index)?.0);
        }
        let before = self.tabs.len();
        for target in targets.into_iter().flatten() {
            let len = self.tabs.len();
            self.open_tab(target, false, Chooser::Page);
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
            "follow" => {
                let (target, blank) = self.desktop_link(number(value)?)?;
                if blank {
                    let before = self.tabs.len();
                    self.open_tab(target, true, Chooser::Page);
                    if self.tabs.len() == before {
                        return None;
                    }
                } else {
                    self.follow(target, Chooser::Page);
                }
                let _ = write!(out, "Navigation requested. Read the window to verify.");
            }
            "background" => {
                let count = self.desktop_background(value)?;
                let _ = write!(out, "Opened {count} background tabs.");
            }
            "find" if !value.trim().is_empty() && self.current.laid().is_some() => {
                self.query.set_text(value).ok()?;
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
        if matches!(self.desktop.serial, 0 | u64::MAX)
            || serial.parse::<u64>().ok() != Some(self.desktop.serial)
            || self.redraw
            || !self.desktop_available()
            || self.current.task.is_some()
            || command.len() > 100
            || !command.bytes().all(|b| (32..=126).contains(&b))
        {
            let _ = write!(out, "Read the available browser window again.");
            return;
        }
        self.message = None;
        if self.desktop_action(command, out).is_none() {
            let _ = write!(out, "Action unavailable. Read the window again.");
        }
        self.track_field();
        self.redraw = true;
    }
}
