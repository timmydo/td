//! What the address row names, and editing it with the pointer or
//! clipboard (DESIGN.md, "What the address row names").
use super::navigation::Hit;
use super::*;
use td_ui::chrome::Field;

/// The most cells of an address the row paints, and the bytes they take.
const PAINTED: usize = 1000;
const PAINTED_BYTES: usize = PAINTED * 4;

/// `url` with its fragment as the window shows it. A fragment too long
/// for the buffers goes, marked; the page it is in stays named.
pub(super) fn address_text<'a>(
    url: &Url,
    fragment: Option<&str>,
    whole: &'a mut [u8; MAX_ADDRESS],
    cut: &'a mut [u8; MAX_ADDRESS],
) -> &'a str {
    let (origin, path) = (url.origin(), url.path_and_query());
    let hash = if fragment.is_some() { "#" } else { "" };
    let fragment = document::visible(fragment.unwrap_or_default());
    td_alloc::format_into(whole, format_args!("{origin}{path}{hash}{fragment}"))
        .or_else(|_| td_alloc::format_into(cut, format_args!("{origin}{path}#{}", shown::CUT)))
        .unwrap_or_default()
}

impl App {
    /// The address the row names: the page's shown, or that of a load the
    /// person chose until they use the page still shown. With no page
    /// shown there is only what loads, or the entry held on the paper.
    pub(super) fn named_address(&self) -> (Option<&Url>, Option<&str>) {
        let shown = self.current.visible_url();
        match (&self.loading, &self.current.held) {
            (Some(loading), _) if loading.named || shown.is_none() => {
                (Some(&loading.url), loading.fragment.as_deref())
            }
            (None, Some(held)) if shown.is_none() => (Some(&held.url), held.fragment.as_deref()),
            _ => (shown, self.current.fragment.as_deref()),
        }
    }

    /// The row's text made the address it names.
    pub(super) fn show_address(&mut self) {
        if matches!(self.pressed, Some(Hit::Address { .. })) {
            self.pressed = Some(Hit::Disabled);
        }
        self.let_suggestions_go();
        let (mut whole, mut cut) = ([0u8; MAX_ADDRESS], [0u8; MAX_ADDRESS]);
        let text = match self.named_address() {
            (Some(url), fragment) => address_text(url, fragment, &mut whole, &mut cut),
            (None, _) => "",
        };
        // Refused, the row says nothing rather than what it said before.
        if self.address.set_text(text).is_err() {
            let _ = self.address.clear();
        }
        // Still being edited it is selected whole, its site in view.
        if self.focus == Focus::Address {
            let _ = self.address.act(Action::SelectAll);
        }
        self.address_held = false;
    }

    /// The row keeps its text while it has the focus; once the focus has
    /// left, however it left, the row names the page again.
    pub(super) fn rest_address(&mut self) {
        if self.focus == Focus::Address {
            self.address_held = true;
        } else if self.address_held {
            self.show_address();
        }
    }

    /// The person used the page shown while a load they chose is out: the
    /// row names the page that took the input.
    pub(super) fn page_used(&mut self) {
        if let Some(loading) = self.loading.as_mut().filter(|loading| loading.named) {
            loading.named = false;
            if self.focus != Focus::Address {
                self.show_address();
            }
        }
    }

    /// Whether the row paints its address cut to keep the site in view,
    /// not the editor's own scroll: not edited, selected whole or by a
    /// press still held, or a suggestion just stepped to.
    fn address_whole(&self) -> bool {
        let len = self.address.text().chars().count();
        let selecting = matches!(
            self.pressed,
            Some(Hit::Address {
                select_all: true,
                ..
            })
        );
        self.focus != Focus::Address
            || selecting
            || self.address.selection() == Some((0, len))
            || (self.suggested.is_some()
                && self.address.selection().is_none()
                && self.address.caret() == len)
    }

    pub(super) fn paint_address(&mut self, entry: TextEntry, canvas: &mut dyn Canvas) {
        const EMPTY: &str = "Address or search";
        let bounds = self.surface.bounds();
        let focused = self.focus == Focus::Address;
        if !self.address_whole() {
            self.address.reveal(entry);
            let field = self.address.field(EMPTY, focused, focused);
            return entry.emit(field, bounds, &mut |draw| canvas.draw(draw));
        }
        let mut buffer = [0u8; PAINTED_BYTES];
        let shown = shown::address(self.address.text(), entry.columns().min(PAINTED));
        let text =
            td_alloc::format_into(&mut buffer, format_args!("{shown}")).unwrap_or(shown::CUT);
        let selected = focused && self.address.selection().is_some();
        let field = Field {
            text,
            placeholder: EMPTY,
            caret: text.chars().count(),
            anchor: selected.then_some(0),
            first: 0,
            masked: false,
            focused,
            caret_visible: focused && self.pressed.is_none(),
        };
        entry.emit(field, bounds, &mut |draw| canvas.draw(draw));
    }

    pub(super) fn paste_address(&mut self, line: &str) {
        if self.address.paste(line) == Ok(Outcome::Changed) {
            self.suggest(td_alloc::Alloc::UNLIMITED);
        } else {
            self.let_suggestions_go();
        }
    }

    pub(super) fn address_press(&mut self, x: i64, y: i64, extend: bool) {
        self.rest_address();
        let focused = self.focus == Focus::Address;
        let select_all = !focused && !extend;
        let whole = self.address_whole();
        self.focus = Focus::Address;
        if let Some(entry) = TextEntry::new(self.surface, self.address_rect()) {
            match entry.hit(x, y, 0, usize::MAX).filter(|_| whole) {
                Some(cell) => {
                    // The caret goes to the character painted there, and
                    // the editor scrolls to keep it there.
                    let room = entry.columns();
                    let at = shown::column(self.address.text(), room.min(PAINTED), cell);
                    let anchor = self.address.anchor().filter(|_| focused);
                    let anchor = anchor.unwrap_or(self.address.caret());
                    let last = at.saturating_sub(cell).saturating_add(room);
                    for column in [0, last] {
                        let _ = self.address.put(column, false);
                        self.address.reveal(entry);
                    }
                    let _ = self.address.put(anchor, false);
                    let _ = self.address.put(at, extend);
                }
                None => {
                    let _ = self.address.place(entry, x, y, extend);
                }
            }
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
