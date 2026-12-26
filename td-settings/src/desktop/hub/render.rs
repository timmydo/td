use super::{Hub, Kind, Layout, Mode, Review, Target, Update};
use crate::desktop::view::Paint;
use td_ui::chrome::Button;
use td_ui::raster::{Draw, GlyphStyle, Rect, ACCENT, CHROME, INK, PAPER, SELECTED, WARNING};

const HELP: &[(&str, &str)] = &[
    ("Brightness keys", "Adjust display by 5%"),
    ("Super+?", "Window shortcuts"),
    ("Super+L", "Lock if enrolled"),
    ("Ctrl+Alt+Escape", "Physical menu"),
    ("D / Z", "Display off / sleep"),
    ("R / P", "Restart / power off"),
    ("B", "Review rollback"),
];
impl Hub {
    pub(super) fn visible(l: Layout) -> usize {
        if l.tall() {
            16
        } else {
            7
        }
    }
    fn row(&self, l: Layout, i: usize) -> Rect {
        let y = match self.mode {
            Mode::Updates if l.tall() => 4 + 2 * i,
            Mode::Updates => 2 + i,
            _ if l.tall() => 5 + i,
            _ => 4 + i,
        };
        l.line(y)
    }
    fn button(l: Layout, t: Target) -> Option<Button> {
        let y = if l.tall() { 2 } else { 1 };
        // Leave confirmation off every list row, even for a second click.
        let confirm = if l.tall() { 21 } else { 11 };
        let rect = match t {
            Target::Read(Mode::Updates) => l.rect(l.width() - 11, y, 11),
            Target::Read(Mode::Scan) => l.rect(l.width() - 19, y, 8),
            Target::Read(Mode::Saved) => l.rect(l.width() - 10, y, 10),
            Target::Confirm => l.rect(0, confirm, 18),
            Target::Cancel => l.rect(20, confirm, 10),
            _ => return None,
        };
        Button::new(l.0, rect)
    }

    pub(super) fn hit(&self, l: Layout, x: i64, y: i64) -> Option<Target> {
        let controls: &[Target] = if self.review.is_some() {
            &[Target::Confirm, Target::Cancel]
        } else if self.mode == Mode::Updates {
            &[Target::Read(Mode::Updates)]
        } else {
            &[Target::Read(Mode::Saved), Target::Read(Mode::Scan)]
        };
        if let Some(t) = controls
            .iter()
            .find(|&&t| Self::button(l, t).is_some_and(|b| b.hit(x, y)))
        {
            return Some(*t);
        }
        if self.review.is_some() {
            return None;
        }
        let offset = self.offset(l);
        (0..Self::visible(l).min(self.len().saturating_sub(offset)))
            .find(|&i| self.row(l, i).contains(x, y))
            .map(|i| Target::Row(offset + i))
    }

    fn control(&self, p: &mut Paint<'_>, t: Target, label: &str, selected: bool) {
        if let Some(button) = Self::button(p.layout, t) {
            button.emit(
                label,
                selected || self.pressed == Some(t),
                self.pending.is_none() && (!self.invalid || t != Target::Confirm),
                p.damage,
                p.sink,
            );
        }
    }
    fn prompt(&self, p: &mut Paint<'_>, review: &Review, focused: bool) {
        let l = p.layout;
        let y = if l.tall() { 2 } else { 1 };
        let action = match review {
            Review::Network(net, key) => {
                let title = if self.mode == Mode::Saved {
                    "Forget this Wi-Fi network?"
                } else if key.is_some() {
                    "Join this WPA2 network?"
                } else {
                    "Join an open network without encryption?"
                };
                p.line(y, title, ACCENT);
                let mut bytes = [0; 34];
                if let Ok(text) =
                    td_alloc::format_into(&mut bytes, format_args!("\"{}\"", net.name()))
                {
                    p.line(y + 1, text, INK)
                }
                if let Some(key) = key {
                    p.line(if l.tall() { 5 } else { 3 }, "Wi-Fi password", INK);
                    if let Some(entry) = l.entry() {
                        entry.emit(
                            key.field("8-63 ASCII characters or 64 hex digits", focused, focused),
                            p.damage,
                            p.sink,
                        );
                    }
                }
                let notes = if l.tall() { 10 } else { 6 };
                if self.mode == Mode::Saved {
                    p.line(notes, "This can disconnect the computer.", WARNING);
                    p.line(notes + 1, "Rejoining may require a password.", INK);
                    "Forget network"
                } else {
                    p.line(notes, "Saves before connecting. At 16 saved", INK);
                    p.line(notes + 1, "networks the last one may be removed.", WARNING);
                    "Save and join"
                }
            }
            Review::Update(kind) => {
                p.line(
                    y,
                    if *kind == Update::Release {
                        "Install a signed release?"
                    } else {
                        "Build and install trusted main?"
                    },
                    ACCENT,
                );
                p.line(y + 2, "The service fetches the revision after", INK);
                p.line(y + 3, "approval. Restart later to boot it.", INK);
                p.line(y + 5, "Press Ctrl+Alt+Escape, then H.", ACCENT);
                p.line(y + 6, "Review the source and no-reboot choice.", INK);
                "Request review"
            }
        };
        self.control(p, Target::Confirm, action, true);
        self.control(p, Target::Cancel, "Cancel", false);
    }

    fn updates(&self, p: &mut Paint<'_>, focused: bool) {
        let l = p.layout;
        let y = if l.tall() { 2 } else { 1 };
        self.control(p, Target::Read(Mode::Updates), "Refresh", false);
        p.text(
            l.rect(0, y, l.width() - 12),
            self.data.job.text().unwrap_or("Update status unavailable"),
            GlyphStyle::medium(ACCENT, PAPER),
        );
        for (i, (label, verb, available)) in [
            ("Software and shared folders", "Open", self.data.software),
            ("Install signed release", "Review", self.data.update),
            ("Build and install trusted main", "Review", self.data.update),
        ]
        .into_iter()
        .enumerate()
        {
            let rect = self.row(l, i);
            let (fg, bg) = if focused && self.selected == i {
                (PAPER, SELECTED)
            } else {
                (INK, CHROME)
            };
            p.fill(rect, bg);
            let mut op = rect;
            op.x += i64::from(l.rect(0, 0, l.width() - 9).width);
            op.width = l.rect(0, 0, 9).width;
            p.text(rect, label, GlyphStyle::medium(fg, bg).bold());
            p.text(
                op,
                if available { verb } else { "Offline" },
                GlyphStyle::medium(fg, bg),
            );
        }
        if l.tall() {
            p.line(5, "In Software, press f for app folders.", INK);
            p.line(9, "Both requests leave restart to you.", INK);
        }
        let top = if l.tall() { 12 } else { 5 };
        for (i, &(keys, what)) in HELP.iter().enumerate() {
            p.text(
                l.rect(0, top + i, 16),
                keys,
                GlyphStyle::medium(ACCENT, PAPER),
            );
            p.text(
                l.rect(17, top + i, l.width() - 17),
                what,
                GlyphStyle::medium(INK, PAPER),
            );
        }
    }

    fn wifi(&self, p: &mut Paint<'_>, focused: bool) {
        let l = p.layout;
        let y = if l.tall() { 2 } else { 1 };
        p.line(y, "Wi-Fi networks", ACCENT);
        self.control(p, Target::Read(Mode::Scan), "Scan", self.mode == Mode::Scan);
        self.control(
            p,
            Target::Read(Mode::Saved),
            "Saved",
            self.mode == Mode::Saved,
        );
        p.line(
            y + 1,
            self.data
                .connected
                .text()
                .unwrap_or("Network status unavailable"),
            INK,
        );
        if self.pending.is_some() {
            return;
        }
        let Some(list) = &self.data.list else {
            p.line(y + 3, "Wi-Fi service or scan unavailable.", WARNING);
            return;
        };
        let mut bytes = [0; 96];
        if let Ok(s) = td_alloc::format_into(
            &mut bytes,
            format_args!(
                "{}   {} / {}",
                if self.mode == Mode::Scan {
                    "Nearby"
                } else {
                    "Saved"
                },
                self.len().min(self.selected + 1),
                self.len()
            ),
        ) {
            p.line(y + 2, s, ACCENT);
        }
        if list.len == 0 {
            p.line(y + 3, "No networks to show.", INK)
        }
        if list.skipped {
            p.line(
                if l.tall() { 21 } else { 11 },
                "Skipped escaped or excess names.",
                WARNING,
            );
        }
        let offset = self.offset(l);
        for i in 0..Self::visible(l) {
            let index = offset + i;
            let Some(net) = list.get(index) else { break };
            let rect = self.row(l, i);
            let (fg, bg) = if focused && self.selected == index {
                (PAPER, SELECTED)
            } else {
                (INK, CHROME)
            };
            p.fill(rect, bg);
            let tag = if net.joined {
                "Joined"
            } else {
                match net.kind {
                    Kind::Open => "Open",
                    Kind::Personal => "WPA2",
                    Kind::Unsupported => "Other",
                }
            };
            if let Ok(text) =
                td_alloc::format_into(&mut bytes, format_args!("{tag:<7}\"{}\"", net.name()))
            {
                p.text(rect, text, GlyphStyle::medium(fg, bg));
            }
            if l.width() >= 56 {
                if let Some(dbm) = net.signal {
                    if let Ok(strength) =
                        td_alloc::format_into(&mut bytes, format_args!("{dbm} dBm"))
                    {
                        let mut right = rect;
                        right.x += i64::from(l.rect(0, 0, 44).width);
                        right.width = l.rect(0, 0, 12).width;
                        p.text(right, strength, GlyphStyle::medium(fg, bg));
                    }
                }
            }
        }
    }

    pub(in crate::desktop) fn emit(
        &self,
        l: Layout,
        focused: bool,
        damage: Rect,
        sink: &mut dyn FnMut(Draw),
    ) {
        let mut p = Paint {
            layout: l,
            damage,
            sink,
        };
        if !l.fits() {
            p.line(1, "Enlarge the window", WARNING);
        } else if let Some(review) = &self.review {
            self.prompt(&mut p, review, focused);
        } else if self.mode == Mode::Updates {
            self.updates(&mut p, focused);
        } else {
            self.wifi(&mut p, focused);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::{software, List};
    use super::*;
    use td_ui::raster::{Primitive, Scale, Surface};
    use td_ui::window::Input;

    fn key(chord: &str) -> Input<'_> {
        Input::Key {
            chord,
            repeat: false,
        }
    }

    #[test]
    fn separate_confirmations_even_with_full_lists() {
        for (w, h, scale) in [(368, 312, 1), (800, 600, 1), (1600, 1200, 2)] {
            let l = Layout(Surface::new(w, h, Scale::new(scale).unwrap()).unwrap());
            let mut hub = Hub::new(false);
            hub.data.list = Some(List::parse(&"open  \"guest\"\n".repeat(65), Mode::Saved));
            assert!(hub.data.list.as_ref().unwrap().skipped);
            let confirm = Hub::button(l, Target::Confirm).unwrap().rect();
            assert_eq!(hub.len(), 64);
            for i in 0..Hub::visible(l) {
                assert!(hub.row(l, i).intersection(confirm).is_none());
            }
            hub.input(
                Input::Wheel {
                    rows: 100,
                    columns: 0,
                },
                l,
            );
            assert_eq!(hub.selected, 63);
            hub.submitted(l.0);
            hub.input(key("Return"), l);
            assert!(hub.review.is_some());
            hub.input(key("C-Return"), l);
            assert!(hub.pending.is_none());
            hub.submitted(l.0);
            hub.input(key("Return"), l);
            assert!(hub.pending.is_none());
            assert!(hub.cancel());
        }
    }

    #[test]
    fn separate_pointer_review_and_cancel_on_blur_resize_or_switch() {
        use crate::desktop::{Desktop, Page};
        use crate::Section;
        use td_ui::window::PointerPhase;

        let surface = Surface::new(800, 600, Scale::new(1).unwrap()).unwrap();
        let l = Layout(surface);
        let click = |desktop: &mut Desktop, rect: Rect| {
            for phase in [PointerPhase::Press, PointerPhase::Release] {
                desktop.input(
                    Input::Pointer {
                        phase,
                        x: rect.x + 3,
                        y: rect.y + 4,
                        extend: false,
                        follow: false,
                    },
                    surface,
                );
            }
        };
        for tab in [Page::Wifi, Page::Updates] {
            for cancel in [Input::Focus(false), Input::Resize(surface), key("C-1")] {
                let mut desktop = Desktop::new();
                desktop.focused = true;
                desktop.page = tab;
                let row = if tab == Page::Wifi {
                    desktop.wifi.mode = Mode::Scan;
                    desktop.wifi.data.list =
                        Some(List::parse(" -42 dBm  wpa2         \"home\"\n", Mode::Scan));
                    desktop.wifi.row(l, 0)
                } else {
                    desktop.updates.data.update = true;
                    desktop.updates.row(l, 1)
                };
                let confirm = Hub::button(l, Target::Confirm).unwrap().rect();
                assert!(row.intersection(confirm).is_none());
                desktop.submitted(surface);
                click(&mut desktop, row);
                assert!(desktop.hub().unwrap().review.is_some());
                click(&mut desktop, confirm);
                desktop.submitted(surface);
                click(&mut desktop, row);
                if tab == Page::Wifi {
                    desktop.input(key("a"), surface);
                    assert!(matches!(&desktop.wifi.review,
                        Some(Review::Network(_, Some(entry))) if entry.text() == "a"));
                }
                assert!(desktop.hub().unwrap().review.is_some());
                desktop.input(cancel, surface);
                let hub = if tab == Page::Wifi {
                    &desktop.wifi
                } else {
                    &desktop.updates
                };
                assert!(hub.review.is_none());
                assert!(hub.pending.is_none());
            }
        }
    }

    #[test]
    fn joining_masks_the_key_and_cancel_drops_it() {
        let mut hub = Hub::new(false);
        hub.mode = Mode::Scan;
        hub.data.list = Some(List::parse(" -42 dBm  wpa2         \"home\"\n", Mode::Scan));
        let l = Layout(Surface::new(800, 600, Scale::new(1).unwrap()).unwrap());
        hub.submitted(l.0);
        hub.input(key("Return"), l);
        for chord in ["a", "b", "c", "d", "e", "f", "g", "h"] {
            hub.input(key(chord), l);
        }
        assert!(
            matches!(&hub.review,Some(Review::Network(_,Some(entry))) if entry.masked() && entry.text()=="abcdefgh")
        );
        let mut frame = String::new();
        hub.emit(l, true, l.0.bounds(), &mut |d| {
            if let Primitive::Glyph { scalar, .. } = d.primitive {
                frame.push(scalar)
            }
        });
        assert!(frame.contains("home"));
        assert!(!frame.contains("abcdefgh"));
        assert!(hub.cancel());
        assert!(hub.review.is_none());
        assert!(hub.pending.is_none());
    }

    #[test]
    fn software_and_updates_use_the_installed_control_paths() {
        let cmd = software();
        assert_eq!(cmd.get_program(), "/bin/td-software");
        assert_eq!(cmd.get_args().len(), 0);
        assert!(cmd.get_envs().any(|(k, v)| k == "TD_CONTROL_SOCKET"
            && v.is_some_and(|s| s == "/run/td-compositor/1000/td-control")));
        for (kind, request) in [
            (Update::Release, "admin-update update --no-reboot"),
            (
                Update::Source,
                "admin-update update-from-source --no-reboot",
            ),
        ] {
            let command = kind.command();
            assert_eq!(command.get_program(), "/bin/td-authd");
            assert!(command.get_args().eq(["request-hostname", request]));
        }
        let mut hub = Hub::new(true);
        hub.select(1);
        assert!(hub.review.is_none());
        hub.data.update = true;
        hub.select(2);
        assert!(matches!(hub.review, Some(Review::Update(Update::Source))));
        assert!(hub.pending.is_none());
    }
}
