//! Chart units and display bounds for task histories.
use crate::format::Text;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Cpu,
    Memory,
    Network,
    Disk,
    ProcessCpu,
    ProcessRss,
    Swap,
    Core(u32),
}
impl Kind {
    pub fn title(self) -> &'static str {
        match self {
            Self::Cpu => "System CPU",
            Self::Memory => "RAM used / available",
            Self::Network => "Network: current namespace",
            Self::Disk => "Disk read / write",
            Self::ProcessCpu => "Process CPU (one-core basis)",
            Self::ProcessRss => "Process RSS (shared pages counted)",
            Self::Swap => "Swap used",
            Self::Core(_) => "Logical CPU",
        }
    }
}

#[derive(Debug)]
pub struct Scale {
    pub maximum: u64,
    pub maximum_label: Text<128>,
    pub divisor: u64,
    pub unit: &'static str,
    pub decimals: u8,
}

impl Kind {
    pub fn scale(self, peak: u64) -> Scale {
        let kind = self;
        let mut this = Scale {
            maximum: peak.max(1),
            maximum_label: Text::default(),
            divisor: 1,
            unit: "B/s",
            decimals: 0,
        };
        if matches!(kind, Kind::Cpu | Kind::Core(_)) {
            this.maximum = 10000;
        }
        if matches!(kind, Kind::Cpu | Kind::Core(_) | Kind::ProcessCpu) {
            this.unit = "%";
            this.divisor = 100;
            this.decimals = 2;
            this.maximum_label = Text::percent(Some(this.maximum), false);
        } else {
            let memory = matches!(kind, Kind::Memory | Kind::Swap | Kind::ProcessRss);
            let (divisor, unit) = if this.maximum >= 1 << 30 {
                (1u64 << 30, if memory { "GiB" } else { "GiB/s" })
            } else if this.maximum >= 1 << 20 {
                (1 << 20, if memory { "MiB" } else { "MiB/s" })
            } else if this.maximum >= 1 << 10 {
                (1 << 10, if memory { "KiB" } else { "KiB/s" })
            } else {
                (1, if memory { "B" } else { "B/s" })
            };
            this.divisor = divisor;
            this.unit = unit;
            this.decimals = 1;
            if let Some(maximum) = this.maximum.div_ceil(divisor).checked_mul(divisor) {
                this.maximum = maximum;
                this.maximum_label = Text::number(Some(maximum / divisor));
            } else {
                this.divisor = 1;
                this.unit = if memory { "B" } else { "B/s" };
                this.decimals = 0;
                this.maximum_label = Text::number(Some(this.maximum));
            }
        }

        this
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_bytes_never_wrap_and_cpu_bases_are_distinct() {
        let huge = Kind::Network.scale(u64::MAX);
        assert_eq!(
            (huge.maximum, huge.divisor, huge.unit),
            (u64::MAX, 1, "B/s")
        );
        assert_eq!(Kind::Memory.scale(1025).maximum, 2048);
        assert_eq!(Kind::Cpu.scale(20000).maximum, 10000);
        assert_eq!(Kind::ProcessCpu.scale(20000).maximum, 20000);
    }
}
