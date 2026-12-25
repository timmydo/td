//! Sample the clipped retry window for one recipient or route.
use super::RetryFloor;
use td_crypto::Entropy;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Error {
    Integrity,
    Capacity,
    Crypto,
}

pub(crate) fn retry_delay(
    entropy: &mut impl Entropy,
    count: u32,
    floor: RetryFloor,
) -> Result<i64, Error> {
    let exponent = count.checked_sub(1).ok_or(Error::Integrity)?.min(4);
    let nominal = (floor
        .millis()
        .checked_mul(1u64 << exponent)
        .ok_or(Error::Capacity)?)
    .min(3_600_000);
    let low = (nominal * 9 / 10).max(floor.millis());
    let high = (nominal * 11 / 10).min(3_600_000);
    let width = high - low + 1;
    let limit = u64::MAX - u64::MAX % width;
    for _ in 0..32 {
        let mut bytes = [0; 8];
        entropy.fill(&mut bytes).map_err(|_| Error::Crypto)?;
        let sample = u64::from_be_bytes(bytes);
        if sample < limit {
            return i64::try_from(low + sample % width).map_err(|_| Error::Capacity);
        }
    }
    Err(Error::Crypto)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    struct Fixed(u64, usize);
    impl Entropy for Fixed {
        fn fill(&mut self, output: &mut [u8]) -> Result<(), td_crypto::Error> {
            output.copy_from_slice(&self.0.to_be_bytes());
            self.1 += 1;
            Ok(())
        }
    }
    #[test]
    fn retry_jitter_clips_before_sampling_and_bounds_rejection() {
        let short = RetryFloor::from_seconds(30).unwrap();
        let shortest = RetryFloor::from_seconds(1).unwrap();
        for (floor, count, low, high) in [
            (RetryFloor::DEFAULT, 1, 300_000, 330_000),
            (RetryFloor::DEFAULT, 2, 540_000, 660_000),
            (RetryFloor::DEFAULT, 5, 3_240_000, 3_600_000),
            (RetryFloor::DEFAULT, u32::MAX, 3_240_000, 3_600_000),
            (short, 1, 30_000, 33_000),
            (short, 2, 54_000, 66_000),
            (short, u32::MAX, 432_000, 528_000),
            (shortest, 1, 1_000, 1_100),
        ] {
            assert_eq!(retry_delay(&mut Fixed(0, 0), count, floor).unwrap(), low);
            assert_eq!(
                retry_delay(&mut Fixed((high - low) as u64, 0), count, floor).unwrap(),
                high
            );
        }
        assert_eq!(
            retry_delay(&mut Fixed(0, 0), 0, RetryFloor::DEFAULT),
            Err(Error::Integrity)
        );
        let mut rejected = Fixed(u64::MAX, 0);
        assert_eq!(
            retry_delay(&mut rejected, 1, RetryFloor::DEFAULT),
            Err(Error::Crypto)
        );
        assert_eq!(rejected.1, 32);
    }
}
