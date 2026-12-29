//! Page actions for a right press. Keep the link that was under the
//! pointer. Firefox takes the snapshot itself, even after a page edit.
use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum PageAction {
    OpenLink,
    Behind,
    CopyLink,
    SaveLink,
    CopySelection,
    CopyPage,
    FirefoxLink,
    FirefoxPage,
    ConfirmFirefox,
    Find,
    Back,
    Forward,
    Reload,
}

pub(super) struct PageMenu {
    link: Option<Link>,
    selection: Option<Selection>,
    firefox: Option<Result<firefox::Target, &'static str>>,
    driven: bool,
}

struct Link {
    at: (i64, i64),
    node: NodeId,
    target: Reference,
    _charge: td_alloc::Charge,
}

/// Omit unavailable actions altogether, without leaving a blank row.
pub(super) fn page_rows<'a, const N: usize>(
    items: &'a mut [Node<'static, Command>; N],
    first: usize,
    firefox: bool,
) -> &'a mut [Node<'static, Command>] {
    let mut count = 0;
    for item in (*items).into_iter().skip(first) {
        if !firefox
            && matches!(
                item.item,
                Item::Action(Command::Page(
                    PageAction::FirefoxLink | PageAction::FirefoxPage
                ))
            )
        {
            continue;
        }
        if let Some(slot) = items.get_mut(count) {
            *slot = item;
            count += 1;
        }
    }
    items.get_mut(..count).unwrap_or_default()
}

impl App {
    pub(super) fn browser_page(&self) -> Option<PageMenu> {
        Some(PageMenu {
            link: None,
            selection: None,
            firefox: Some(self.firefox_page()?),
            driven: self.driven,
        })
    }

    fn hit_link(&mut self, x: i64, y: i64) -> Option<(NodeId, crate::address::Held<Reference>)> {
        let index = self.link_at(x, y)?;
        if self.current.doc.script.is_some() && !self.link_on_path(index, x, y) {
            return None;
        }
        let laid = self.current.laid()?;
        let &(node, _) = self.current.view.ring(laid).get(index)?;
        let target = self.link_target(index)?.ok()?;
        matches!(*target, Reference::Fetch { .. }).then_some((node, target))
    }

    pub(in crate::app) fn page_menu(&mut self, x: i64, y: i64) {
        if self.suggestions.is_some() {
            self.let_suggestions_go();
            return;
        }
        if !self.page_rect().contains(x, y)
            || self.current.laid().is_none() && self.current.visible_url().is_none()
        {
            return;
        }
        self.page_used();
        let link = match self.hit_link(x, y) {
            Some((node, held)) => {
                let (target, room) = held.into_charged();
                let Reference::Fetch { url, fragment } = &target else {
                    return;
                };
                let bytes = address_bytes(url, fragment.as_ref());
                let Ok(charge) = room.map_or_else(|| self.window_budget.charge(bytes), Ok) else {
                    self.message = Some(Cow::Borrowed("no memory for the link"));
                    return;
                };
                Some(Link {
                    at: (x, y),
                    node,
                    target,
                    _charge: charge,
                })
            }
            _ => None,
        };
        let page = self.current.doc.page().is_some();
        let selected = self
            .current
            .view
            .selection
            .and_then(Selection::range)
            .is_some();
        let firefox = self.firefox_page();
        let ready = self.firefox.pending.is_none();
        let mut items = [
            row(
                "Open link in new tab",
                "",
                self.tabs.room(),
                Command::Page(PageAction::OpenLink),
            ),
            row(
                "Open in background",
                "",
                self.tabs.room(),
                Command::Page(PageAction::Behind),
            ),
            row(
                "Copy link address",
                "",
                true,
                Command::Page(PageAction::CopyLink),
            ),
            row(
                "Save link",
                "",
                !self.saving.full(),
                Command::Page(PageAction::SaveLink),
            ),
            row(
                "Open link in Firefox",
                "",
                ready,
                Command::Page(PageAction::FirefoxLink),
            ),
            row(
                "Copy selection",
                "Ctrl+C",
                selected,
                Command::Page(PageAction::CopySelection),
            ),
            row(
                "Copy page address",
                "",
                self.current.visible_url().is_some(),
                Command::Page(PageAction::CopyPage),
            ),
            row(
                "Open in Firefox",
                "",
                ready,
                Command::Page(PageAction::FirefoxPage),
            ),
            row(
                "Find in page",
                "Ctrl+F",
                page,
                Command::Page(PageAction::Find),
            ),
            row(
                "Back",
                "Alt+Left",
                !self.back.is_empty() || self.script_delta(Motion::Back).is_some(),
                Command::Page(PageAction::Back),
            ),
            row(
                "Forward",
                "Alt+Right",
                !self.forward.is_empty() || self.script_delta(Motion::Forward).is_some(),
                Command::Page(PageAction::Forward),
            ),
            row(
                "Reload",
                "Ctrl+R",
                self.current.visible_url().is_some() && self.loading.is_none(),
                Command::Page(PageAction::Reload),
            ),
        ];
        let first = if link.is_some() { 0 } else { 5 };
        self.show_menu(
            page_rows(&mut items, first, firefox.is_some()),
            x,
            y,
            MenuFor::Context(PageMenu {
                link,
                selection: self.current.view.selection,
                firefox,
                driven: self.driven,
            }),
        );
    }

    fn firefox_page(&self) -> Option<Result<firefox::Target, &'static str>> {
        let doc = &self.current.doc;
        if doc.source || doc.own_list || self.reading.is_some() {
            return None;
        }
        Some(firefox::Target::capture(
            &self.window_budget,
            self.current.visible_url()?,
            self.current.fragment.as_deref(),
            doc.posted.is_some() || self.current.posted.is_some(),
        ))
    }

    fn firefox_action(&mut self, menu: PageMenu, action: PageAction) {
        if self.driven || menu.driven {
            self.message = Some(Cow::Borrowed("only you can open an address in Firefox"));
            return;
        }
        if self.firefox.pending.is_some() {
            self.message = Some(Cow::Borrowed(firefox::BUSY));
            return;
        }
        let target = if action == PageAction::FirefoxLink {
            let Some(Link {
                target: Reference::Fetch { url, fragment },
                ..
            }) = menu.link
            else {
                return;
            };
            firefox::Target::capture(&self.window_budget, &url, fragment.as_deref(), false)
        } else {
            let Some(page) = menu.firefox else { return };
            page
        };
        let target = match target {
            Ok(target) => target,
            Err(why) => {
                self.message = Some(Cow::Borrowed(why));
                return;
            }
        };
        if self.private && !self.firefox.confirmed && action != PageAction::ConfirmFirefox {
            if self.surface.height < 5 * self.address_rect().height as usize {
                self.message = Some(Cow::Borrowed("enlarge the window for the Firefox warning"));
                return;
            }
            let mut rows = [
                row("Firefox keeps URLs in history", "", false, Command::Dismiss),
                row("Cancel", "Esc", true, Command::Dismiss),
                row(
                    "Open in Firefox",
                    "",
                    true,
                    Command::Page(PageAction::ConfirmFirefox),
                ),
            ];
            self.show_menu(
                &mut rows,
                0,
                0,
                MenuFor::Context(PageMenu {
                    link: None,
                    selection: None,
                    firefox: Some(Ok(target)),
                    driven: false,
                }),
            );
            return;
        }
        self.send_firefox(target);
    }

    pub(super) fn page_action(
        &mut self,
        menu: PageMenu,
        command: PageAction,
        clipboard: &mut dyn Clipboard,
    ) {
        match command {
            PageAction::OpenLink
            | PageAction::Behind
            | PageAction::CopyLink
            | PageAction::SaveLink => {
                let Some(link) = menu.link else { return };
                let Some((_, target)) = self
                    .hit_link(link.at.0, link.at.1)
                    .filter(|(node, target)| *node == link.node && **target == link.target)
                else {
                    self.message = Some(Cow::Borrowed("link changed, open the menu again"));
                    return;
                };
                let (target, room) = target.into_charged();
                if matches!(command, PageAction::CopyLink) {
                    if let Reference::Fetch { url, fragment } = target {
                        let address = ShownAddress::Fetched(url, fragment, room);
                        self.offer_copy(
                            OwnedText::from_pieces(&self.window_budget, address.pieces(), MAX_COPY),
                            clipboard,
                        );
                    }
                } else {
                    let by = if self.current.doc.own_list {
                        Chooser::Person
                    } else {
                        self.page_link_chooser(link.node)
                    };
                    if command == PageAction::SaveLink {
                        if let Reference::Fetch { url, .. } = target {
                            self.save_link(url, by);
                        }
                    } else {
                        self.open_tab(target, matches!(command, PageAction::OpenLink), by);
                    }
                }
            }
            PageAction::CopySelection => {
                if menu.selection == self.current.view.selection {
                    if let Some(text) = self.selected_text() {
                        return self.offer_copy(text, clipboard);
                    }
                }
                self.message = Some(Cow::Borrowed("selection changed, select the text again"));
            }
            PageAction::CopyPage => {
                if let Some(url) = self.current.visible_url() {
                    let fragment = self.current.fragment.as_deref();
                    let hash = if fragment.is_some() { "#" } else { "" };
                    let parts = [url.origin(), url.path_and_query(), hash]
                        .into_iter()
                        .chain(document::visible_parts(fragment.unwrap_or("")));
                    self.offer_copy(
                        OwnedText::from_pieces(&self.window_budget, parts, MAX_COPY),
                        clipboard,
                    );
                }
            }
            PageAction::FirefoxLink | PageAction::FirefoxPage | PageAction::ConfirmFirefox => {
                self.firefox_action(menu, command)
            }
            PageAction::Find => self.open_find(),
            PageAction::Back => self.step(Motion::Back),
            PageAction::Forward => self.step(Motion::Forward),
            PageAction::Reload => self.reload(),
        }
    }
}
