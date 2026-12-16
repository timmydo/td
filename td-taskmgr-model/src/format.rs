//! Fixed-capacity display text; formatting cannot grow model memory.
use core::fmt::{self, Write};
#[derive(Clone, Copy, Debug)]
pub struct Text<const N: usize> {
    bytes: [u8; N],
    length: usize,
}
impl<const N: usize> Default for Text<N> {
    fn default() -> Self {
        Self {
            bytes: [0; N],
            length: 0,
        }
    }
}
impl<const N: usize> Text<N> {
    pub fn new(text: &str) -> Self {
        let mut this = Self::default();
        let _ = this.write_str(text);
        this
    }
    pub fn as_str(&self) -> &str {
        self.bytes
            .get(..self.length)
            .and_then(|b| core::str::from_utf8(b).ok())
            .unwrap_or("")
    }
    pub fn clear(&mut self) {
        self.length = 0;
    }
    pub fn truncated(text: &str) -> Self {
        if text.len() <= N {
            return Self::new(text);
        }
        let mut this = Self::default();
        if N < 3 {
            return this;
        }
        for ch in text.chars() {
            if this.length + ch.len_utf8() > N - 3 {
                break;
            }
            let _ = this.write_char(ch);
        }
        let _ = this.write_str("...");
        this
    }
    pub fn number(value: Option<u64>) -> Self {
        let mut this = Self::default();
        match value {
            Some(v) => {
                let _ = write!(this, "{v}");
            }
            None => {
                let _ = this.write_str("Unavailable");
            }
        }
        this
    }
    pub fn cpu_time(value: Option<u64>) -> Self {
        let mut this = Self::default();
        if let Some(ms) = value {
            let seconds = ms / 1000;
            let _ = write!(
                this,
                "{}:{:02}:{:02}.{:03}",
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60,
                ms % 1000
            );
        } else {
            let _ = this.write_str("Unavailable");
        }
        this
    }
    pub fn percent(value: Option<u64>, partial: bool) -> Self {
        let mut this = Self::default();
        match value {
            Some(v) => {
                let _ = write!(
                    this,
                    "{}.{:02}%{}",
                    v / 100,
                    v % 100,
                    if partial { "*" } else { "" }
                );
            }
            None => {
                let _ = this.write_str("Unavailable");
            }
        }
        this
    }
    pub fn bytes(value: Option<u64>, partial: bool) -> Self {
        let mut this = Self::default();
        if let Some(v) = value {
            let (unit, divisor) = if v >= 1 << 40 {
                ("TiB", 1u64 << 40)
            } else if v >= 1 << 30 {
                ("GiB", 1 << 30)
            } else if v >= 1 << 20 {
                ("MiB", 1 << 20)
            } else if v >= 1 << 10 {
                ("KiB", 1 << 10)
            } else {
                ("B", 1)
            };
            let _ = write!(
                this,
                "{}.{:01} {unit}{}",
                v / divisor,
                u128::from(v % divisor) * 10 / u128::from(divisor),
                if partial { "*" } else { "" }
            );
        } else {
            let _ = this.write_str("Unavailable");
        }
        this
    }
}
impl<const N: usize> Write for Text<N> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self
            .length
            .checked_add(text.len())
            .filter(|end| *end <= N)
            .ok_or(fmt::Error)?;
        self.bytes
            .get_mut(self.length..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.length = end;
        Ok(())
    }
}

use crate::device_data::Sample;
use crate::hierarchy::ProcessKey;
use crate::snapshot::Process;

pub fn device_hint(count: usize, network: bool, sample: &Sample) -> Text<256> {
    let mut hint = Text::<256>::default();
    let _ = write!(
        hint,
        "{} selected. Space toggles.{}",
        count,
        if count > 1 {
            " Sum may count overlapping layers."
        } else {
            " * marks selection."
        }
    );
    let (omitted, unavailable) = if network {
        (sample.omitted_networks, sample.network_unavailable)
    } else {
        (sample.omitted_disks, sample.disk_unavailable)
    };
    if unavailable {
        let _ = hint.write_str(" Observations unavailable.");
    }
    if omitted > 0 {
        let _ = write!(hint, " Omitted: {omitted}.");
    }

    hint
}

pub fn device_details(sample: &Sample, network: bool, focus: usize) -> [Text<256>; 3] {
    let mut details = [Text::<256>::default(); 3];
    if network {
        if let Some(n) = sample.networks.get(focus) {
            if let Some(line) = details.get_mut(0) {
                let _ = write!(
                    line,
                    "{}: received {}",
                    n.name.as_str(),
                    Text::<32>::bytes(Some(n.received), false).as_str()
                );
            }
            if let Some(line) = details.get_mut(1) {
                let _ = write!(
                    line,
                    "Sent {} | ifindex {}",
                    Text::<32>::bytes(Some(n.sent), false).as_str(),
                    Text::<32>::number(n.ifindex.map(u64::from)).as_str()
                );
            }
            if let Some(line) = details.get_mut(2) {
                let _ = write!(
                    line,
                    "{} | {} | namespace-local counters",
                    if n.up { "Up" } else { "Down/unknown" },
                    if n.loopback {
                        "Loopback"
                    } else if n.device_link {
                        "Device link"
                    } else {
                        "Virtual/unknown"
                    }
                );
            }
        }
    } else if let Some(d) = sample.disks.get(focus) {
        if let Some(line) = details.get_mut(0) {
            let _ = write!(
                line,
                "IOPS R {} W {} | busy {}",
                Text::<32>::number(d.read_iops).as_str(),
                Text::<32>::number(d.write_iops).as_str(),
                Text::<32>::percent(d.busy, false).as_str()
            );
        }
        if let Some(line) = details.get_mut(1) {
            let _ = write!(
                line,
                "Totals R {} W {}",
                Text::<32>::bytes(d.read_bytes, false).as_str(),
                Text::<32>::bytes(d.written_bytes, false).as_str()
            );
        }
        if let Some(line) = details.get_mut(2) {
            let _ = write!(
                line,
                "{} {}:{} | {} | busy != saturation",
                d.name.as_str(),
                d.major,
                d.minor,
                match d.whole {
                    Some(true) => "Whole device",
                    Some(false) => "Partition",
                    None => "Topology unknown",
                }
            );
        }
    }

    details
}

pub fn process_summary(process: Option<&Process>) -> Text<256> {
    let mut line = Text::<256>::new("No longer observed in this snapshot");
    if let Some(p) = process {
        line = Text::new("CPU time: ");
        let _ = write!(
            line,
            "{} | CPU {} | RSS {}",
            Text::<32>::cpu_time(p.cpu_time_ms).as_str(),
            Text::<32>::percent(p.cpu, false).as_str(),
            Text::<32>::bytes(p.rss, false).as_str()
        );
    }

    line
}

pub fn history_heading(
    first: usize,
    count: usize,
    detail: Option<(ProcessKey, &str)>,
) -> Text<128> {
    let mut title = Text::<128>::default();
    if let Some((key, name)) = detail {
        let _ = write!(
            title,
            "Details: {} [{}] | PageUp/PageDown: CPU / RSS",
            Text::<60>::truncated(name).as_str(),
            key.pid
        );
    } else {
        let _ = write!(
            title,
            "Resource history   {}/{}   PageUp/PageDown: more | Click plot/legend to inspect",
            first.saturating_add(1),
            count
        );
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detail_uses_the_selected_process_and_marks_missing_metrics() {
        let key = ProcessKey {
            generation: 1,
            pid: 25,
            start_ticks: 20,
        };
        let p = Process {
            key,
            cpu_time_ms: Some(3_661_234),
            cpu: None,
            rss: Some(2048),
            uid: None,
            state: b'R',
        };
        assert_eq!(
            process_summary(Some(&p)).as_str(),
            "CPU time: 1:01:01.234 | CPU Unavailable | RSS 2.0 KiB"
        );
        assert_eq!(
            process_summary(None).as_str(),
            "No longer observed in this snapshot"
        );
        assert!(history_heading(0, 1, Some((key, "abc")))
            .as_str()
            .starts_with("Details: abc [25]"));
        assert!(history_heading(2, 5, None)
            .as_str()
            .starts_with("Resource history   3/5"));
    }
}
