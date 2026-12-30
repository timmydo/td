//! The size of an online growth's slices (DESIGN.md §16, "Growth").
//!
//! A slice is written and synced on the writer's thread, so a commit may
//! wait for one whole. What it takes is the sync's latency, which a
//! commit's own sync has too, and the bytes' time, which the size sets.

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

/// A slice is at most this many times the last one.
const RISE: u64 = 4;

/// How long what the last part took says how fast the disk is: 10 s. After
/// that the parts begin small again, which costs a fast disk three syncs.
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
    /// The last slice of at most half or at least twice the size of the
    /// one after it: its blocks and time. What the times of two slices so
    /// different differ by is the bytes', what they share the sync's; of
    /// two alike it is chance.
    other: Option<(u64, u64)>,
}

impl Pace {
    /// A growth's start, in slices of at most `most` blocks.
    pub fn new(most: u64) -> Self {
        Self {
            most,
            next: most.div_ceil(LEAST_PART).max(1),
            other: None,
        }
    }

    /// The next slice, in blocks.
    pub fn slice(&self) -> u64 {
        self.next
    }

    /// A slice of `blocks` took `took` ns.
    pub fn filled(&mut self, blocks: u64, took: u64) {
        let least = Self::new(self.most).next;
        let by_the_other = match self.other {
            // The smaller took as long: one of them stalled, and which of
            // the two is unknown.
            Some((b, t)) if (b <= blocks / 2 && took <= t) || (b / 2 >= blocks && t <= took) => {
                blocks.saturating_mul(2)
            }
            Some((b, t)) if b <= blocks / 2 => fit(blocks - b, took - t),
            Some((b, t)) if b / 2 >= blocks => fit(b - blocks, t - took),
            // Nothing to compare with, nor a smaller slice to try.
            _ if blocks <= least => blocks.saturating_mul(2),
            _ => 0,
        };
        // At least what fits if all of the time was the bytes'.
        self.next = fit(blocks, took)
            .max(by_the_other)
            .min(blocks.saturating_mul(RISE))
            .min(self.most)
            .max(least);
        if self.next >= blocks.saturating_mul(2) || self.next <= blocks / 2 {
            self.other = Some((blocks, took));
        }
    }
}

/// The blocks that take [`GROW_AIM_NS`] if `blocks` take `ns`.
fn fit(blocks: u64, ns: u64) -> u64 {
    blocks
        .saturating_mul(GROW_AIM_NS)
        .checked_div(ns)
        .unwrap_or(u64::MAX)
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

    /// `n` slices on a disk of `kb` KB/s whose sync has `latency` ns:
    /// the longest slice, and the KB/s filled, each slice waited out as
    /// long as it took, at most the wait.
    fn run(p: &mut Pace, n: u32, kb: u64, latency: u64) -> (u64, u64) {
        let (mut longest, mut blocks, mut ns) = (0, 0, 0);
        for _ in 0..n {
            let slice = p.slice();
            let took = latency + slice * block_ns(kb);
            p.filled(slice, took);
            longest = longest.max(took);
            blocks += slice;
            ns += took + took.min(GROW_WAIT_NS);
        }
        (longest, blocks * 8192 * 1_000_000 / ns)
    }

    /// The bytes' wait is bounded from the first slice on, at any speed
    /// and latency, and the disk is used: at least two fifths of its speed
    /// where no latency takes the time.
    #[test]
    fn no_slice_takes_longer_than_the_wait() {
        for kb in [270, 500, 1_000, 2_000, 4_000, 8_000, 100_000, 1_000_000] {
            let mut p = Pace::new(MOST);
            let (longest, filled) = run(&mut p, 40, kb, MS);
            assert!(longest <= GROW_WAIT_NS, "{kb} KB/s: {longest}");
            assert!(filled >= (kb * 2 / 5).min(200_000), "{kb} KB/s: {filled}");
        }
    }

    /// A disk whose every sync takes seconds is not one that writes
    /// slowly: the slices grow to the largest, and only their bytes' time
    /// is bounded.
    #[test]
    fn a_syncs_latency_does_not_shrink_the_slices() {
        for latency in [200, 400, 700, 3_000, 15_000].map(|ms| ms * MS) {
            let mut p = Pace::new(MOST);
            let first: u64 = (0..5)
                .map(|_| {
                    let slice = p.slice();
                    p.filled(slice, latency + slice * block_ns(100_000));
                    slice
                })
                .sum();
            assert!(first >= MOST, "{latency}: {first}");
            for kb in [2_000, 20_000] {
                let mut p = Pace::new(MOST);
                let (longest, _) = run(&mut p, 40, kb, latency);
                assert!(
                    longest <= latency + GROW_WAIT_NS,
                    "{latency} {kb}: {longest}"
                );
            }
        }
    }

    /// Two slices nearly alike say nothing of the bytes' time: a sync a
    /// little quicker or slower than the last is not taken for a fast
    /// disk, at any speed the bound covers.
    #[test]
    fn an_uneven_sync_is_not_taken_for_speed() {
        for kb in (270..600).step_by(10) {
            let mut p = Pace::new(MOST);
            for sync in [100, 170, 40, 120, 60].into_iter().cycle().take(60) {
                let slice = p.slice();
                let bytes = slice * block_ns(kb);
                assert!(bytes <= GROW_WAIT_NS, "{kb} KB/s: {bytes}");
                p.filled(slice, sync * MS + bytes);
            }
        }
    }

    /// One stalled sync costs the slices after it, not the growth.
    #[test]
    fn a_stall_is_made_up_within_four_slices() {
        for kb in [2_000, 100_000] {
            let mut p = Pace::new(MOST);
            run(&mut p, 20, kb, MS);
            let before = p.slice();
            p.filled(before, 16_000 * MS);
            assert!(p.slice() < before, "{kb}");
            run(&mut p, 4, kb, MS);
            assert!(p.slice() * 10 >= before * 9, "{kb}: {before} {}", p.slice());
        }
    }

    /// A sync that stalls, the first or a later one, makes no later slice
    /// take more than twice the wait, at any speed the bound covers.
    #[test]
    fn a_stall_is_not_taken_for_a_syncs_latency() {
        for kb in (270..600).step_by(10) {
            for at in 0..8 {
                for stall in [1_000, 2_000, 5_000, 16_000] {
                    let mut p = Pace::new(MOST);
                    for n in 0..20 {
                        let slice = p.slice();
                        let bytes = slice * block_ns(kb);
                        assert!(
                            bytes <= 2 * GROW_WAIT_NS,
                            "{kb} KB/s, {stall} at {at}: slice {n} takes {bytes}"
                        );
                        let stalled = if n == at { stall } else { 1 };
                        p.filled(slice, stalled * MS + bytes);
                    }
                }
            }
        }
    }

    /// A disk that gets slow holds one slice up; one that gets fast is
    /// used.
    #[test]
    fn the_slices_follow_the_disk() {
        let mut p = Pace::new(MOST);
        run(&mut p, 20, 100_000, MS);
        assert_eq!(p.slice(), MOST);
        run(&mut p, 1, 1_000, MS);
        let (longest, _) = run(&mut p, 20, 1_000, MS);
        assert!(longest <= GROW_WAIT_NS, "{longest}");
        run(&mut p, 4, 100_000, MS);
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
