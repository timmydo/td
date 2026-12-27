//! Additional limits for HTTPS resources on a scripted page. All
//! revisions of one page share the same counters and cancellation.
use super::*;
use td_js_web::script::{Resource, Resources};

pub type Access = BudgetShared<Limit>;

pub struct Limit {
    origin: BudgetString,
    resources: BudgetShared<Resources>,
    kind: Resource,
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
        attempts: usize,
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
                attempts: AtomicUsize::new(attempts),
                revisions: AtomicUsize::new(8),
                stopped: AtomicBool::new(false),
                inline,
            },
        )
        .ok()
    }

    pub fn revision(access: &Access) -> Option<Access> {
        if access.stopped() || access.revisions.load(Ordering::Relaxed) == 0 {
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

    #[cfg(test)]
    pub fn left(&self) -> usize {
        self.attempts.load(Ordering::Relaxed)
    }

    pub fn collected(&self) -> bool {
        spend(&self.revisions)
    }

    pub fn take(&self) -> bool {
        !self.stopped() && spend(&self.attempts)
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
        let bound = (&resources, Resource::Image);
        let limit = Limit::new(&url, &page, bound, 2, false).unwrap();
        assert!(limit.admits(&Url::parse("https://other.test/").unwrap(), false));
        assert!(!limit.admits(&Url::parse("http://example.org/").unwrap(), false));
        let first = Limit::revision(&limit).unwrap();
        for _ in 0..12 {
            assert!(Limit::revision(&limit).is_some());
        }
        assert!(first.collected());
        assert!(first.take());
        let next = Limit::revision(&limit).unwrap();
        assert!(next.take());
        assert!(!first.take());
        assert!(!next.take());
        limit.stop();
        assert!(first.stopped());
        assert!(Limit::revision(&limit).is_none());
        assert!(Limit::new(
            &Url::parse("http://example.org").unwrap(),
            &page,
            bound,
            2,
            false
        )
        .is_none());
    }
}
