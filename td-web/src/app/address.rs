//! Editing the address row with the pointer or clipboard.
use super::navigation::Hit;
use super::*;

impl App {
    pub(super) fn paste_address(&mut self, line: &str) {
        if self.address.paste(line) == Ok(Outcome::Changed) {
            self.suggest(td_alloc::Alloc::UNLIMITED);
        } else {
            self.let_suggestions_go();
        }
    }

    pub(super) fn address_press(&mut self, x: i64, y: i64, extend: bool) {
        let select_all = self.focus != Focus::Address && !extend;
        self.focus = Focus::Address;
        if let Some(entry) = TextEntry::new(self.surface, self.address_rect()) {
            self.address.place(entry, x, y, extend);
            self.pressed = Some(Hit::Address {
                last_x: x,
                select_all,
            });
        }
    }

    pub(super) fn address_motion(&mut self, phase: PointerPhase, x: i64, y: i64) -> bool {
        let Some(Hit::Address { last_x, select_all }) = self.pressed else {
            return false;
        };
        let release = phase == PointerPhase::Release;
        if release {
            self.pressed = None;
        }
        if self.focus != Focus::Address {
            return true;
        }
        let Some(entry) = TextEntry::new(self.surface, self.address_rect()) else {
            return true;
        };
        // Keep the press column until a drag rules out select-all.
        if select_all
            && x.abs_diff(last_x) < 3 * self.surface.scale.value() as u64
            && entry.rect().contains(x, y)
        {
            if release {
                let _ = self.address.act(Action::SelectAll);
            }
        } else {
            if !release || x != last_x {
                self.address.drag(entry, x, y);
                self.address.reveal(entry);
            }
            if !release {
                self.pressed = Some(Hit::Address {
                    last_x: x,
                    select_all: false,
                });
            }
        }
        true
    }
}
