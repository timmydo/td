//! One compute indirect buffer per nonempty scene. The caller supplies
//! the resident program slots and submits only the returned prefix.
use crate::scene::Step;
use crate::COMPUTE_PREAMBLE;

// MEC EVENT_WRITE(CS_PARTIAL_FLUSH, index 4, offload) drains older
// waves. ACQUIRE_MEM then invalidates vector L0 and L1 across all
// addresses. All dispatches share the same L2 and use global memory.
const BARRIER: &[u32] = &[
    0xc000_4600,
    0x8000_0407,
    0xc006_5800,
    0,
    u32::MAX,
    0x00ff_ffff,
    0,
    0,
    10,
    0x300,
];
const BLOCK: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Incomplete,
    Capacity,
}

fn commands(step: &Step) -> Result<&[u32], Error> {
    match step {
        Step::Fill(job) => Ok(&job.commands),
        Step::Copy(job) | Step::Over(job) => Ok(&job.commands),
        Step::Glyphs(job) => Ok(&job.commands),
        Step::Unused => Err(Error::Incomplete),
    }
}

fn padded_len(len: usize) -> Result<usize, Error> {
    len.checked_add(2)
        .and_then(|n| n.checked_next_multiple_of(BLOCK))
        .filter(|&n| n < (1 << 20)) // MEC INDIRECT_BUFFER.IB_SIZE in dwords
        .ok_or(Error::Capacity)
}

/// Encode ordered dispatches. Reserve a type-3 NOP with
/// at least one payload word. Empty damage never submits an IB.
pub fn encode<'a>(steps: &[Step], storage: &'a mut [u32]) -> Result<&'a [u32], Error> {
    if steps.is_empty() {
        return Ok(&[]);
    }
    let mut len = COMPUTE_PREAMBLE.len();
    for (i, step) in steps.iter().enumerate() {
        let words = commands(step)?.len();
        len = len
            .checked_add(words + if i == 0 { 0 } else { BARRIER.len() })
            .ok_or(Error::Capacity)?;
    }
    let padded = padded_len(len)?;
    let ib = storage.get_mut(..padded).ok_or(Error::Capacity)?;
    let mut out = ib.iter_mut();
    for (i, step) in steps.iter().enumerate() {
        let before = if i == 0 { COMPUTE_PREAMBLE } else { BARRIER };
        for &word in before.iter().chain(commands(step)?) {
            *out.next().ok_or(Error::Capacity)? = word;
        }
    }
    let count = out.len().checked_sub(2).ok_or(Error::Capacity)?;
    *out.next().ok_or(Error::Capacity)? = 0xc000_1000 | (count as u32) << 16;
    out.into_slice().fill(0);
    Ok(ib)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use crate::{Blit, Chip, Target};

    #[test]
    fn padding_must_fit_the_hardware_length() {
        assert_eq!(padded_len(0xfffc0 - 2), Ok(0xfffc0));
        assert_eq!(padded_len(0xfffc0 - 1), Err(Error::Capacity));
        assert_eq!(padded_len(usize::MAX), Err(Error::Capacity));
    }

    #[test]
    fn one_preamble_and_an_ordering_point_between_each_pair() {
        for chip in [Chip::Gfx1103, Chip::Gfx1151] {
            let dst = Target {
                base: 4096,
                bytes: 4096,
                pitch: 260,
                width: 65,
                height: 3,
            };
            let src = Target { base: 8192, ..dst };
            let steps = [
                Step::Fill(chip.fill(256, dst, [1, 2, 3]).unwrap()),
                Step::Copy(chip.blit(512, src, dst, Blit::Copy).unwrap()),
                Step::Over(chip.blit(768, src, dst, Blit::Over).unwrap()),
            ];
            let mut buf = [u32::MAX; 256];
            assert_eq!(encode(&steps, &mut buf[..191]), Err(Error::Capacity));
            assert!(buf.iter().all(|&w| w == u32::MAX));
            let ib = encode(&steps, &mut buf).unwrap();
            assert_eq!(ib.len(), 192);
            assert_eq!(&ib[..21], COMPUTE_PREAMBLE);
            for (step, range) in steps.iter().zip([21..49, 59..89, 99..129]) {
                assert_eq!(&ib[range], commands(step).unwrap());
            }
            for index in [49, 89] {
                assert_eq!(
                    &ib[index..index + 10],
                    &[
                        0xc0004600, 0x80000407, 0xc0065800, 0, 0xffffffff, 0xffffff, 0, 0, 10,
                        0x300
                    ]
                );
            }
            assert_eq!(ib[129], 0xc03d1000);
            assert!(ib[130..].iter().all(|&w| w == 0));
            assert_eq!(buf[192], u32::MAX);
            let one = encode(&steps[..1], &mut buf).unwrap();
            assert_eq!(one.len(), 64);
            assert_eq!(one[49], 0xc00d1000);
            assert!(one[50..].iter().all(|&w| w == 0));
            let [fill, copy, _] = steps;
            let wrap = [
                fill,
                copy,
                Step::Fill(chip.fill(256, dst, [4, 5, 6]).unwrap()),
            ];
            let padded = encode(&wrap, &mut buf).unwrap();
            assert_eq!(padded.len(), 192);
            assert_eq!(padded[127], 0xc03f1000);
            assert!(padded[128..].iter().all(|&w| w == 0));
            let before = buf;
            let [fill, ..] = wrap;
            assert_eq!(
                encode(&[fill, Step::Unused], &mut buf),
                Err(Error::Incomplete)
            );
            assert_eq!(before, buf);
            assert_eq!(encode(&[Step::Unused], &mut buf), Err(Error::Incomplete));
            assert!(encode(&[], &mut []).unwrap().is_empty());
        }
    }
}
