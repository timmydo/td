//! The final document URL fixes the cookie scope. The grant identifies
//! the jar. No script value supplies a host, path or scheme.
use super::{
    now, Budget, BudgetError, BudgetString, Context, Cookies, Note, Scope, Set, Site, Url,
    MAX_HEADER,
};
use std::sync::{MutexGuard, TryLockError};
use std::time::Duration;
use td_js::{Binding, BindingError, Reply, Termination};

// A script sets one cookie. Only the getter needs a whole list.
const MAX_WRITE: usize = td_fetch_client::MAX_LINE - "header cookie: \n".len();

pub struct Document {
    site: Site,
    path: BudgetString,
    buffer: BudgetString,
}

impl Document {
    pub fn new(url: &Url, budget: &Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            site: Site::of(url, budget)?,
            path: BudgetString::copy(budget, super::request_path(url))?,
            buffer: td_alloc::BudgetString::with_capacity(budget, MAX_HEADER)?,
        })
    }

    pub fn access<'a>(&'a mut self, cookies: &'a Cookies) -> Access<'a> {
        Access {
            cookies,
            scope: Scope {
                https: self.site.https(),
                host: self.site.host(),
                path: &self.path,
                script: true,
            },
            buffer: &mut self.buffer,
            dirty: false,
            expired: false,
        }
    }
}

pub struct Access<'a> {
    cookies: &'a Cookies,
    scope: Scope<'a>,
    buffer: &'a mut BudgetString,
    dirty: bool,
    expired: bool,
}

// An HTTP writer may be mirroring profile rows while it holds the jar.
// Check again after acquiring it, before observing or mutating cookies.
fn wait_for_jar(
    cookies: &Cookies,
    check: impl Fn() -> Result<(), Termination>,
) -> Result<Option<MutexGuard<'_, super::Jar>>, Termination> {
    loop {
        match cookies.jar.try_lock() {
            Ok(jar) => {
                check()?;
                return Ok(Some(jar));
            }
            Err(TryLockError::Poisoned(_)) => return Ok(None),
            Err(TryLockError::WouldBlock) => {
                check()?;
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

impl Access<'_> {
    pub fn binding(
        &mut self,
        call: &mut Binding<'_>,
        check: impl Fn() -> Result<(), Termination>,
    ) -> Result<Reply<'_>, BindingError> {
        self.buffer.clear();
        let operation = call.number(1)?;
        if operation == 0.0 {
            if let Some(mut jar) = wait_for_jar(self.cookies, check)? {
                call.charge(WORK);
                let _ = jar.header_for(self.scope, Context::SameSite, now(), self.buffer);
            }
            return Ok(Reply::Text(self.buffer.as_str()));
        }
        if operation != 1.0 {
            return Err(BindingError::Type("Invalid cookie operation"));
        }
        let line = call.text(2)?;
        if line.len() > MAX_WRITE {
            return Ok(Reply::Undefined);
        }
        for c in char::decode_utf16(line.units()) {
            let mut bytes = [0u8; 4];
            let text = c
                .unwrap_or(char::REPLACEMENT_CHARACTER)
                .encode_utf8(&mut bytes);
            if self.buffer.len().saturating_add(text.len()) > MAX_WRITE
                || self.buffer.push_str_within_capacity(text).is_err()
            {
                return Ok(Reply::Undefined);
            }
        }
        if let Some(mut jar) = wait_for_jar(self.cookies, check)? {
            call.charge(WORK);
            let mut changed = false;
            let mut removed = false;
            let at = now();
            let set = jar.store_noting(self.scope, self.buffer, at, &mut |note| {
                if let Note::Gone(cookie) = &note {
                    removed |= cookie.expires.is_some()
                        && !cookie.expired(at)
                        && self
                            .cookies
                            .profile
                            .get()
                            .is_some_and(|p| stored(cookie, p));
                }
                let (Note::Kept(cookie) | Note::Gone(cookie)) = note;
                changed |= cookie.expires.is_some();
            });
            if changed && self.cookies.profile.get().is_some() {
                self.dirty = true;
                self.expired |= removed && matches!(set, Ok(Set::Expired));
            }
        }
        Ok(Reply::Undefined)
    }
}

/// What scanning and ordering a full jar costs, beside the strings: of one
/// that is not, no less, since a page can count what it is charged, and with
/// it other sites' cookies.
const WORK: u32 = 4 * super::MAX_COOKIES as u32;

// Only expiring a previously durable identity asks for log compaction.
fn stored(cookie: &super::Cookie, profile: &crate::profile::Profile) -> bool {
    let mut key = [0u8; super::KEY_MOST];
    let held = super::row_key(cookie, &mut key).is_some_and(|key| {
        profile.scan(&crate::profile::COOKIES, |rows| {
            for (k, _) in rows {
                if k == key {
                    return true;
                }
            }
            false
        })
    });
    key.fill(0);
    core::hint::black_box(&key);
    held
}

impl Drop for Access<'_> {
    fn drop(&mut self) {
        if self.dirty {
            self.cookies
                .keep_lines(self.scope, std::iter::empty(), self.expired, &|| false);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_stopped_script_cannot_start_a_cookie_operation() {
        let cookies = crate::fetch::tests::jar();
        let held = cookies.jar.lock().unwrap();
        assert!(matches!(
            wait_for_jar(&cookies, || Err(Termination::Cancelled)),
            Err(Termination::Cancelled)
        ));
        drop(held);
        assert!(matches!(
            wait_for_jar(&cookies, || Err(Termination::Deadline)),
            Err(Termination::Deadline)
        ));
        assert!(wait_for_jar(&cookies, || Ok(())).unwrap().is_some());
    }
}
