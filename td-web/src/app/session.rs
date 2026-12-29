//! The per-profile, opt-in session. Only GET addresses, their first-hop
//! cookie context and tab positions cross a restart.
use super::*;

const ON: &[u8] = b"on";
const YES: &[u8] = b"1";
const ENABLED: &str = "open pages will be saved periodically and restored on launch";
const PIN: u8 = 1;
const ACTIVE: u8 = 2;
const CROSS_SITE: u8 = 4;
const PUBLIC: u8 = 8;

/// The tabs saved under a key of two bytes, the place in one. A td-web
/// that holds no more reads no other, and restores nothing of a longer
/// list but leaves it.
const NARROW_TABS: usize = 32;

/// A saved tab's place and flags: a byte of place, or two in a longer list.
fn place(key: &[u8]) -> Option<(usize, u8)> {
    match *key {
        [at, flags] => Some((usize::from(at), flags)),
        [high, low, flags] => Some((usize::from(u16::from_be_bytes([high, low])), flags)),
        _ => None,
    }
}

fn entry_to_save(entry: &Entry) -> Option<(&Url, Option<&str>, &fetch::Resent)> {
    if entry.posted.is_some() || entry.source {
        return None;
    }
    Some((
        &entry.url,
        entry.fragment.as_deref(),
        entry.resume.as_ref()?,
    ))
}

impl App {
    pub(super) fn restores_tabs(&self) -> bool {
        !self.private
            && self.profile.as_ref().is_ok_and(|profile| {
                profile.scan(&profile::SESSION, |rows| {
                    for (key, value) in rows {
                        if key == ON {
                            return value == YES;
                        }
                    }
                    false
                })
            })
    }

    pub(super) fn toggle_restore(&mut self) {
        let Ok(profile) = &self.profile else { return };
        if self.private {
            return;
        }
        let mut write = profile.writing();
        let disable = write.get(&profile::SESSION, ON) == Some(YES);
        write.clear(&profile::SESSION);
        let message = if disable {
            let result = write.commit_and_rewrite();
            if result != Forgetting::Refused {
                self.checkpoint_failed = false;
            }
            match result {
                Forgetting::Done => "tab restoration off, saved tabs forgotten",
                Forgetting::Owed | Forgetting::Later => {
                    "tab restoration off, profile rewrite pending"
                }
                Forgetting::Refused => "could not turn off tab restoration",
            }
        } else {
            self.resume_failed = false;
            write.put(&profile::SESSION, ON, YES);
            match write.commit() {
                Ok(()) => ENABLED,
                Err(_) => "could not turn on tab restoration",
            }
        };
        self.message = Some(Cow::Borrowed(message));
    }

    fn active_to_save(&self) -> Option<(&Url, Option<&str>, &fetch::Resent)> {
        if let Some(load) = self
            .loading
            .as_ref()
            .filter(|l| matches!(l.motion, Motion::New | Motion::Replace) || l.restores)
        {
            return (load.posted.is_none() && !load.source).then_some((
                &load.url,
                load.fragment.as_deref(),
                &load.request,
            ));
        }
        let shown = self
            .reading
            .as_ref()
            .map_or(&self.current, |(page, _)| page);
        if let Some(entry) = &shown.held {
            return entry_to_save(entry);
        }
        if shown.posted.is_some() || shown.doc.source {
            return None;
        }
        Some((
            shown.visible_url()?,
            shown.fragment.as_deref(),
            shown.doc.resume.as_ref()?,
        ))
    }

    /// What tab `at` is saved as, its text written in `buffer`: none for
    /// one with no address to save.
    pub(super) fn session_row<'b>(
        &self,
        at: usize,
        buffer: &'b mut [u8; td_url::MAX_URL],
    ) -> Option<(u8, &'b str)> {
        let tab = self.tabs.get(at)?;
        let (url, fragment, request) = match tab {
            Some(tab) => tab.here.as_ref().and_then(entry_to_save),
            None => self.active_to_save(),
        }?;
        // The session format cannot carry the rules of a form's page.
        if request.forms.is_some() {
            return None;
        }
        let mut flags = if self.tabs.pinned(at) { PIN } else { 0 };
        if tab.is_none() {
            flags |= ACTIVE;
        }
        if request.public {
            flags |= PUBLIC;
        }
        match request.context {
            Context::SameSite => {}
            Context::CrossSiteNavigation => flags |= CROSS_SITE,
            Context::CrossSitePost => return None,
        }
        let hash = if fragment.is_some() { "#" } else { "" };
        let text = td_alloc::format_into(
            buffer,
            format_args!(
                "{}{}{}{}",
                url.origin(),
                url.path_and_query(),
                hash,
                fragment.unwrap_or("")
            ),
        )
        .ok()?;
        Some((flags, text))
    }

    /// Whether the saved row `key` is a tab's as it is now, but for its
    /// address.
    fn session_holds(&self, key: &[u8], wide: bool) -> bool {
        let mut buffer = [0; td_url::MAX_URL];
        place(key).is_some_and(|(at, flags)| {
            wide == (key.len() == 3)
                && self
                    .session_row(at, &mut buffer)
                    .is_some_and(|(now, _)| now == flags)
        })
    }

    pub(super) fn checkpoint(&mut self, now: u64) {
        if now.saturating_sub(self.checkpoint_at) < 5000 {
            return;
        }
        self.checkpoint_at = now;
        let failed = self.save_tabs().is_err();
        if failed && self.message.as_deref() == Some(ENABLED) {
            self.message = None;
        }
        self.redraw |= self.checkpoint_failed != failed;
        self.checkpoint_failed = failed;
    }

    pub(super) fn save_tabs(&self) -> Result<(), Unkept> {
        if self.resume_failed || !self.restores_tabs() {
            return Ok(());
        }
        let profile = self.profile.as_ref().map_err(|e| *e)?;
        let wide = self.tabs.len() > NARROW_TABS;
        let mut write = profile.writing();
        // Only what changed is written, a list of many tabs being long.
        write.retain(&profile::SESSION, |key, _| {
            key == ON || self.session_holds(key, wide)
        });
        let mut buffer = [0; td_url::MAX_URL];
        let mut changed = write.usage(&profile::SESSION).0 != write.rows(&profile::SESSION);
        for at in 0..self.tabs.len() {
            let Some((flags, text)) = self.session_row(at, &mut buffer) else {
                continue;
            };
            let [high, low] = u16::try_from(at).unwrap_or(u16::MAX).to_be_bytes();
            let (narrow, long) = ([low, flags], [high, low, flags]);
            let key: &[u8] = if wide { &long } else { &narrow };
            if write.get(&profile::SESSION, key) != Some(text.as_bytes()) {
                write.put(&profile::SESSION, key, text.as_bytes());
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        let (rows, bytes) = write.usage(&profile::SESSION);
        if rows > profile::SESSION.rows || bytes > profile::SESSION.bytes {
            return Err(Unkept::TooLarge);
        }
        write.owe_rewrite();
        write.commit()
    }

    pub(super) fn launch(&mut self, start: Option<&str>) {
        let target = start.map(|s| crate::address::address(&self.window_budget, s));
        self.resume_tabs(
            matches!(target.as_ref(),Some(Ok(to)) if matches!(**to,Reference::Fetch { .. })),
        );
        match target {
            Some(Ok(reference)) => self.follow_address(reference, Chooser::Person),
            Some(Err(why)) => self.address_refused(why),
            None => {}
        }
    }

    pub(super) fn resume_tabs(&mut self, explicit: bool) {
        if !self.restores_tabs() {
            return;
        }
        let Ok(profile) = &self.profile else { return };
        let budget = &self.window_budget;
        let saved = profile.scan(&profile::SESSION, |rows| {
            let mut previous = None;
            let items = rows.filter(|(key, _)| *key != ON).map(|(key, value)| {
                let (at, flags) = place(key)?;
                if at >= MAX_TABS
                    || previous.is_some_and(|last| last >= at)
                    || flags & !(PIN | ACTIVE | CROSS_SITE | PUBLIC) != 0
                {
                    return None;
                }
                previous = Some(at);
                let parked = restored(budget, value, flags)?;
                Some((parked, flags & PIN != 0, !explicit && flags & ACTIVE != 0))
            });
            Tabs::from_session(budget, items)
        });
        let Some((tabs, shown)) = saved else {
            self.resume_failed = true;
            self.message = Some(Cow::Borrowed(
                "could not restore tabs, keeping the old list",
            ));
            return;
        };
        self.resume_failed = false;
        self.tabs = tabs;
        if let Some(shown) = shown {
            self.unpark(shown);
        }
    }
}

fn restored(budget: &Budget, value: &[u8], flags: u8) -> Option<Parked> {
    if value.len() > td_url::MAX_URL {
        return None;
    }
    let text = std::str::from_utf8(value).ok()?;
    let (base, fragment) = match text.split_once('#') {
        Some((base, name)) => (base, Some(td_alloc::string_in(budget, name).ok()?)),
        None => (text, None),
    };
    let url = Url::parse(base).ok()?;
    let context = if flags & CROSS_SITE != 0 {
        Context::CrossSiteNavigation
    } else {
        Context::SameSite
    };
    let entry = Entry {
        retained: address::Retained::default(),
        url,
        fragment,
        top: None,
        boxes: None,
        posted: None,
        encoding: None,
        context,
        resume: Some(fetch::Resent {
            forms: None,
            context,
            public: flags & PUBLIC != 0,
            tainted: false,
        }),
        source: false,
    };
    Parked::from_entry(budget, entry)
}
