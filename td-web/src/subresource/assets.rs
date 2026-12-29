//! Additional limits for HTTPS resources on a scripted page. All
//! revisions of one page share cancellation and the same picture memory.
use super::*;
use td_js_web::script::{Resource, Resources};

pub type Access = BudgetShared<Limit>;

pub struct Limit {
    origin: BudgetString,
    resources: BudgetShared<Resources>,
    kind: Resource,
    pictures: Mutex<Option<Budget>>,
    // Only fonts spend these counters.
    attempts: AtomicUsize,
    revisions: AtomicUsize,
    stopped: AtomicBool,
    pub inline: bool,
}

fn spend(left: &AtomicUsize) -> bool {
    left.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
        .is_ok()
}

impl Limit {
    pub fn new(
        url: &Url,
        page: &Budget,
        (resources, kind): (&BudgetShared<Resources>, Resource),
        inline: bool,
    ) -> Option<Access> {
        if !url.https {
            return None;
        }
        BudgetShared::new(
            page,
            Self {
                origin: BudgetString::copy(page, url.origin()).ok()?,
                resources: resources.try_clone().ok()?,
                kind,
                pictures: Mutex::new(None),
                attempts: AtomicUsize::new(16),
                revisions: AtomicUsize::new(8),
                stopped: AtomicBool::new(false),
                inline,
            },
        )
        .ok()
    }

    pub fn revision(access: &Access) -> Option<Access> {
        if access.stopped()
            || (access.kind != Resource::Image && access.revisions.load(Ordering::Relaxed) == 0)
        {
            return None;
        }
        access.try_clone().ok()
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub fn origin(&self) -> &str {
        self.origin.as_str()
    }

    /// `url` as the page's policies have it asked.
    pub fn asked(&self, url: Url) -> Url {
        self.resources.upgraded(url)
    }

    /// Whether the page's policies let it ask `url`, as `asked` gives it;
    /// `redirected` when another answer led there.
    pub fn admits(&self, url: &Url, redirected: bool) -> bool {
        url.https && self.resources.admits(self.kind, url, redirected)
    }

    /// Whether what it asks over `http` is asked over `https`.
    pub fn upgrades(&self) -> bool {
        self.resources.upgrades()
    }

    /// Overlapping trees, posted decodes and old layouts spend one
    /// allowance, even after the set of pictures changes.
    pub fn picture_term(&self, page: &Budget, bytes: usize) -> Result<Budget, BudgetError> {
        let mut term = self.pictures.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(term) = term.as_ref() {
            return term.try_clone();
        }
        let made = page.child(bytes)?;
        *term = Some(made.try_clone()?);
        Ok(made)
    }

    pub fn collected(&self) -> bool {
        !self.stopped() && (self.kind == Resource::Image || spend(&self.revisions))
    }

    pub fn take(&self) -> bool {
        !self.stopped() && (self.kind == Resource::Image || spend(&self.attempts))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_complete_collections_count_and_they_never_refill() {
        let page = Budget::new(16 << 10).unwrap();
        let url = Url::parse("https://example.org/").unwrap();
        let resources = Resources::of(&page, &url, std::iter::empty()).unwrap();
        let resources = BudgetShared::new(&page, resources).unwrap();
        let bound = (&resources, Resource::Font);
        let limit = Limit::new(&url, &page, bound, false).unwrap();
        assert!(limit.admits(&Url::parse("https://other.test/").unwrap(), false));
        assert!(!limit.admits(&Url::parse("http://example.org/").unwrap(), false));
        let first = Limit::revision(&limit).unwrap();
        for _ in 0..12 {
            assert!(Limit::revision(&limit).is_some());
        }
        assert!(first.collected());
        assert!(first.take());
        let next = Limit::revision(&limit).unwrap();
        for _ in 0..15 {
            assert!(next.take());
        }
        assert!(!first.take());
        assert!(!next.take());
        limit.stop();
        assert!(first.stopped());
        assert!(Limit::revision(&limit).is_none());
        assert!(Limit::new(
            &Url::parse("http://example.org").unwrap(),
            &page,
            bound,
            false
        )
        .is_none());
    }

    #[test]
    fn script_pictures_accept_later_revisions_until_stopped() {
        let page = Budget::new(16 << 10).unwrap();
        let url = Url::parse("https://example.org/").unwrap();
        let resources = Resources::of(&page, &url, std::iter::empty()).unwrap();
        let resources = BudgetShared::new(&page, resources).unwrap();
        let limit = Limit::new(&url, &page, (&resources, Resource::Image), false).unwrap();
        for _ in 0..65 {
            assert!(limit.take());
        }
        for _ in 0..9 {
            assert!(Limit::revision(&limit).unwrap().collected());
        }
        limit.stop();
        assert!(!limit.take());
        assert!(Limit::revision(&limit).is_none());
    }
}
