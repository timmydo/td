//! Git delta programs: runs copied from a base and literal inserts, as
//! gitformat-pack describes them. The encoder indexes the base at
//! 16-byte block boundaries and finds matches at every target offset,
//! as Git's diff-delta does, extending each match both ways.
use super::*;

const BLOCK: usize = 16;
// An instruction carries a copy's size in three bytes and an insert's in
// seven bits.
const MAX_COPY: usize = 0xff_ffff;
const MAX_INSERT: usize = 127;
// Base blocks tried for each target offset, latest first.
const CANDIDATES: usize = 64;

fn varint(admission: &impl Reservations, out: &mut Vec<u8>, mut n: usize) -> Result<(), Error> {
    loop {
        let low = (n & 127) as u8;
        n >>= 7;
        if n == 0 {
            return Ok(push_in(admission, out, low)?);
        }
        push_in(admission, out, low | 128)?;
    }
}

fn block(data: &[u8], at: usize) -> Option<&[u8; BLOCK]> {
    data.get(at..)?.first_chunk::<BLOCK>()
}

fn slot(block: &[u8; BLOCK], bits: u32) -> usize {
    let word = |b: Option<&[u8; 8]>| u64::from_le_bytes(b.copied().unwrap_or_default());
    let (low, high) = (block.first_chunk::<8>(), block.last_chunk::<8>());
    let h = (word(low).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ word(high).wrapping_mul(0xc2b2_ae3d_27d4_eb4f))
    .rotate_left(29)
    .wrapping_mul(0x1656_67b1_9e37_79f9);
    (h >> (64 - bits)) as usize
}

fn inserts(admission: &impl Reservations, out: &mut Vec<u8>, data: &[u8]) -> Result<(), Error> {
    for chunk in data.chunks(MAX_INSERT) {
        push_in(admission, out, chunk.len() as u8)?;
        extend_from_slice_in(admission, out, chunk)?;
    }
    Ok(())
}

fn copies(
    admission: &impl Reservations,
    out: &mut Vec<u8>,
    mut offset: usize,
    mut len: usize,
) -> Result<(), Error> {
    while len > 0 {
        let n = len.min(MAX_COPY);
        let mut op = 0x80u8;
        let mut fields = [0u8; 7];
        let mut used = 0;
        for i in 0..4 {
            let b = (offset >> (8 * i)) as u8;
            if b != 0 {
                op |= 1 << i;
                *fields.get_mut(used).ok_or(Error::Index)? = b;
                used += 1;
            }
        }
        for i in 0..3 {
            let b = (n >> (8 * i)) as u8;
            if b != 0 {
                op |= 0x10 << i;
                *fields.get_mut(used).ok_or(Error::Index)? = b;
                used += 1;
            }
        }
        push_in(admission, out, op)?;
        extend_from_slice_in(admission, out, fields.get(..used).ok_or(Error::Index)?)?;
        offset += n;
        len -= n;
    }
    Ok(())
}

/// The encoder's base index, kept between calls so it is allocated
/// once per pack rather than once per delta.
#[derive(Default)]
pub(crate) struct Tables {
    // Each slot names its latest block, and each block the previous one
    // in its slot, both offset by one so zero ends a chain.
    slots: Vec<u32>,
    chain: Vec<u32>,
}

/// Write `target` as a delta of `base` into `out`, giving up once the
/// program would pass `limit` bytes. Returns whether it fits; `out`
/// holds the program only then.
pub(crate) fn encode(
    admission: &impl Reservations,
    base: &[u8],
    target: &[u8],
    limit: usize,
    tables: &mut Tables,
    out: &mut Vec<u8>,
) -> Result<bool, Error> {
    out.clear();
    // Offsets take four bytes, and anything shorter than a block has
    // nothing worth indexing.
    if base.len() < BLOCK || target.len() < BLOCK || base.len() > u32::MAX as usize {
        return Ok(false);
    }
    let blocks = base.len() / BLOCK;
    let bits = blocks.next_power_of_two().trailing_zeros().max(1);
    let Tables { slots, chain } = tables;
    slots.clear();
    td_alloc::resize_in(admission, slots, 1 << bits, 0)?;
    chain.clear();
    td_alloc::resize_in(admission, chain, blocks, 0)?;
    let mut previous = None;
    for n in 0..blocks {
        let b = block(base, n * BLOCK).ok_or(Error::Index)?;
        // Index a run of equal blocks at its start only: a match there
        // extends over the run, and the run cannot crowd out the
        // candidates elsewhere in its slot.
        if previous == Some(b) {
            continue;
        }
        previous = Some(b);
        let head = slots.get_mut(slot(b, bits)).ok_or(Error::Index)?;
        *chain.get_mut(n).ok_or(Error::Index)? = *head;
        *head = n as u32 + 1;
    }
    varint(admission, out, base.len())?;
    varint(admission, out, target.len())?;
    let mut at = 0;
    let mut pending = 0;
    while let Some(window) = block(target, at) {
        // The longest match among the slot's latest candidates.
        let mut best = None;
        let mut next = *slots.get(slot(window, bits)).ok_or(Error::Index)?;
        for _ in 0..CANDIDATES {
            let Some(n) = (next as usize).checked_sub(1) else {
                break;
            };
            next = *chain.get(n).ok_or(Error::Index)?;
            let start = n * BLOCK;
            if block(base, start) != Some(window) {
                continue;
            }
            let ahead = base
                .get(start + BLOCK..)
                .unwrap_or_default()
                .iter()
                .zip(target.get(at + BLOCK..).unwrap_or_default())
                .take_while(|(a, b)| a == b)
                .count();
            if best.is_none_or(|(_, len)| ahead > len) {
                best = Some((start, ahead));
            }
        }
        let Some((start, ahead)) = best else {
            at += 1;
            if at - pending + out.len() > limit {
                return Ok(false);
            }
            continue;
        };
        let mut back = 0;
        while at - back > pending
            && start > back
            && base.get(start - back - 1) == target.get(at - back - 1)
        {
            back += 1;
        }
        let (from, to) = (start - back, at - back);
        inserts(admission, out, target.get(pending..to).ok_or(Error::Index)?)?;
        let len = back + BLOCK + ahead;
        copies(admission, out, from, len)?;
        at = to + len;
        pending = at;
        if out.len() > limit {
            return Ok(false);
        }
    }
    inserts(admission, out, target.get(pending..).ok_or(Error::Index)?)?;
    Ok(out.len() <= limit)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    fn apply(program: &[u8], base: &[u8]) -> Vec<u8> {
        let a = Alloc::UNLIMITED;
        let mut out = Vec::new();
        let start = reconstruct(
            &a,
            program,
            base,
            usize::MAX,
            Bound::Chain,
            Kind::Blob,
            &mut out,
        )
        .unwrap();
        out.split_off(start)
    }

    fn text(lines: core::ops::Range<u32>, edit: Option<u32>) -> Vec<u8> {
        let mut out = Vec::new();
        for n in lines {
            if Some(n) == edit {
                out.extend_from_slice(b"an edited line in the middle\n");
            }
            out.extend_from_slice(format!("line {n} of a document that changes\n").as_bytes());
        }
        out
    }

    #[test]
    fn edits_round_trip_as_small_programs() {
        let a = Alloc::UNLIMITED;
        let base = text(0..4000, None);
        let mut program = Vec::new();
        let mut t = Tables::default();
        for target in [
            text(0..4000, Some(2000)),
            text(0..4000, Some(0)),
            text(1..4000, None),
            text(0..3999, Some(3998)),
            text(0..4000, None),
            [b"prefix".as_slice(), &base, b"suffix"].concat(),
        ] {
            assert!(encode(&a, &base, &target, target.len() / 2, &mut t, &mut program).unwrap());
            assert!(program.len() < 128, "{}", program.len());
            assert_eq!(apply(&program, &base), target);
        }
    }

    #[test]
    fn a_run_of_equal_blocks_is_one_copy() {
        let a = Alloc::UNLIMITED;
        let mut t = Tables::default();
        let mut program = Vec::new();
        let base = [vec![0; 1 << 20], text(0..100, None)].concat();
        let target = [vec![0; 1 << 20], text(0..100, Some(50))].concat();
        assert!(encode(&a, &base, &target, 1024, &mut t, &mut program).unwrap());
        assert!(program.len() < 64, "{}", program.len());
        assert_eq!(apply(&program, &base), target);
    }

    #[test]
    fn copies_past_three_size_bytes_split_and_limits_refuse() {
        let a = Alloc::UNLIMITED;
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let base: Vec<u8> = (0..MAX_COPY + 5000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        let mut program = Vec::new();
        let mut t = Tables::default();
        assert!(encode(&a, &base, &base, 64, &mut t, &mut program).unwrap());
        assert!(program.len() < 24, "{}", program.len());
        assert_eq!(apply(&program, &base), base);
        // Unrelated data costs more than the limit allows.
        let other: Vec<u8> = base.iter().map(|b| b ^ 0x5a).take(4096).collect();
        assert!(!encode(&a, &base, &other, 2048, &mut t, &mut program).unwrap());
        // Too short to index.
        assert!(!encode(&a, b"short", b"short", 64, &mut t, &mut program).unwrap());
        let edited = text(0..100, Some(50));
        assert!(matches!(
            encode(
                &Alloc::new(0),
                &text(0..100, None),
                &edited,
                1024,
                &mut t,
                &mut program
            ),
            Err(Error::Allocation)
        ));
    }
}
