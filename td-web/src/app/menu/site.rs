//! Site controls name the exact origin that supplies the storage key.
use super::*;

fn explanation(confirm: Option<Clear>) -> &'static [&'static str] {
    match confirm {
        Some(Clear::Storage) => &["Clear Web Storage", "and IndexedDB?", "Cookies stay."],
        Some(Clear::Cookies) => &[
            "Clear cookies for",
            "this host on all",
            "ports and schemes?",
        ],
        None => &["Site information"],
    }
}

impl App {
    pub(in crate::app) fn site_url(&self) -> Option<&Url> {
        if self.loading.is_some() || self.current.held.is_some() {
            return None;
        }
        self.current.doc.url.as_ref()
    }

    pub(in crate::app) fn open_site(&mut self, confirm: Option<Clear>) {
        let Some(url) = self.site_url() else {
            self.message = Some(Cow::Borrowed("Open a page to see site information"));
            return;
        };
        let Ok(origin) = td_alloc::BudgetString::copy(&self.window_budget, url.origin()) else {
            self.message = Some(Cow::Borrowed("no room for site information"));
            return;
        };
        let scripts = if !self.script {
            "JavaScript disabled"
        } else if self.script_sites.is_off(url) {
            "Allow JavaScript"
        } else {
            "Disable JavaScript"
        };
        let blocking = if self.blocking.unavailable() {
            "Blocking unavailable"
        } else if self.blocking.is_off(&url.destination.host) {
            "Enable blocking"
        } else {
            "Disable blocking"
        };
        let mut controls = [
            row(scripts, "Ctrl+Shift+J", self.script, Command::Scripts),
            row(
                blocking,
                "Ctrl+Shift+B",
                !self.blocking.unavailable(),
                Command::Blocking,
            ),
            row("Clear cookies", "", true, Command::AskClear(Clear::Cookies)),
            row(
                "Clear site storage",
                "",
                true,
                Command::AskClear(Clear::Storage),
            ),
            row("Close", "Esc", true, Command::Dismiss),
        ];
        let mut question = [
            row("Cancel", "Esc", true, Command::Dismiss),
            row(
                if confirm == Some(Clear::Cookies) {
                    "Clear cookies"
                } else {
                    "Clear site storage"
                },
                "",
                true,
                Command::ClearSite,
            ),
        ];
        let items: &mut [_] = if confirm.is_some() {
            &mut question
        } else {
            &mut controls
        };
        let cols = self.detail_columns();
        let lines = origin.len().div_ceil(cols) + explanation(confirm).len();
        if lines > td_ui::chrome::PANEL_ROWS
            || self.surface.height / (ROW * self.surface.scale.value()) < items.len() + lines + 3
        {
            self.message = Some(Cow::Borrowed("enlarge the window to show this origin"));
            return;
        }
        self.details_menu(items, Details::Site { origin, confirm });
    }

    fn detail_columns(&self) -> usize {
        (self.surface.width / (CELL_WIDTH * self.surface.scale.value()))
            .min(80)
            .saturating_sub(6)
            .max(1)
    }

    pub(super) fn site_details(
        &self,
        canvas: &mut dyn Canvas,
        header: Rect,
        origin: &str,
        confirm: Option<Clear>,
    ) {
        let lines = origin
            .as_bytes()
            .chunks(self.detail_columns())
            .filter_map(|b| core::str::from_utf8(b).ok());
        self.paint_details(
            canvas,
            header,
            explanation(confirm).iter().copied().chain(lines),
        );
    }

    pub(super) fn clear_host_cookies(&mut self) {
        self.clear_behind();
        let Some(url) = self.site_url() else { return };
        let message = match self.cookies.forget_host(&url.destination.host) {
            Forgetting::Done => "Host cookies cleared, storage kept",
            Forgetting::Owed => "Host cookies cleared, profile rewrite pending",
            Forgetting::Refused => "Could not clear host cookies",
        };
        self.message = Some(Cow::Borrowed(message));
    }

    pub(super) fn clear_site(&mut self, origin: td_alloc::BudgetString) {
        let profile = if self.private {
            None
        } else {
            self.profile.as_ref().ok().map(|p| &**p)
        };
        let status = match self.storage.clear_origin(origin, profile, &self.renderer) {
            Ok(Forgetting::Done) => "Site storage cleared, cookies kept",
            Ok(Forgetting::Owed) => "Site storage cleared, profile rewrite pending",
            Ok(Forgetting::Refused) => "Could not delete saved databases, data may return",
            Err(reason) => reason,
        };
        self.message = Some(Cow::Borrowed(status));
    }
}
