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
            return (!load.adopting_offer && load.posted.is_none() && !load.source).then_some((
                &load.url,
                load.fragment.as_deref(),
                &load.request,
            ));
        }
        let shown = self
            .reading
            .as_ref()
            .map_or(&self.current, |(page, _)| page);
        if shown.doc.offer_page {
            return None;
        }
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

    fn session_parts(&self, at: usize) -> Option<(u8, [&str; 4])> {
        let tab = self.tabs.get(at)?;
        let (url, fragment, request) = match tab {
            Some(tab) if tab.behind.offer_page() => None,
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
        Some((
            flags,
            [
                url.origin(),
                url.path_and_query(),
                hash,
                fragment.unwrap_or(""),
            ],
        ))
    }

    pub(super) fn session_row<'b>(&self, at: usize, buffer: &'b mut [u8]) -> Option<(u8, &'b str)> {
        let (flags, [origin, path, hash, fragment]) = self.session_parts(at)?;
        let text =
            td_alloc::format_into(buffer, format_args!("{origin}{path}{hash}{fragment}")).ok()?;
        Some((flags, text))
    }

    pub(super) fn checkpoint(&mut self, now: u64) {
        if now.saturating_sub(self.checkpoint_at) < 5000 {
            return;
        }
        self.checkpoint_at = now;
        let failed = !matches!(self.save_tabs(), Ok(true));
        if failed && self.message.as_deref() == Some(ENABLED) {
            self.message = None;
        }
        self.redraw |= self.checkpoint_failed != failed;
        self.checkpoint_failed = failed;
    }

    /// On success, whether all eligible tabs fit in the snapshot.
    pub(super) fn save_tabs(&self) -> Result<bool, Unkept> {
        if self.resume_failed || !self.restores_tabs() {
            return Ok(true);
        }
        let profile = self.profile.as_ref().map_err(|e| *e)?;
        let wide = self.tabs.len() > NARROW_TABS;
        let table = &profile::SESSION;
        let mut selected = td_alloc::BudgetVec::filled(&self.window_budget, self.tabs.len(), None)
            .map_err(|_| Unkept::Memory)?;
        let mut bytes = profile::entry_bytes(table, ON, YES);
        let overhead = profile::entry_bytes(table, if wide { &[0; 3] } else { &[0; 2] }, &[]);
        let mut rows = 1usize;
        let mut largest = 0;
        let mut complete = true;
        // Reserve ordinary addresses first, preserving each tab's actual position.
        for long in [false, true] {
            for (at, slot) in selected.iter_mut().enumerate() {
                let Some((flags, parts)) = self.session_parts(at) else {
                    continue;
                };
                let size = parts.into_iter().map(str::len).sum::<usize>();
                if (size > td_url::MAX_URL) != long {
                    continue;
                }
                let next = bytes.saturating_add(overhead).saturating_add(size);
                if size > crate::address::MAX_URL || rows >= table.rows || next > table.bytes {
                    complete = false;
                    continue;
                }
                *slot = Some(flags);
                rows += 1;
                bytes = next;
                largest = largest.max(size);
            }
        }
        let mut buffer = td_alloc::BudgetVec::filled(&self.window_budget, largest, 0u8)
            .map_err(|_| Unkept::Memory)?;
        let mut write = profile.writing();
        // Only what changed is written, a list of many tabs being long.
        write.retain(&profile::SESSION, |key, _| {
            key == ON
                || place(key).is_some_and(|(at, flags)| {
                    wide == (key.len() == 3) && selected.get(at) == Some(&Some(flags))
                })
        });
        let mut changed = write.usage(&profile::SESSION).0 != write.rows(&profile::SESSION);
        for (at, slot) in selected.iter().enumerate() {
            if slot.is_none() {
                continue;
            }
            let (flags, text) = self.session_row(at, &mut buffer).ok_or(Unkept::TooLarge)?;
            let [high, low] = u16::try_from(at).unwrap_or(u16::MAX).to_be_bytes();
            let (narrow, long) = ([low, flags], [high, low, flags]);
            let key: &[u8] = if wide { &long } else { &narrow };
            if write.get(&profile::SESSION, key) != Some(text.as_bytes()) {
                write.put(&profile::SESSION, key, text.as_bytes());
                changed = true;
            }
        }
        if !changed {
            return Ok(complete);
        }
        let (rows, bytes) = write.usage(&profile::SESSION);
        if rows > profile::SESSION.rows || bytes > profile::SESSION.bytes {
            return Err(Unkept::TooLarge);
        }
        write.owe_rewrite();
        write.commit()?;
        Ok(complete)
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
    if value.len() > crate::address::MAX_URL {
        return None;
    }
    let text = std::str::from_utf8(value).ok()?;
    let (base, fragment) = match text.split_once('#') {
        Some((base, name)) => (base, Some(td_alloc::string_in(budget, name).ok()?)),
        None => (text, None),
    };
    let parsed = crate::address::parse(budget, base).ok()?;
    let (url, retained) = address::Retained::from_held(budget, parsed, fragment.as_ref()).ok()?;
    let context = if flags & CROSS_SITE != 0 {
        Context::CrossSiteNavigation
    } else {
        Context::SameSite
    };
    let entry = Entry {
        retained,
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
