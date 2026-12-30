//! The size of an online growth's slices (DESIGN.md §16, "Growth").
//!
//! A slice is written and synced on the writer's thread, so a commit may
//! wait for one whole. What it takes is the sync's latency, which a
//! commit's own sync has too, and the bytes' time, which the size bounds.

/// How long a commit may wait behind a slice's bytes: 1 s. The shortest
/// deadline td's clients give a transaction is td-forge's 5 s (td-mta's
/// is 9 s), and one that passes in the writer's queue drops it. The other
/// 4 s are for what else is before it: a group, a checkpoint, the bytes
/// their syncs write, and a sync's latency.
pub const GROW_WAIT_NS: u64 = 1_000_000_000;

/// What a slice's bytes are sized to take: half of [`GROW_WAIT_NS`], so
/// that a disk twice as slow from one slice to the next still keeps it,
/// and one ten times as slow the forge's deadline.
pub const GROW_AIM_NS: u64 = GROW_WAIT_NS / 2;

/// While a request refused for space waits for the growth, the pause after
/// a slice is this part of the usual one. Without any, the writer would
/// have the sync gate again before an upload that waits for it wakes.
pub const NEEDED_PAUSE: u64 = 8;

/// A growth's first slice, before anything is measured, and its least, is
/// the largest by this: 128 KiB of 8 MiB, which a disk of 256 KiB/s
/// writes in [`GROW_AIM_NS`].
const LEAST_PART: u64 = 64;

/// A slice is at most this many times the last one: a disk may take the
/// first bytes faster than those after them.
const RISE: u64 = 2;

/// How long what the last part took says how fast the disk is: 10 s. After
/// that the parts begin small again, which costs a fast disk six syncs.
const PARTS_KEEP_NS: u64 = 10 * GROW_WAIT_NS;

/// The parts that an upload's and a checkpoint's bytes are synced in
/// (DESIGN.md §7, "Written in parts").
#[derive(Debug)]
pub(crate) struct Parts {
    pace: Pace,
    ended_ns: u64,
}

impl Parts {
    pub fn new(most: u64) -> Self {
        Self {
            pace: Pace::new(most),
            ended_ns: 0,
        }
    }

    /// The largest part to sync at `now`, in blocks.
    pub fn most(&mut self, now: u64) -> u64 {
        if now.saturating_sub(self.ended_ns) > PARTS_KEEP_NS {
            self.pace = Pace::new(self.pace.most);
        }
        self.pace.slice()
    }

    /// A part of `blocks` took `took` ns until `now`. One much smaller
    /// than it might have been says nothing of a larger one.
    pub fn synced(&mut self, blocks: u64, took: u64, now: u64) {
        self.ended_ns = now;
        if blocks >= self.pace.slice() / 2 {
            self.pace.filled(blocks.max(1), took);
        }
    }
}

/// One growth's slices.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pace {
    /// The largest slice, and the next one, in blocks.
    most: u64,
    next: u64,
}

impl Pace {
    /// A growth's start, in slices of at most `most` blocks.
    pub fn new(most: u64) -> Self {
        Self {
            most,
            next: least(most),
        }
    }

    /// The next slice, in blocks.
    pub fn slice(&self) -> u64 {
        self.next
    }

    /// A slice of `blocks` took `took` ns. All of it counts as the bytes',
    /// though a part was the sync's latency or a stall: they took no more,
    /// so what fits by it takes no more than the aim. To tell the parts
    /// from each other by several slices is a guess that a stall misleads.
    pub fn filled(&mut self, blocks: u64, took: u64) {
        self.next = blocks
            .saturating_mul(GROW_AIM_NS)
            .checked_div(took)
            .unwrap_or(u64::MAX)
            .min(blocks.saturating_mul(RISE))
            .min(self.most)
            .max(least(self.most));
    }
}

fn least(most: u64) -> u64 {
    most.div_ceil(LEAST_PART).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOST: u64 = 1024;
    const MS: u64 = 1_000_000;

    /// A block's time in ns at `kb` KB/s.
    fn block_ns(kb: u64) -> u64 {
        8192 * 1_000_000 / kb
    }

    /// `n` slices on a disk of `kb` KB/s whose sync has `latency` ns: the
    /// KB/s filled, each slice waited out as long as it took, at most the
    /// wait.
    fn run(p: &mut Pace, n: u32, kb: u64, latency: u64) -> u64 {
        let (mut blocks, mut ns) = (0, 0);
        for _ in 0..n {
            let slice = p.slice();
            let took = latency + slice * block_ns(kb);
            p.filled(slice, took);
            blocks += slice;
            ns += took + took.min(GROW_WAIT_NS);
        }
        blocks * 8192 * 1_000_000 / ns
    }

    /// The bound DESIGN.md states: no slice's bytes take longer than the
    /// aim, at any speed from 256 KiB/s, with any latency, and with one
    /// stall of any length at any slice.
    #[test]
    fn no_slices_bytes_take_longer_than_the_aim() {
        let speeds = (263..700).step_by(7);
        let speeds = speeds.chain([1_000, 2_000, 8_000, 20_000, 100_000, 1_000_000]);
        // Every tenth of a second to 1.2 s, and more finely where a stall
        // is about as long as the first slices.
        let stalls = (0..1_200)
            .step_by(10)
            .chain([2_000, 5_000, 16_000, 600_000]);
        for kb in speeds {
            for latency in [0, 1, 10, 30, 100, 200, 500, 3_000] {
                for stall in stalls.clone() {
                    for at in 0..12 {
                        let mut p = Pace::new(MOST);
                        for n in 0..16 {
                            let slice = p.slice();
                            let bytes = slice * block_ns(kb);
                            assert!(
                                bytes <= GROW_AIM_NS,
                                "{kb} KB/s, {latency} ms, {stall} ms at {at}: slice {n} takes {bytes}"
                            );
                            let more = if n == at { stall } else { 0 };
                            p.filled(slice, (latency + more) * MS + bytes);
                        }
                    }
                }
            }
        }
    }

    /// Nor if every sync takes another time.
    #[test]
    fn uneven_syncs_keep_the_bound() {
        for kb in (263..700).step_by(7) {
            let mut p = Pace::new(MOST);
            for sync in [100, 170, 0, 480, 40, 120, 60].into_iter().cycle().take(70) {
                let bytes = p.slice() * block_ns(kb);
                assert!(bytes <= GROW_AIM_NS, "{kb} KB/s: {bytes}");
                p.filled(p.slice(), sync * MS + bytes);
            }
        }
    }

    /// The disk is used: at least two fifths of its speed where no latency
    /// takes the time, and the largest slices on a fast disk whose sync
    /// takes up to 0.4 s.
    #[test]
    fn a_disk_is_used() {
        for kb in [270, 500, 1_000, 2_000, 4_000, 8_000, 100_000, 1_000_000] {
            let filled = run(&mut Pace::new(MOST), 40, kb, MS);
            assert!(filled >= (kb * 2 / 5).min(200_000), "{kb} KB/s: {filled}");
        }
        for latency in [1, 10, 30, 100, 200, 400].map(|ms| ms * MS) {
            let mut p = Pace::new(MOST);
            // Near the aim each slice is only a little larger than the last.
            run(&mut p, 40, 100_000, latency);
            assert_eq!(p.slice(), MOST, "{latency}");
        }
    }

    /// Where a sync alone takes the aim, each slice is the least: that is
    /// slow, but it goes on.
    #[test]
    fn a_sync_as_long_as_the_aim_leaves_the_least_slices() {
        let least = Pace::new(MOST).slice();
        assert_eq!(least * 8192, 128 << 10);
        for latency in [500, 3_000, 15_000].map(|ms| ms * MS) {
            let mut p = Pace::new(MOST);
            run(&mut p, 20, 100_000, latency);
            assert_eq!(p.slice(), least, "{latency}");
        }
    }

    /// One stalled sync costs the slices after it, not the growth.
    #[test]
    fn a_stall_is_made_up_within_six_slices() {
        for kb in [2_000, 100_000] {
            let mut p = Pace::new(MOST);
            run(&mut p, 20, kb, MS);
            let before = p.slice();
            p.filled(before, 16_000 * MS);
            assert!(p.slice() < before, "{kb}");
            run(&mut p, 6, kb, MS);
            assert!(p.slice() * 10 >= before * 9, "{kb}: {before} {}", p.slice());
        }
    }

    /// A disk that gets slow holds one slice up, by as many times the aim;
    /// one that gets fast is used.
    #[test]
    fn the_slices_follow_the_disk() {
        let mut p = Pace::new(MOST);
        run(&mut p, 20, 100_000, MS);
        assert_eq!(p.slice(), MOST);
        run(&mut p, 1, 1_000, MS);
        assert!(p.slice() * block_ns(1_000) <= GROW_AIM_NS);
        run(&mut p, 5, 100_000, MS);
        assert_eq!(p.slice(), MOST);
    }

    /// Small largest slices, and a clock that stands still.
    #[test]
    fn a_slice_has_a_block_and_at_most_the_largest() {
        for most in [1, 2, 63, 64, 65] {
            let mut p = Pace::new(most);
            for took in [0, 1, u64::MAX, 0, GROW_AIM_NS, 0, 0, 0, 0] {
                assert!((1..=most).contains(&p.slice()), "{most}: {p:?}");
                p.filled(p.slice(), took);
            }
        }
    }
}
