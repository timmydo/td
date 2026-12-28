//! Geometry shared by the browser toolbar and its input handling.
use super::*;
use td_ui::chrome::{Button, Panel, Row};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Hit {
    NewTab,
    Menu,
    Back,
    Forward,
    Reload,
    Stop,
    Suggestion(usize),
    Tab(usize),
    Address { last_x: i64, select_all: bool },
    Find(find::Part),
    Start(search::Start),
    Disabled,
}

// Coordinates are in half device pixels, relative to the icon centre.
fn inside(action: Hit, x: i64, y: i64, s: i64) -> bool {
    match action {
        Hit::Back | Hit::Forward => {
            let x = if action == Hit::Back { x } else { -x };
            let shaft = y.abs() < 2 * s && x >= -11 * s && x < 14 * s;
            let head =
                (x + 12 * s - y.abs()).abs() < 3 * s && y.abs() < 12 * s && x + y.abs() < 12 * s;
            shaft || head
        }
        Hit::Stop => (x.abs() - y.abs()).abs() < 3 * s && x.abs() + y.abs() < 22 * s,
        Hit::Reload => {
            let r = x * x + y * y;
            let arc =
                (10 * s).pow(2) <= r && r < (14 * s).pow(2) && (x <= 0 || y >= 2 * s || y < -6 * s);
            let tip = x < 14 * s && y < -2 * s && x + y >= 0;
            arc || tip
        }
        _ => false,
    }
}

fn symbol(rect: Rect, action: Hit, scale: Scale, ink: u32, canvas: &mut dyn Canvas) {
    let s = scale.value() as i64;
    let x0 = rect.x + i64::from(rect.width) / 2;
    let y0 = rect.y + i64::from(rect.height) / 2;
    for y in -8 * s..8 * s {
        let mut start = None;
        for x in -8 * s..=8 * s {
            if inside(action, 2 * x + 1, 2 * y + 1, s) {
                start.get_or_insert(x);
            } else if let Some(left) = start.take() {
                fill(
                    Rect {
                        x: x0 + left,
                        y: y0 + y,
                        width: (x - left) as u32,
                        height: 1,
                    },
                    ink,
                    rect,
                    &mut |d| canvas.draw(d),
                );
            }
        }
    }
}

impl App {
    pub(super) fn navigation_hint(&self) -> Option<&'static str> {
        if self.menu.is_some() || self.switcher.is_some() {
            return None;
        }
        match self.pointed()? {
            Hit::Back => Some("Back (Alt+Left)"),
            Hit::Forward => Some("Forward (Alt+Right)"),
            Hit::Reload => Some("Reload (Ctrl+R or F5)"),
            Hit::Stop => Some("Stop (Escape)"),
            _ => None,
        }
    }

    fn controls(&self) -> impl Iterator<Item = (Button, Hit, &'static str)> {
        let surface = self.surface;
        let scale = surface.scale.value();
        // Keep the site's name in view before giving the controls more room.
        let extra = self.extra_width();
        let wide = surface.width >= 400 * scale && {
            let left = surface.width.saturating_sub(96 * scale + extra as usize);
            let columns = (left / (CELL_WIDTH * scale)).saturating_sub(2);
            let url = self.named_address().0;
            url.is_none_or(|url| shown::least(url) <= columns)
        };
        let stop = self.loading.is_some() || self.current.refresh.is_some();
        let widths = if wide { [32, 32, 32] } else { [28, 28, 32] };
        let show = surface.width >= 176 * scale && surface.height >= 2 * ROW * scale;
        let mut x = 0;
        [
            Hit::Back,
            Hit::Forward,
            if stop { Hit::Stop } else { Hit::Reload },
        ]
        .into_iter()
        .zip(widths)
        .filter_map(move |(action, cells)| {
            if !show {
                return None;
            }
            let rect = Rect {
                x,
                y: 0,
                width: (cells * scale) as u32,
                height: (ROW * scale) as u32,
            };
            x += i64::from(rect.width);
            Some((Button::new(surface, rect)?, action, ""))
        })
        .chain(
            [(Hit::NewTab, "+", 96, 32), (Hit::Menu, "Menu", 64, 64)]
                .into_iter()
                .filter_map(move |(hit, label, left, width)| {
                    if extra == 0 {
                        return None;
                    }
                    let rect = Rect {
                        x: (surface.width - left * scale) as i64,
                        y: 0,
                        width: (width * scale) as u32,
                        height: (ROW * scale) as u32,
                    };
                    Some((Button::new(surface, rect)?, hit, label))
                }),
        )
    }

    fn extra_width(&self) -> u32 {
        let scale = self.surface.scale.value();
        if self.surface.width >= 480 * scale && self.surface.height >= 2 * ROW * scale {
            (96 * scale) as u32
        } else {
            0
        }
    }

    pub(super) fn address_rect(&self) -> Rect {
        let width = self
            .controls()
            .take(3)
            .map(|(button, _, _)| button.rect().width)
            .sum::<u32>();
        Rect {
            x: i64::from(width),
            y: 0,
            width: (self.surface.width as u32).saturating_sub(width + self.extra_width()),
            height: (ROW * self.surface.scale.value()) as u32,
        }
    }

    fn enabled(&self, action: Hit) -> bool {
        match action {
            Hit::NewTab => self.tabs.room(),
            Hit::Menu => true,
            Hit::Find(part) => self.find_enabled(part),
            Hit::Start(action) => self.start_enabled(action),
            Hit::Back => !self.back.is_empty() || self.script_delta(Motion::Back).is_some(),
            Hit::Forward => {
                !self.forward.is_empty() || self.script_delta(Motion::Forward).is_some()
            }
            Hit::Reload => self.current.visible_url().is_some() || self.current.held.is_some(),
            Hit::Stop => self.loading.is_some() || self.current.refresh.is_some(),
            Hit::Suggestion(_) => true,
            Hit::Address { .. } | Hit::Tab(_) | Hit::Disabled => false,
        }
    }

    fn suggestion_panel(&self) -> Option<(Panel, usize)> {
        if self.private || self.focus != Focus::Address {
            return None;
        }
        let found = self.suggestions.as_ref()?;
        let count = found.len();
        let address = self.address_rect();
        let columns = address.width as usize / (CELL_WIDTH * self.surface.scale.value());
        let label = columns.checked_sub(5)?;
        // Keep keyboard completion when the menu would hide the host
        // or truncate two choices to the same visible text.
        for (i, choice) in found.iter().enumerate() {
            let url = choice.url.as_str();
            let origin_len = url.split_once("://").map_or(url.len(), |(scheme, rest)| {
                scheme.len() + 3 + rest.find('/').unwrap_or(rest.len())
            });
            if origin_len > label
                || found.iter().take(i).any(|other| {
                    other
                        .url
                        .as_str()
                        .bytes()
                        .take(label)
                        .eq(url.bytes().take(label))
                })
            {
                return None;
            }
        }
        let height = address.height as usize;
        let bottom = self.status().rect().y.max(0) as usize;
        let rows = count.min(bottom.checked_div(height)?.saturating_sub(1));
        let panel = Panel::within(
            self.surface,
            Rect {
                y: height as i64,
                height: (rows * height) as u32,
                ..address
            },
        )?;
        let first = self
            .suggested
            .map_or(0, |at| at.saturating_add(1).saturating_sub(rows));
        Some((panel, first))
    }

    pub(super) fn navigation_hit(&self, x: i64, y: i64) -> Option<Hit> {
        if let Some(hit) = self.find_hit(x, y) {
            return Some(hit);
        }
        if let Some((panel, first)) = self.suggestion_panel() {
            if let Some(at) = panel.hit(x, y) {
                return Some(Hit::Suggestion(first + at));
            }
        }
        self.controls()
            .chain(self.start_buttons())
            .find(|(b, _, _)| b.hit(x, y))
            .map(|(_, hit, _)| hit)
    }

    pub(super) fn pointed(&self) -> Option<Hit> {
        self.pointer.and_then(|(x, y)| self.navigation_hit(x, y))
    }

    pub(super) fn navigation_paint(&self, canvas: &mut dyn Canvas) {
        let damage = self.surface.bounds();
        let hovered = self.pointed();
        for (button, action, label) in self.controls().chain(self.start_buttons()) {
            let enabled = self.enabled(action);
            let selected = enabled
                && if self.menu.is_some() {
                    self.browser_menu_open() && action == Hit::Menu
                } else {
                    self.pressed.or(hovered) == Some(action)
                };
            button.emit(label, selected, enabled, damage, &mut |draw| {
                canvas.draw(draw)
            });
            if matches!(action, Hit::Back | Hit::Forward | Hit::Reload | Hit::Stop) {
                let ink = if !enabled {
                    td_ui::chrome::DISABLED
                } else if selected {
                    PAPER
                } else {
                    td_ui::raster::INK
                };
                symbol(button.rect(), action, self.surface.scale, ink, canvas);
            }
        }
        let (Some((panel, first)), Some(found)) =
            (self.suggestion_panel(), self.suggestions.as_ref())
        else {
            return;
        };
        let selected = match self.pressed {
            Some(Hit::Suggestion(at)) => Some(at),
            _ => self.suggested.or(match hovered {
                Some(Hit::Suggestion(at)) => Some(at),
                _ => None,
            }),
        };
        let columns = panel.rect().width as usize / (self.surface.scale.value() * CELL_WIDTH);
        let rows = found.iter().skip(first).map(|s| {
            let title = if s.title.len().saturating_add(s.url.len()).saturating_add(7) <= columns {
                s.title.as_str()
            } else {
                ""
            };
            Row {
                label: s.url.as_str(),
                shortcut: title,
                enabled: true,
                checked: false,
            }
        });
        panel.emit(
            rows,
            selected
                .and_then(|at| at.checked_sub(first))
                .unwrap_or(usize::MAX),
            damage,
            &mut |draw| canvas.draw(draw),
        );
    }

    pub(super) fn navigation_press(&mut self, x: i64, y: i64) -> bool {
        let Some(hit) = self.navigation_hit(x, y) else {
            return false;
        };
        self.pressed = Some(if self.enabled(hit) {
            hit
        } else {
            Hit::Disabled
        });
        true
    }

    pub(super) fn navigation_release(&mut self, hit: Hit, x: i64, y: i64) {
        if let Hit::Tab(from) = hit {
            return self.drop_tab(from, x, y);
        }
        if self.navigation_hit(x, y) != Some(hit) || !self.enabled(hit) {
            return;
        }
        if hit == Hit::Menu {
            self.open_menu();
            return;
        }
        if let Hit::Start(action) = hit {
            return self.start_action(action);
        }
        if let Hit::Find(part) = hit {
            return self.find_action(part);
        }
        let local = match hit {
            Hit::Back => self.script_delta(Motion::Back).is_some(),
            Hit::Forward => self.script_delta(Motion::Forward).is_some(),
            _ => false,
        };
        if !local {
            self.supersede_click();
        }
        if let Hit::Suggestion(at) = hit {
            if let Some(found) = self.suggestions.take() {
                self.let_suggestions_go();
                if let Some(item) = found.get(at) {
                    self.go(item.url.as_str());
                }
            }
            return;
        }
        self.let_suggestions_go();
        if hit == Hit::NewTab {
            self.new_tab(false);
            return;
        }
        self.focus = Focus::Page;
        self.show_address();
        match hit {
            Hit::Back => self.step(Motion::Back),
            Hit::Forward => self.step(Motion::Forward),
            Hit::Reload => self.reload(),
            Hit::Stop => {
                self.stop();
            }
            Hit::NewTab
            | Hit::Menu
            | Hit::Suggestion(_)
            | Hit::Tab(_)
            | Hit::Address { .. }
            | Hit::Start(_)
            | Hit::Find(_)
            | Hit::Disabled => {}
        }
    }
}
