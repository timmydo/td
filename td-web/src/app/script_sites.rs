//! The window controls admission by the final document's site. A
//! navigation never takes a site from the document or its base URL.
use super::{script, status_message, App, Budget, BudgetShared, Cow, Current};
use crate::{
    cookies::{same_site, Site},
    document::script::Grant,
    fetch::Reply,
    shown,
};
use std::sync::{Mutex, PoisonError};
use td_alloc::BudgetVec;
use td_url::Url;

const MAX_OFF: usize = 64;

type Sites = BudgetShared<Mutex<BudgetVec<Site>>>;

#[derive(Default)]
pub(super) struct Choices {
    off: Option<Sites>,
    aside: Option<Sites>,
    others: Option<Sites>,
    others_aside: Option<Sites>,
}

pub(super) struct Permit {
    grant: Grant,
    off: Option<Sites>,
    others: Option<Sites>,
}

impl Permit {
    pub(super) fn admit(mut self, url: &Url, reply: &Reply, budget: &Budget) -> Option<Grant> {
        if listed(self.off.as_ref(), url) {
            return None;
        }
        self.grant.other_scripts = url.https && listed(self.others.as_ref(), url);
        script::admit(reply, budget, self.grant)
    }
}

fn listed(list: Option<&Sites>, url: &Url) -> bool {
    list.is_some_and(|sites| {
        sites
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|site| site.holds(url))
    })
}

impl Choices {
    pub(super) fn permit(&self, grant: Grant) -> Option<Permit> {
        let off = self
            .off
            .as_ref()
            .map(|off| off.try_clone())
            .transpose()
            .ok()?;
        let others = self
            .others
            .as_ref()
            .map(|s| s.try_clone())
            .transpose()
            .ok()?;
        Some(Permit { grant, off, others })
    }

    pub(super) fn is_off(&self, url: &Url) -> bool {
        listed(self.off.as_ref(), url)
    }

    pub(super) fn allows_others(&self, url: &Url) -> bool {
        listed(self.others.as_ref(), url)
    }

    pub(super) fn change_mode(&mut self, private: bool) {
        if private {
            self.aside = self.off.take();
            self.others_aside = self.others.take();
        } else {
            self.off = self.aside.take();
            self.others = self.others_aside.take();
        }
    }

    fn toggle(&mut self, url: &Url, budget: &Budget) -> Result<bool, &'static str> {
        Self::toggle_list(&mut self.off, url, budget, true)
    }

    fn toggle_list(
        list: &mut Option<Sites>,
        url: &Url,
        budget: &Budget,
        disabling: bool,
    ) -> Result<bool, &'static str> {
        const MEMORY: &str = "Not enough memory to change site scripts";
        let Some(shared) = list.as_ref() else {
            let mut sites = BudgetVec::new(budget).map_err(|_| MEMORY)?;
            let site = Site::of(url, budget).map_err(|_| MEMORY)?;
            sites.try_push(site).map_err(|_| MEMORY)?;
            *list = Some(BudgetShared::new(budget, Mutex::new(sites)).map_err(|_| MEMORY)?);
            return Ok(true);
        };
        let mut sites = shared.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = sites.iter().position(|site| site.holds(url)) {
            sites.remove(at);
            return Ok(false);
        }
        if disabling && sites.len() >= MAX_OFF {
            return Err("Scripts are off for 64 sites already. Enable one first.");
        }
        let site = Site::of(url, budget).map_err(|_| MEMORY)?;
        sites.try_push(site).map_err(|_| MEMORY)?;
        Ok(true)
    }
}

fn shown(current: &Current) -> Option<&Url> {
    current
        .held
        .as_ref()
        .map(|entry| &entry.url)
        .or(current.doc.url.as_ref())
}

impl App {
    pub(super) fn toggle_other_scripts(&mut self) {
        let Some(url) = self.site_url() else { return };
        if !self.script || !url.https || self.script_sites.is_off(url) {
            return;
        }
        // Borrow just the current page across the change.
        let Some(url) = self.current.doc.url.as_ref() else {
            return;
        };
        let message = match Choices::toggle_list(
            &mut self.script_sites.others,
            url,
            &self.window_budget,
            false,
        ) {
            Ok(true) => "Scripts from other sites allowed here",
            Ok(false) => "Scripts from other sites blocked here except pinned scripts",
            Err(reason) => {
                self.message = Some(Cow::Borrowed(reason));
                return;
            }
        };
        self.reload_site_scripts(Cow::Borrowed(message));
    }

    pub(super) fn toggle_site_scripts(&mut self) {
        if !self.script {
            self.message = Some(Cow::Borrowed("JavaScript disabled by --no-script"));
            return;
        }
        let Some(url) = shown(&self.current) else {
            self.message = Some(Cow::Borrowed("Open a page to change site scripts"));
            return;
        };
        let off = match self.script_sites.toggle(url, &self.window_budget) {
            Ok(off) => off,
            Err(reason) => {
                self.message = Some(Cow::Borrowed(reason));
                return;
            }
        };
        let mode = if off { "off" } else { "allowed" };
        let scheme = if url.https { "https" } else { "http" };
        let host = &url.destination.host;
        let message = status_message(
            &self.window_budget,
            format_args!(
                "JavaScript {mode} for {scheme}://{} (Ctrl+Shift+J)",
                shown::address(host, self.status_room("JavaScript allowed for https://"))
            ),
            "Site script preference changed",
        );

        self.reload_site_scripts(message);
    }

    fn reload_site_scripts(&mut self, message: Cow<'static, str>) {
        self.leave_reader();
        if self.end_loading() {
            self.show_address();
        }
        self.stop_task();
        self.stop_script();
        // A parked page must run through admission again when shown.
        while let Some(url) = shown(&self.current) {
            let taken = self.tabs.parked_mut().find_map(|tab| {
                tab.kept
                    .take_if(|kept| shown(&kept.page).is_some_and(|other| same_site(url, other)))
            });
            let Some(mut kept) = taken else { break };
            if let Some(script) = kept.page.doc.script.as_mut() {
                script.stop(&self.renderer);
            }
            self.let_go_current(kept.page);
        }
        self.message = None;
        self.reload_after_setting_change();
        if self.message.is_none() {
            self.message = Some(message);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_refusal_preserves_every_other_choice() {
        let mut choices = Choices::default();
        let budget = Budget::new(1 << 20).unwrap();
        let url = |n| Url::parse(&format!("https://site{n}.example/")).unwrap();
        assert!(choices
            .toggle(
                &url(0),
                &Budget::with_reservation_limit(1 << 20, 0).unwrap()
            )
            .is_err());
        assert!(!choices.is_off(&url(0)));
        for n in 0..MAX_OFF {
            assert_eq!(choices.toggle(&url(n), &budget), Ok(true));
        }
        assert!(choices.toggle(&url(MAX_OFF), &budget).is_err());
        assert!(!choices.is_off(&url(MAX_OFF)));
        for n in 0..MAX_OFF {
            assert!(choices.is_off(&url(n)));
        }
        assert_eq!(choices.toggle(&url(0), &budget), Ok(false));
        assert_eq!(choices.toggle(&url(MAX_OFF), &budget), Ok(true));
    }
}
