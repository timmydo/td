//! The MC146818 real-time clock behind ports 0x70 and 0x71.
//!
//! Guest time is a reference clock plus an offset the guest's own writes
//! set. The reference is the host's UTC, or with `--rtc-base` a fixed start
//! that advances with the host's monotonic clock. A guest write never
//! changes the host's clock, and it lasts for the life of the VM.
use std::time::Instant;

const SECONDS: u8 = 0x00;
const ALARM_SECONDS: u8 = 0x01;
const MINUTES: u8 = 0x02;
const ALARM_MINUTES: u8 = 0x03;
const HOURS: u8 = 0x04;
const ALARM_HOURS: u8 = 0x05;
const WEEKDAY: u8 = 0x06;
const DAY: u8 = 0x07;
const MONTH: u8 = 0x08;
const YEAR: u8 = 0x09;
const STATUS_A: u8 = 0x0a;
const STATUS_B: u8 = 0x0b;
const STATUS_C: u8 = 0x0c;
const STATUS_D: u8 = 0x0d;
const CENTURY: u8 = 0x32;

/// Register B: updates halted while the guest sets the time.
const SET: u8 = 0x80;
/// Register B: binary rather than packed BCD.
const BINARY: u8 = 0x04;
/// Register B: 24-hour rather than 12-hour with a PM bit.
const HOURS_24: u8 = 0x02;
/// The PM bit of a 12-hour hours register.
const PM: u8 = 0x80;
/// Register D: the battery is good.
const VALID_RAM_AND_TIME: u8 = 0x80;

/// The time registers in the order the latch keeps them.
const TIME: [u8; 8] = [SECONDS, MINUTES, HOURS, WEEKDAY, DAY, MONTH, YEAR, CENTURY];

pub(crate) struct Clock {
    /// Guest time at `Instant`, or `None` for the host's UTC.
    base: Option<(i64, Instant)>,
    /// Seconds the guest's writes moved its time from the reference.
    offset: i64,
    select: u8,
    /// Register A's divider and rate bits; update-in-progress reads zero.
    status_a: u8,
    status_b: u8,
    alarm: [u8; 3],
    /// The time registers' raw bytes while SET halts updates.
    latch: Option<[u8; 8]>,
    /// The time registers written since the latch began, one bit per slot.
    written: u8,
}

impl Clock {
    /// A clock that reads `base` (Unix seconds) now, or the host's UTC.
    pub(crate) fn new(base: Option<i64>) -> Self {
        Self {
            base: base.map(|seconds| (seconds, Instant::now())),
            offset: 0,
            select: 0,
            status_a: 0x26,
            status_b: HOURS_24,
            alarm: [0; 3],
            latch: None,
            written: 0,
        }
    }

    /// The register index port 0x70 last selected; bit 7 masks NMI.
    pub(crate) fn select(&mut self, value: u8) {
        self.select = value & 0x7f;
    }

    pub(crate) fn selected(&self) -> u8 {
        self.select
    }

    fn reference(&self) -> i64 {
        self.reference_at(Instant::now())
    }

    /// The reference at monotonic instant `now`.
    fn reference_at(&self, now: Instant) -> i64 {
        match self.base {
            Some((seconds, at)) => {
                let elapsed = now.saturating_duration_since(at).as_secs();
                seconds.saturating_add(i64::try_from(elapsed).unwrap_or(i64::MAX))
            }
            None => td_civil_std::now_unix(),
        }
    }

    /// The guest's current Unix time.
    pub(crate) fn now(&self) -> i64 {
        self.reference().saturating_add(self.offset)
    }

    /// Port 0x71 read of the selected register.
    pub(crate) fn read(&self) -> u8 {
        let index = self.select;
        if let Some(slot) = TIME.iter().position(|&r| r == index) {
            return match self.latch {
                Some(latch) => latch.get(slot).copied().unwrap_or(0),
                None => self.encode_time(self.now()).get(slot).copied().unwrap_or(0),
            };
        }
        match index {
            ALARM_SECONDS | ALARM_MINUTES | ALARM_HOURS => {
                self.alarm.get(usize::from(index / 2)).copied().unwrap_or(0)
            }
            STATUS_A => self.status_a & 0x7f,
            STATUS_B => self.status_b,
            // No interrupt flags: the clock raises no interrupts.
            STATUS_C => 0,
            STATUS_D => VALID_RAM_AND_TIME,
            _ => 0,
        }
    }

    /// Port 0x71 write to the selected register.
    pub(crate) fn write(&mut self, value: u8) {
        let index = self.select;
        if let Some(slot) = TIME.iter().position(|&r| r == index) {
            match &mut self.latch {
                Some(latch) => {
                    if let Some(byte) = latch.get_mut(slot) {
                        *byte = value;
                    }
                    self.written |= 1 << slot;
                }
                // Without SET a write changes that one field at once.
                None => {
                    let mut latch = self.encode_time(self.now());
                    if let Some(byte) = latch.get_mut(slot) {
                        *byte = value;
                    }
                    self.written = 1 << slot;
                    self.commit(latch);
                }
            }
            return;
        }
        match index {
            ALARM_SECONDS | ALARM_MINUTES | ALARM_HOURS => {
                if let Some(byte) = self.alarm.get_mut(usize::from(index / 2)) {
                    *byte = value;
                }
            }
            STATUS_A => self.status_a = value & 0x7f,
            STATUS_B => {
                let was_set = self.status_b & SET != 0;
                self.status_b = value;
                match (was_set, value & SET != 0) {
                    (false, true) => {
                        self.latch = Some(self.encode_time(self.now()));
                        self.written = 0;
                    }
                    (true, false) => {
                        if let Some(latch) = self.latch.take() {
                            self.commit(latch);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Takes the time the registers hold as the guest's time. Fields that
    /// do not form a valid date leave the time as it was.
    ///
    /// Linux writes the century register only when the FADT names it, and
    /// td-vmm's does not; without it the kernel reads years below 70 as
    /// 20xx and the rest as 19xx. A set that writes the year but not the
    /// century applies that pivot, so the time a guest sets is the time it
    /// reads back in either century.
    fn commit(&mut self, mut latch: [u8; 8]) {
        const YEAR_SLOT: u8 = 1 << 6;
        const CENTURY_SLOT: u8 = 1 << 7;
        if self.written & YEAR_SLOT != 0 && self.written & CENTURY_SLOT == 0 {
            if let Some(year) = latch.get(6).and_then(|&year| self.decode(year)) {
                let century = if year < 70 { 20 } else { 19 };
                if let Some(byte) = latch.get_mut(7) {
                    *byte = self.encode(century);
                }
            }
        }
        if let Some(unix) = self.decode_time(&latch) {
            self.offset = unix.saturating_sub(self.reference());
        }
    }

    fn encode(&self, value: u8) -> u8 {
        if self.status_b & BINARY != 0 {
            value
        } else {
            (value / 10) << 4 | (value % 10)
        }
    }

    fn decode(&self, value: u8) -> Option<u8> {
        if self.status_b & BINARY != 0 {
            return Some(value);
        }
        let (tens, ones) = (value >> 4, value & 0x0f);
        (tens < 10 && ones < 10).then_some(tens * 10 + ones)
    }

    fn encode_time(&self, unix: i64) -> [u8; 8] {
        let date = td_civil::unix_to_civil_utc(unix);
        let hours = if self.status_b & HOURS_24 != 0 {
            self.encode(date.hour)
        } else {
            let twelve = match date.hour % 12 {
                0 => 12,
                hour => hour,
            };
            self.encode(twelve) | if date.hour >= 12 { PM } else { 0 }
        };
        let weekday = (unix.div_euclid(86400) + 4).rem_euclid(7) + 1;
        [
            self.encode(date.second),
            self.encode(date.minute),
            hours,
            self.encode(u8::try_from(weekday).unwrap_or(1)),
            self.encode(date.day),
            self.encode(date.month),
            self.encode(u8::try_from(date.year.rem_euclid(100)).unwrap_or(0)),
            self.encode(u8::try_from(date.year.div_euclid(100).rem_euclid(100)).unwrap_or(0)),
        ]
    }

    /// The Unix time the registers hold; the weekday is not consulted.
    fn decode_time(&self, latch: &[u8; 8]) -> Option<i64> {
        let [second, minute, hours, _, day, month, year, century] = *latch;
        let hour = if self.status_b & HOURS_24 != 0 {
            self.decode(hours)?
        } else {
            let twelve = self.decode(hours & !PM)?;
            if !(1..=12).contains(&twelve) {
                return None;
            }
            twelve % 12 + if hours & PM != 0 { 12 } else { 0 }
        };
        // Every MC146818 time field is 0 through 99, in binary as in BCD.
        let (century, year) = (self.decode(century)?, self.decode(year)?);
        if century > 99 || year > 99 {
            return None;
        }
        let year = i32::from(century) * 100 + i32::from(year);
        let date = td_civil::Civil {
            year,
            month: self.decode(month)?,
            day: self.decode(day)?,
            hour,
            minute: self.decode(minute)?,
            second: self.decode(second)?,
        };
        if !date.is_valid() {
            return None;
        }
        td_civil::civil_to_unix_utc(&date)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// 2026-10-29T23:11:00Z, a Thursday.
    const BASE: i64 = 1_793_315_460;

    fn read(clock: &mut Clock, index: u8) -> u8 {
        clock.select(index);
        clock.read()
    }

    fn write(clock: &mut Clock, index: u8, value: u8) {
        clock.select(index);
        clock.write(value);
    }

    #[test]
    fn the_base_reads_in_packed_bcd_24_hour_and_advances() {
        let mut clock = Clock::new(Some(BASE));
        assert_eq!(read(&mut clock, HOURS), 0x23);
        assert_eq!(read(&mut clock, MINUTES), 0x11);
        assert_eq!(read(&mut clock, DAY), 0x29);
        assert_eq!(read(&mut clock, MONTH), 0x10);
        assert_eq!(read(&mut clock, YEAR), 0x26);
        assert_eq!(read(&mut clock, CENTURY), 0x20);
        assert_eq!(read(&mut clock, WEEKDAY), 0x05);
        assert!((BASE..BASE + 5).contains(&clock.now()));
        assert_eq!(read(&mut clock, STATUS_A), 0x26);
        assert_eq!(read(&mut clock, STATUS_B), HOURS_24);
        assert_eq!(read(&mut clock, STATUS_C), 0);
        assert_eq!(read(&mut clock, STATUS_D), VALID_RAM_AND_TIME);
    }

    #[test]
    fn a_based_clock_advances_with_the_monotonic_clock() {
        // Forward from the clock's own start, at any host uptime.
        let clock = Clock::new(Some(BASE));
        let (_, started) = clock.base.unwrap();
        let later = started + std::time::Duration::from_secs(3600);
        let unix = clock.reference_at(later);
        assert_eq!(unix, BASE + 3600);
        let fields = clock.encode_time(unix);
        assert_eq!(fields[2], 0x00); // hours
        assert_eq!(fields[4], 0x30); // day
    }

    /// rtc-cmos never writes the century without a FADT century field, so
    /// a set across the century boundary takes the kernel's 70 pivot.
    #[test]
    fn a_set_without_the_century_takes_the_kernels_pivot() {
        let mut clock = Clock::new(Some(-1)); // 1969-12-31T23:59:59Z
        write(&mut clock, STATUS_B, SET | HOURS_24);
        write(&mut clock, YEAR, 0x26);
        write(&mut clock, MONTH, 0x10);
        write(&mut clock, DAY, 0x30);
        write(&mut clock, HOURS, 0x07);
        write(&mut clock, MINUTES, 0x00);
        write(&mut clock, SECONDS, 0x00);
        write(&mut clock, STATUS_B, HOURS_24);
        let set = 1_793_343_600;
        assert!((set..set + 5).contains(&clock.now()));
        assert_eq!(read(&mut clock, CENTURY), 0x20);
        // And back to the 1900s: 2000-02-29 would not be 1900-02-29.
        write(&mut clock, STATUS_B, SET | HOURS_24);
        write(&mut clock, YEAR, 0x99);
        write(&mut clock, STATUS_B, HOURS_24);
        assert_eq!(read(&mut clock, CENTURY), 0x19);
    }

    #[test]
    fn a_set_that_leaves_the_year_keeps_the_century() {
        let base = td_civil::civil_to_unix_utc(&td_civil::Civil::new(2080, 1, 1, 0, 0, 0)).unwrap();
        let mut clock = Clock::new(Some(base));
        write(&mut clock, MINUTES, 0x30);
        assert_eq!(read(&mut clock, CENTURY), 0x20);
        assert_eq!(read(&mut clock, YEAR), 0x80);
    }

    #[test]
    fn a_written_century_is_taken() {
        let mut clock = Clock::new(Some(BASE));
        write(&mut clock, STATUS_B, SET | HOURS_24);
        write(&mut clock, YEAR, 0x26);
        write(&mut clock, CENTURY, 0x21);
        write(&mut clock, STATUS_B, HOURS_24);
        assert_eq!(read(&mut clock, CENTURY), 0x21);
        assert_eq!(read(&mut clock, YEAR), 0x26);
    }

    #[test]
    fn binary_years_and_centuries_stop_at_99() {
        let mut clock = Clock::new(Some(BASE));
        write(&mut clock, STATUS_B, SET | BINARY | HOURS_24);
        write(&mut clock, YEAR, 126);
        write(&mut clock, STATUS_B, BINARY | HOURS_24);
        assert!((BASE..BASE + 5).contains(&clock.now()));
        write(&mut clock, STATUS_B, SET | BINARY | HOURS_24);
        write(&mut clock, CENTURY, 100);
        write(&mut clock, STATUS_B, BINARY | HOURS_24);
        assert!((BASE..BASE + 5).contains(&clock.now()));
    }

    #[test]
    fn without_a_base_the_clock_reads_the_host() {
        let clock = Clock::new(None);
        assert!(clock.now().abs_diff(td_civil_std::now_unix()) <= 2);
    }

    /// The kernel's mc146818_set_time: SET, the fields, then SET cleared.
    #[test]
    fn a_set_sequence_moves_the_guest_clock_and_it_stays_moved() {
        let mut clock = Clock::new(Some(BASE));
        write(&mut clock, STATUS_B, SET | HOURS_24);
        // Halted: reads return the latched time while the guest writes.
        for (index, value) in [
            (SECONDS, 0x00),
            (MINUTES, 0x00),
            (HOURS, 0x07),
            (DAY, 0x30),
            (MONTH, 0x10),
            (YEAR, 0x26),
        ] {
            write(&mut clock, index, value);
            assert_eq!(read(&mut clock, index), value);
        }
        write(&mut clock, STATUS_B, HOURS_24);
        let set = 1_793_343_600; // 2026-10-30T07:00:00Z
        assert!((set..set + 5).contains(&clock.now()));
        assert_eq!(read(&mut clock, HOURS), 0x07);
        assert_eq!(read(&mut clock, DAY), 0x30);
        assert_eq!(read(&mut clock, WEEKDAY), 0x06);
    }

    #[test]
    fn binary_mode_reads_and_writes_plain_values() {
        let mut clock = Clock::new(Some(BASE));
        write(&mut clock, STATUS_B, BINARY | HOURS_24);
        assert_eq!(read(&mut clock, HOURS), 23);
        assert_eq!(read(&mut clock, DAY), 29);
        write(&mut clock, STATUS_B, SET | BINARY | HOURS_24);
        write(&mut clock, HOURS, 7);
        write(&mut clock, DAY, 30);
        write(&mut clock, MINUTES, 0);
        write(&mut clock, SECONDS, 0);
        write(&mut clock, STATUS_B, BINARY | HOURS_24);
        let set = 1_793_343_600;
        assert!((set..set + 5).contains(&clock.now()));
    }

    #[test]
    fn twelve_hour_mode_carries_pm_and_writes_back() {
        let mut clock = Clock::new(Some(BASE));
        write(&mut clock, STATUS_B, 0);
        assert_eq!(read(&mut clock, HOURS), PM | 0x11);
        write(&mut clock, STATUS_B, SET);
        write(&mut clock, HOURS, 0x12); // 12 AM is midnight
        write(&mut clock, STATUS_B, 0);
        let midnight = BASE - 23 * 3600;
        assert!((midnight..midnight + 5).contains(&clock.now()));
        write(&mut clock, STATUS_B, SET);
        write(&mut clock, HOURS, PM | 0x12); // 12 PM is noon
        write(&mut clock, STATUS_B, 0);
        let noon = midnight + 12 * 3600;
        assert!((noon..noon + 5).contains(&clock.now()));
        // 0 is no 12-hour hour: the time is left as it was.
        write(&mut clock, STATUS_B, SET);
        write(&mut clock, HOURS, 0x00);
        write(&mut clock, STATUS_B, 0);
        assert!((noon..noon + 5).contains(&clock.now()));
    }

    #[test]
    fn an_impossible_date_or_bad_bcd_leaves_the_time_alone() {
        let mut clock = Clock::new(Some(BASE));
        write(&mut clock, STATUS_B, SET | HOURS_24);
        write(&mut clock, DAY, 0x31);
        write(&mut clock, MONTH, 0x02);
        write(&mut clock, STATUS_B, HOURS_24);
        assert!((BASE..BASE + 5).contains(&clock.now()));
        write(&mut clock, STATUS_B, SET | HOURS_24);
        write(&mut clock, MINUTES, 0x5a);
        write(&mut clock, STATUS_B, HOURS_24);
        assert!((BASE..BASE + 5).contains(&clock.now()));
    }

    #[test]
    fn a_field_written_without_set_changes_at_once() {
        let mut clock = Clock::new(Some(BASE));
        write(&mut clock, HOURS, 0x01);
        assert_eq!(read(&mut clock, HOURS), 0x01);
        let one = BASE - 22 * 3600;
        assert!((one..one + 5).contains(&clock.now()));
    }

    #[test]
    fn alarms_and_status_a_read_back_and_update_never_shows_in_progress() {
        let mut clock = Clock::new(Some(BASE));
        write(&mut clock, ALARM_SECONDS, 0x15);
        write(&mut clock, ALARM_MINUTES, 0x30);
        write(&mut clock, ALARM_HOURS, 0x06);
        assert_eq!(read(&mut clock, ALARM_SECONDS), 0x15);
        assert_eq!(read(&mut clock, ALARM_MINUTES), 0x30);
        assert_eq!(read(&mut clock, ALARM_HOURS), 0x06);
        write(&mut clock, STATUS_A, 0xa6);
        assert_eq!(read(&mut clock, STATUS_A), 0x26);
        write(&mut clock, STATUS_C, 0xff);
        assert_eq!(read(&mut clock, STATUS_C), 0);
        assert_eq!(read(&mut clock, 0x40), 0);
    }

    #[test]
    fn port_0x70_masks_the_nmi_bit() {
        let mut clock = Clock::new(Some(BASE));
        clock.select(0x80 | HOURS);
        assert_eq!(clock.selected(), HOURS);
        assert_eq!(clock.read(), 0x23);
    }
}
