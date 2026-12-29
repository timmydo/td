//! The scripts of a page that did not run, by reason (DESIGN.md §10,
//! "Scripts not run").
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Mutex, PoisonError};

use td_alloc::{Budget, BudgetString};
use td_js_web::address::Length;
use td_js_web::script::{LeftOut, Loss, Step};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    /// The page's policy holds a rule td-web does not know: none runs.
    Rules,
    /// Another site's.
    Site,
    /// The page's own policy does not allow it.
    Policy,
    Insecure,
    Form,
    /// It did not come, or not as a script; also when no more is known.
    Failed,
    Late,
    Many,
    /// Counted with the blocked requests, so not here.
    Blocked,
}

/// Each reason but `Rules` and `Site`, which need more said, and
/// `Blocked`.
const COUNTED: &[(Reason, &str)] = &[
    (Reason::Policy, "not allowed by the page's own policy"),
    (
        Reason::Insecure,
        "separate files, page or file not over https",
    ),
    (Reason::Form, "with an attribute td-web does not support"),
    (
        Reason::Failed,
        "did not load or run, no script, or over 4 MiB",
    ),
    (Reason::Late, "did not come within 30 seconds"),
    (Reason::Many, "refused script requests"),
];
const REASONS: usize = COUNTED.len() + 3;

/// The hosts named: what fits the 13 rows of the information panel beside
/// its title, an origin of one row, two headings and all of `COUNTED`.
const HOSTS: usize = 3;

#[derive(Default)]
struct Hosts {
    names: [Option<BudgetString>; HOSTS],
    more: bool,
}

/// A script element has not run until it is told to have: a reason told
/// moves one out of those without, and changes no count.
pub struct Scripts {
    /// Whether the elements were counted, and how many there are.
    read: AtomicBool,
    found: AtomicUsize,
    ran: AtomicUsize,
    /// Those whose turn is still to come.
    waiting: AtomicUsize,
    /// The page is shown with what its scripts did.
    begun: AtomicBool,
    memory: AtomicBool,
    overlong: Mutex<Option<crate::address::TooLong>>,
    address_updates: AtomicUsize,
    /// The reasons told.
    counts: [AtomicUsize; REASONS],
    hosts: Mutex<Hosts>,
}

impl Default for Scripts {
    fn default() -> Self {
        Self {
            read: AtomicBool::new(false),
            found: AtomicUsize::new(0),
            ran: AtomicUsize::new(0),
            waiting: AtomicUsize::new(usize::MAX),
            begun: AtomicBool::new(false),
            memory: AtomicBool::new(false),
            overlong: Mutex::new(None),
            address_updates: AtomicUsize::new(0),
            counts: Default::default(),
            hosts: Mutex::default(),
        }
    }
}

impl Scripts {
    pub fn step(&self, step: Step) {
        match step {
            Step::Found(count) => {
                self.read.store(true, SeqCst);
                self.found.store(count, SeqCst);
            }
            Step::Added => {
                self.found.fetch_add(1, SeqCst);
            }
            Step::Ran => {
                self.ran.fetch_add(1, SeqCst);
            }
            Step::Waiting(count) => self.waiting.store(count, SeqCst),
        }
    }

    pub fn is_read(&self) -> bool {
        self.read.load(SeqCst)
    }

    pub fn begin(&self) {
        self.begun.store(true, SeqCst);
    }

    /// None runs any more. Nothing is left of those that ran for a page
    /// that is shown without.
    pub fn end(&self) {
        if !self.begun.load(SeqCst) {
            self.ran.store(0, SeqCst);
        }
        self.waiting.store(0, SeqCst);
    }

    pub fn out_of_memory(&self) -> bool {
        self.memory.load(SeqCst)
    }

    pub fn memory(&self) {
        self.memory.store(true, SeqCst);
    }

    /// Why `count` do not run; `origin` is that of the source.
    pub fn add(&self, why: Reason, count: usize, origin: Option<&str>, budget: &Budget) {
        if let Some(counted) = self.counts.get(why as usize) {
            counted.fetch_add(count, SeqCst);
        }
        let Some(origin) = origin.filter(|_| why == Reason::Site) else {
            return;
        };
        // With its port, if that is what makes it another origin.
        let host = origin.split_once("://").map_or(origin, |(_, host)| host);
        let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
        if hosts
            .names
            .iter()
            .flatten()
            .any(|name| name.as_str() == host)
        {
            return;
        }
        let kept = match hosts.names.iter_mut().find(|name| name.is_none()) {
            Some(free) => {
                *free = BudgetString::copy(budget, host).ok();
                free.is_some()
            }
            None => false,
        };
        hosts.more |= !kept;
    }

    /// How many do not run, by reason. The reasons told never add to
    /// more; those without one fall to a plain one.
    fn shares(&self) -> [usize; REASONS] {
        let read = |count: &AtomicUsize| count.load(SeqCst);
        let mut left = read(&self.found).saturating_sub(read(&self.ran));
        let mut shares = [0; REASONS];
        for (share, told) in shares.iter_mut().zip(&self.counts) {
            *share = read(told).min(left);
            left -= *share;
        }
        let plain = if share(&shares, Reason::Rules) > 0 {
            Reason::Rules
        } else {
            Reason::Failed
        };
        if let Some(share) = shares.get_mut(plain as usize) {
            *share += left.saturating_sub(read(&self.waiting));
        }
        shares
    }

    /// All that do not run, but for the blocked ones.
    pub fn told(&self) -> usize {
        told(&self.shares())
    }

    pub fn long_address(&self, length: impl Into<crate::address::TooLong>) {
        *self.overlong.lock().unwrap_or_else(PoisonError::into_inner) = Some(length.into());
        self.address_updates.fetch_add(1, SeqCst);
    }

    pub fn address_updates(&self) -> usize {
        self.address_updates.load(SeqCst)
    }

    /// What the status row says. Scripts the page itself forbids are no
    /// loss, so only the panel counts them.
    pub fn status(&self) -> Option<impl fmt::Display> {
        let shares = self.shares();
        let rules = share(&shares, Reason::Rules) > 0;
        let site = share(&shares, Reason::Site);
        let all = told(&shares).saturating_sub(share(&shares, Reason::Policy));
        let memory = self.out_of_memory();
        let overlong = *self.overlong.lock().unwrap_or_else(PoisonError::into_inner);
        (memory || rules || all > 0 || overlong.is_some()).then(|| {
            let reason = fmt::from_fn(move |f| {
                if memory {
                    return f.write_str(if all > 0 {
                        "script stopped: out of memory (Ctrl+I)"
                    } else {
                        "script stopped: out of memory"
                    });
                }
                if let Some(crate::address::TooLong {
                    length,
                    limit,
                    partial,
                }) = overlong
                {
                    let (count, unit) = match length {
                        Length::Bytes(n) => (n, "bytes"),
                        Length::Utf16(n) => (n, "UTF-16 units"),
                    };
                    let qualifier = if partial { "at least " } else { "" };
                    write!(
                        f,
                        "address too long ({qualifier}{count} {unit}, limit {limit} bytes)"
                    )?;
                    if !rules && all == 0 {
                        return Ok(());
                    }
                    f.write_str(" · ")?;
                }
                if rules {
                    return f.write_str("no script runs, for a rule of the page's policy (Ctrl+I)");
                }
                let scripts = if all == 1 { "script" } else { "scripts" };
                match site {
                    0 => write!(f, "{all} {scripts} not run (Ctrl+I)"),
                    _ if site == all => {
                        write!(f, "{all} {scripts} from other sites not run (Ctrl+I)")
                    }
                    _ => write!(
                        f,
                        "{all} {scripts} not run, {site} from other sites (Ctrl+I)"
                    ),
                }
            });
            fmt::from_fn(move |f| write!(f, "{reason} · F10 for Open in Firefox"))
        })
    }

    /// The lines of the site information, each given to `line`.
    pub fn each(&self, line: &mut dyn FnMut(fmt::Arguments<'_>)) {
        let shares = self.shares();
        if told(&shares) == 0 {
            return;
        }
        if share(&shares, Reason::Rules) > 0 {
            line(format_args!(
                "No script runs: the page's policy has a rule td-web does not know."
            ));
        } else {
            line(format_args!("Scripts not run:"));
        }
        let site = share(&shares, Reason::Site);
        if site > 0 {
            let hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            let named = hosts.names.iter().any(Option::is_some);
            let end = match (named, hosts.more) {
                (false, _) => "",
                (true, false) => ":",
                (true, true) => ", such as:",
            };
            line(format_args!("{site} from other sites{end}"));
            for name in hosts.names.iter().flatten() {
                line(format_args!("  {}", name.as_str()));
            }
        }
        for &(why, text) in COUNTED {
            let count = share(&shares, why);
            if count > 0 {
                line(format_args!("{count} {text}"));
            }
        }
    }
}

fn share(shares: &[usize; REASONS], why: Reason) -> usize {
    shares.get(why as usize).copied().unwrap_or(0)
}

fn told(shares: &[usize; REASONS]) -> usize {
    let all: usize = shares.iter().sum();
    all.saturating_sub(share(shares, Reason::Blocked))
}

impl From<Loss> for Reason {
    fn from(why: Loss) -> Self {
        match why {
            Loss::Left(why) => why.into(),
            Loss::Memory | Loss::Failed => Self::Failed,
            Loss::Late => Self::Late,
            Loss::Many => Self::Many,
            Loss::Blocked => Self::Blocked,
        }
    }
}

impl From<LeftOut> for Reason {
    fn from(why: LeftOut) -> Self {
        match why {
            LeftOut::Rules => Self::Rules,
            LeftOut::Site => Self::Site,
            LeftOut::Policy => Self::Policy,
            LeftOut::Insecure => Self::Insecure,
            LeftOut::Form => Self::Form,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_url::Url;

    /// A page with `found` script elements, its turn to run them to come.
    fn having(found: usize) -> Scripts {
        let scripts = Scripts::default();
        scripts.step(Step::Found(found));
        scripts
    }

    fn lines(scripts: &Scripts) -> Vec<String> {
        let mut out = Vec::new();
        scripts.each(&mut |line| out.push(line.to_string()));
        out
    }

    #[test]
    fn the_status_names_what_the_page_did_not_itself_forbid() {
        let budget = Budget::new(16 << 10).unwrap();
        let from = Url::parse("https://a.test/x.js").unwrap();
        let status = |all: &[(Reason, usize)]| {
            let scripts = having(9);
            for &(why, count) in all {
                scripts.add(why, count, Some(from.origin()), &budget);
            }
            scripts.status().map(|said| said.to_string())
        };
        assert_eq!(status(&[]), None);
        assert_eq!(status(&[(Reason::Policy, 3)]), None);
        for (all, want) in [
            (
                &[(Reason::Site, 1)][..],
                "1 script from other sites not run (Ctrl+I)",
            ),
            (
                &[(Reason::Site, 3), (Reason::Policy, 1)],
                "3 scripts from other sites not run (Ctrl+I)",
            ),
            (
                &[(Reason::Site, 3), (Reason::Failed, 2)],
                "5 scripts not run, 3 from other sites (Ctrl+I)",
            ),
            (&[(Reason::Late, 1)], "1 script not run (Ctrl+I)"),
            (
                &[(Reason::Rules, 1)],
                "no script runs, for a rule of the page's policy (Ctrl+I)",
            ),
        ] {
            assert_eq!(
                status(all).unwrap(),
                format!("{want} · F10 for Open in Firefox")
            );
        }
    }

    #[test]
    fn whatever_is_not_told_to_have_run_counts_with_a_reason_or_without() {
        let budget = Budget::new(16 << 10).unwrap();
        let scripts = having(4);
        assert_eq!(scripts.told(), 0);
        scripts.step(Step::Ran);
        scripts.step(Step::Waiting(1));
        assert_eq!(scripts.told(), 2);
        // A reason moves one and adds none, told again or not.
        for _ in 0..3 {
            scripts.add(Reason::Many, 1, None, &budget);
        }
        let many = "3 refused script requests";
        assert_eq!(lines(&scripts), ["Scripts not run:", many]);
        scripts.step(Step::Ran);
        assert_eq!(scripts.told(), 2);
        // The page is shown without what they did.
        scripts.end();
        let lines = lines(&scripts);
        assert_eq!(
            lines.get(1).unwrap(),
            "1 did not load or run, no script, or over 4 MiB"
        );
        assert_eq!(scripts.told(), 4);
        scripts.memory();
        assert_eq!(scripts.told(), 4);
        assert!(scripts
            .status()
            .unwrap()
            .to_string()
            .starts_with("script stopped: out of memory"));

        let scripts = having(3);
        scripts.step(Step::Ran);
        scripts.step(Step::Waiting(2));
        scripts.begin();
        assert_eq!(scripts.told(), 0);
        scripts.end();
        assert_eq!(scripts.told(), 2);
    }

    #[test]
    fn a_site_is_named_with_a_port_of_its_own_and_none_known_has_no_colon() {
        let budget = Budget::new(16 << 10).unwrap();
        let scripts = having(99);
        scripts.add(Reason::Site, 1, None, &budget);
        assert_eq!(lines(&scripts), ["Scripts not run:", "1 from other sites"]);
        let url = Url::parse("https://a.test:8443/x.js").unwrap();
        scripts.add(Reason::Site, 1, Some(url.origin()), &budget);
        let named = ["Scripts not run:", "2 from other sites:", "  a.test:8443"];
        assert_eq!(lines(&scripts), named);
    }

    #[test]
    fn the_panel_gives_every_reason_and_each_host_once() {
        let budget = Budget::new(16 << 10).unwrap();
        let scripts = having(99);
        assert!(lines(&scripts).is_empty());
        for host in ["a", "b", "a", "c"] {
            let url = Url::parse(&format!("https://{host}.test/x.js")).unwrap();
            scripts.add(Reason::Site, 1, Some(url.origin()), &budget);
        }
        assert_eq!(
            lines(&scripts),
            [
                "Scripts not run:",
                "4 from other sites:",
                "  a.test",
                "  b.test",
                "  c.test",
            ]
        );
        let url = Url::parse("https://e.test/x.js").unwrap();
        scripts.add(Reason::Site, 1, Some(url.origin()), &budget);
        for &(why, _) in COUNTED {
            scripts.add(why, 2, Some(url.origin()), &budget);
        }
        let all = lines(&scripts);
        // Beside the title and an origin of one row.
        assert_eq!(all.len(), td_ui::chrome::PANEL_ROWS - 2);
        assert_eq!(all.get(1).unwrap(), "5 from other sites, such as:");
        assert_eq!(all.last().unwrap(), "2 refused script requests");
    }
}
