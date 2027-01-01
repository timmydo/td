//! Made-up health of the emulated NVMe and SATA disks, for what reads it.

pub(super) const PAGE: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Health {
    Sound,
    /// Data was lost: NVMe media errors, and a SMART verdict and count.
    Failing,
    /// An NVMe disk never answers for its log; a SATA disk is sound.
    Silent,
    /// A SATA disk says that it is about to fail and never answers for its
    /// counts; an NVMe disk is sound.
    Stuck,
}

impl Health {
    pub(super) fn parse(text: &str) -> Option<Self> {
        match text {
            "sound" => Some(Self::Sound),
            "failing" => Some(Self::Failing),
            "silent" => Some(Self::Silent),
            "stuck" => Some(Self::Stuck),
            _ => None,
        }
    }

    /// The NVMe SMART / Health Information log: 40 °C, all spare room left,
    /// 3% used and, when failing, 12 media errors.
    pub(super) fn nvme_log(self) -> [u8; PAGE] {
        let mut page = [0; PAGE];
        let (_, body) = page.split_at_mut(1);
        for (to, from) in body.iter_mut().zip([0x39, 0x01, 100, 10, 3]) {
            *to = from;
        }
        if let Some(errors) = page.get_mut(160).filter(|_| self == Self::Failing) {
            *errors = 12;
        }
        page
    }

    /// The SMART data sector: attribute 197, the places that cannot be read,
    /// is 8 when failing.
    pub(super) fn smart(self) -> [u8; PAGE] {
        let mut page = [0; PAGE];
        let pending = if self == Self::Failing { 8 } else { 0 };
        let entry = [16, 0, 197, 0x12, 0, 100, 100, pending];
        for (to, from) in page.iter_mut().zip(entry) {
            *to = from;
        }
        let sum = page.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        if let Some(last) = page.last_mut() {
            *last = sum.wrapping_neg();
        }
        page
    }

    /// The LBA registers of SMART RETURN STATUS, middle and high.
    pub(super) fn verdict(self) -> u64 {
        match self {
            Self::Failing | Self::Stuck => 0x2c_f400,
            Self::Sound | Self::Silent => 0xc2_4f00,
        }
    }
}
