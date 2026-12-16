//! Procfs memory accounting and fixed-buffer rendering.
use crate::allocation::format_into;
use core::fmt;
/// Value of a `Key:  <n> kB` line from /proc/meminfo, in the unit procfs reports
/// (KiB for every field td reads). The prefix match is anchored, so `Cached`
/// does not match `SwapCached`, and the `:` check rejects a longer key that
/// merely starts with `key`.
pub fn meminfo_field(text: &str, key: &str) -> Option<u64> {
    for line in text.lines() {
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        return rest.split_whitespace().next().and_then(|t| t.parse().ok());
    }
    None
}

pub enum Unit {
    Bytes,
    Kib,
    Mib,
    Gib,
    Human,
}

/// Every field is KiB, as procfs reports it.
pub struct Report {
    pub mem_total: u64,
    pub mem_free: u64,
    pub mem_available: u64,
    pub buff_cache: u64,
    pub shared: u64,
    pub swap_total: u64,
    pub swap_free: u64,
}

impl Report {
    pub fn from_meminfo(text: &str) -> Result<Report, &'static str> {
        let get = |k: &str| meminfo_field(text, k);
        let need = |k: &'static str| get(k).ok_or(k);
        let mem_total = need("MemTotal")?;
        let mem_free = need("MemFree")?;
        Ok(Report {
            mem_total,
            mem_free,
            // MemAvailable predates every kernel td ships, but degrade rather
            // than fail: an older kernel should still get a usable `free`.
            mem_available: get("MemAvailable").unwrap_or(mem_free),
            buff_cache: get("Buffers")
                .unwrap_or(0)
                .saturating_add(get("Cached").unwrap_or(0))
                .saturating_add(get("SReclaimable").unwrap_or(0)),
            shared: get("Shmem").unwrap_or(0),
            swap_total: get("SwapTotal").unwrap_or(0),
            swap_free: get("SwapFree").unwrap_or(0),
        })
    }

    /// procps' definition since 3.3.10: used is what is NOT available, which is
    /// not the same as `total - free - buff/cache` — MemAvailable also discounts
    /// the watermark reserve and the part of the cache the kernel cannot actually
    /// reclaim. procps falls back to `total - free` when available exceeds total.
    pub fn used(&self) -> u64 {
        if self.mem_available > self.mem_total {
            return self.mem_total.saturating_sub(self.mem_free);
        }
        self.mem_total.saturating_sub(self.mem_available)
    }

    pub fn swap_used(&self) -> u64 {
        self.swap_total.saturating_sub(self.swap_free)
    }

    pub fn render<'a>(&self, unit: &Unit, out: &'a mut [u8]) -> Result<&'a str, fmt::Error> {
        let s = |n| Scaled(n, unit);
        format_into(out,format_args!("{:7}{:>12}{:>12}{:>12}{:>12}{:>12}{:>12}\n{:7}{:>12}{:>12}{:>12}{:>12}{:>12}{:>12}\n{:7}{:>12}{:>12}{:>12}\n","","total","used","free","shared","buff/cache","available","Mem:",s(self.mem_total),s(self.used()),s(self.mem_free),s(self.shared),s(self.buff_cache),s(self.mem_available),"Swap:",s(self.swap_total),s(self.swap_used()),s(self.swap_free)))
    }
}
struct Scaled<'a>(u64, &'a Unit);
impl fmt::Display for Scaled<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kib = self.0;
        let mut buf = [0; 24];
        let text = match self.1 {
            Unit::Bytes => format_into(&mut buf, format_args!("{}", kib.saturating_mul(1024)))?,
            Unit::Kib => format_into(&mut buf, format_args!("{kib}"))?,
            Unit::Mib => format_into(&mut buf, format_args!("{}", kib / 1024))?,
            Unit::Gib => format_into(&mut buf, format_args!("{}", kib / (1024 * 1024)))?,
            Unit::Human => human(kib, &mut buf)?,
        };
        f.pad(text)
    }
}
/// One decimal place against binary steps, the shape `free -h` prints. procps
/// formats with `%.1f`, which ROUNDS -- truncating shows 1.9Gi where free shows
/// 2.0Gi. u128 because `bytes * 10` overflows u64 near the top of the range.
fn human(kib: u64, buf: &mut [u8]) -> Result<&str, fmt::Error> {
    let bytes = kib.saturating_mul(1024);
    for (div, suffix) in [(1u64 << 30, "Gi"), (1 << 20, "Mi"), (1 << 10, "Ki")] {
        if bytes >= div {
            let (b, d) = (u128::from(bytes), u128::from(div));
            let tenths = (b * 10 + d / 2) / d;
            return format_into(
                buf,
                format_args!("{}.{}{}", tenths / 10, tenths % 10, suffix),
            );
        }
    }
    format_into(buf, format_args!("{bytes}B"))
}

#[cfg(test)]
mod tests {
    // The gate lints only non-test targets, but keep `cargo clippy --tests`
    // clean for local runs too.
    #![allow(clippy::unwrap_used)]
    use super::*;

    const SAMPLE: &str = "MemTotal:       16316816 kB\n\
                          MemFree:          204552 kB\n\
                          MemAvailable:   14003204 kB\n\
                          Buffers:          573452 kB\n\
                          Cached:         12664636 kB\n\
                          SReclaimable:     640380 kB\n\
                          Shmem:             81920 kB\n\
                          SwapTotal:        1048572 kB\n\
                          SwapFree:         1048000 kB\n";

    fn sample() -> Report {
        Report::from_meminfo(SAMPLE).unwrap()
    }

    #[test]
    fn buff_cache_sums_buffers_cached_and_reclaimable() {
        assert_eq!(sample().buff_cache, 573452 + 12664636 + 640380);
    }

    /// procps computes used as `total - available`, NOT `total - free - cache`.
    /// The two differ by the unreclaimable part of the cache plus the watermark
    /// reserve -- here by more than 1.8 GiB, so getting it wrong is visible.
    #[test]
    fn used_is_total_minus_available() {
        let r = sample();
        assert_eq!(r.used(), 16316816 - 14003204);
        assert_ne!(r.used(), 16316816 - 204552 - (573452 + 12664636 + 640380));
        assert_eq!(r.swap_used(), 1048572 - 1048000);
    }

    /// procps' own fallback: when MemAvailable exceeds MemTotal (a kernel bug or
    /// a synthetic /proc), report `total - free` rather than saturating to 0.
    #[test]
    fn used_falls_back_when_available_exceeds_total() {
        let r = Report {
            mem_total: 100,
            mem_free: 90,
            mem_available: 5_000,
            buff_cache: 0,
            shared: 0,
            swap_total: 0,
            swap_free: 9_999,
        };
        assert_eq!(r.used(), 10);
        // Swap still saturates rather than underflow-panicking.
        assert_eq!(r.swap_used(), 0);
    }

    #[test]
    fn missing_memtotal_is_an_error_not_a_zero_row() {
        assert!(Report::from_meminfo("MemFree: 10 kB\n").is_err());
    }

    #[test]
    fn memavailable_falls_back_to_memfree() {
        let r = Report::from_meminfo("MemTotal: 100 kB\nMemFree: 40 kB\n").unwrap();
        assert_eq!(r.mem_available, 40);
    }

    #[test]
    fn scales_convert_from_kib() {
        assert_eq!(Scaled(2048, &Unit::Kib).to_string(), "2048");
        assert_eq!(Scaled(2048, &Unit::Bytes).to_string(), "2097152");
        assert_eq!(Scaled(2048, &Unit::Mib).to_string(), "2");
        assert_eq!(Scaled(4 * 1024 * 1024, &Unit::Gib).to_string(), "4");
        assert_eq!(Scaled(1536, &Unit::Human).to_string(), "1.5Mi");
        assert_eq!(Scaled(512, &Unit::Human).to_string(), "512.0Ki");
        assert_eq!(Scaled(0, &Unit::Human).to_string(), "0B");
    }

    /// `%.1f` rounds; truncating would print 1.9Gi where procps prints 2.0Gi.
    #[test]
    fn human_rounds_like_procps_rather_than_truncating() {
        assert_eq!(
            Scaled(2 * 1024 * 1024 - 1024, &Unit::Human).to_string(),
            "2.0Gi"
        );
        assert_eq!(Scaled(1024 + 512, &Unit::Human).to_string(), "1.5Mi");
        // ...and does not round a value that is genuinely below the step.
        assert_eq!(Scaled(1024 + 100, &Unit::Human).to_string(), "1.1Mi");
        // The top of the u64 range must not overflow the *10 in the rounding.
        assert!(Scaled(u64::MAX, &Unit::Human).to_string().ends_with("Gi"));
    }

    #[test]
    fn render_emits_a_header_and_both_rows() {
        let mut buf = [0; 320];
        let text = sample().render(&Unit::Kib, &mut buf).unwrap();
        assert!(sample().render(&Unit::Human, &mut [0; 8]).is_err());
        assert_eq!(
            text,
            concat!(
                "              total        used        free      shared  buff/cache   available\n",
                "Mem:       16316816     2313612      204552       81920    13878468    14003204\n",
                "Swap:       1048572         572     1048000\n"
            )
        );
    }
}

#[cfg(test)]
mod field_tests {
    use super::*;

    const SAMPLE: &str = "MemTotal:       16316816 kB\n\
                          MemFree:          204552 kB\n\
                          MemAvailable:   14003204 kB\n\
                          Buffers:          573452 kB\n\
                          Cached:         12664636 kB\n\
                          SwapCached:            0 kB\n\
                          SReclaimable:     640380 kB\n\
                          Shmem:             81920 kB\n\
                          SwapTotal:             0 kB\n\
                          SwapFree:              0 kB\n";

    #[test]
    fn reads_each_declared_field() {
        assert_eq!(meminfo_field(SAMPLE, "MemTotal"), Some(16316816));
        assert_eq!(meminfo_field(SAMPLE, "MemAvailable"), Some(14003204));
        assert_eq!(meminfo_field(SAMPLE, "SReclaimable"), Some(640380));
        assert_eq!(meminfo_field(SAMPLE, "SwapFree"), Some(0));
    }

    /// The bug this guards: an unanchored or colon-less match would read
    /// `SwapCached`'s value for `Cached`, silently understating buff/cache.
    #[test]
    fn cached_does_not_match_swapcached() {
        assert_eq!(meminfo_field(SAMPLE, "Cached"), Some(12664636));
    }

    #[test]
    fn absent_or_malformed_keys_are_none() {
        assert_eq!(meminfo_field(SAMPLE, "Nonexistent"), None);
        assert_eq!(meminfo_field("MemTotal: notanumber kB\n", "MemTotal"), None);
        assert_eq!(meminfo_field("MemTotal\n", "MemTotal"), None);
    }
}
