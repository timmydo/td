//! Latency samples and counters, reported as p50, p99 and max.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Default)]
pub struct Stats {
    samples: Mutex<BTreeMap<&'static str, Vec<u64>>>,
    counts: Mutex<BTreeMap<&'static str, u64>>,
}

/// A distribution's summary, in nanoseconds.
#[derive(Clone, Copy, Debug, Default)]
pub struct Summary {
    pub n: usize,
    pub p50: u64,
    pub p99: u64,
    pub max: u64,
}

pub fn summarize(v: &mut [u64]) -> Summary {
    if v.is_empty() {
        return Summary::default();
    }
    v.sort_unstable();
    let at = |q: f64| v[((v.len() as f64 * q).ceil() as usize).clamp(1, v.len()) - 1];
    Summary {
        n: v.len(),
        p50: at(0.5),
        p99: at(0.99),
        max: v[v.len() - 1],
    }
}

/// A duration in nanoseconds, shown at a readable unit.
pub fn show(ns: u64) -> String {
    if ns >= 10_000_000_000 {
        format!("{:.1} s", ns as f64 / 1e9)
    } else if ns >= 1_000_000 {
        format!("{:.2} ms", ns as f64 / 1e6)
    } else {
        format!("{:.1} us", ns as f64 / 1e3)
    }
}

pub fn line(name: &str, s: &Summary) -> String {
    format!(
        "{name:<34} n={:<7} p50 {:<10} p99 {:<10} max {}",
        s.n,
        show(s.p50),
        show(s.p99),
        show(s.max)
    )
}

impl Stats {
    pub fn time(&self, what: &'static str, d: Duration) {
        let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        if let Ok(mut m) = self.samples.lock() {
            m.entry(what).or_default().push(ns);
        }
    }

    pub fn count(&self, what: &'static str) {
        self.add(what, 1);
    }

    pub fn add(&self, what: &'static str, n: u64) {
        if let Ok(mut m) = self.counts.lock() {
            *m.entry(what).or_default() += n;
        }
    }

    /// One observation of all the deployment counters, without sorting.
    pub fn sample_counts<const N: usize>(&self, names: [&str; N]) -> [usize; N] {
        let samples = self.samples.lock().unwrap();
        names.map(|name| samples.get(name).map_or(0, Vec::len))
    }

    pub fn summary(&self, what: &str) -> Summary {
        let mut v = self
            .samples
            .lock()
            .map(|m| m.get(what).cloned().unwrap_or_default())
            .unwrap_or_default();
        summarize(&mut v)
    }

    /// Every distribution and counter, one line each.
    pub fn report(&self, prefix: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(m) = self.samples.lock() {
            for (k, v) in m.iter() {
                let mut v = v.clone();
                out.push(format!("{prefix}{}", line(k, &summarize(&mut v))));
            }
        }
        if let Ok(m) = self.counts.lock() {
            for (k, v) in m.iter() {
                out.push(format!("{prefix}{k:<34} {v}"));
            }
        }
        out
    }
}
