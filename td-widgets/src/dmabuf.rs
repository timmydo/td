//! Optional Linux DMA-BUF v4 feedback for a single client render device.
//! Device selection, descriptor ownership and I/O stay with the host.

pub const INTERFACE: &str = "zwp_linux_dmabuf_v1";
pub const VERSION: u32 = 4;
pub const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
pub const FORMAT_TABLE: u16 = 1;
const DONE: u16 = 0;
const MAIN_DEVICE: u16 = 2;
const TRANCHE_DONE: u16 = 3;
const TRANCHE_TARGET_DEVICE: u16 = 4;
const TRANCHE_FORMATS: u16 = 5;
const TRANCHE_FLAGS: u16 = 6;
const SCANOUT: u32 = 1;
const ENTRY: usize = 16;
/// Limit file reads before allocating or inspecting the table.
pub const TABLE_LIMIT: usize = 64 * 1024;
const MASK_WORDS: usize = TABLE_LIMIT / ENTRY / 64;

struct Table {
    count: usize,
    linear: [u64; MASK_WORDS],
}

impl Table {
    fn decode(&mut self, data: &[u8]) -> Option<()> {
        let (records, tail) = data.as_chunks::<ENTRY>();
        if records.is_empty() || !tail.is_empty() || data.len() > TABLE_LIMIT {
            return None;
        }
        self.linear.fill(0);
        self.count = records.len();
        for (i, record) in records.iter().enumerate() {
            let format = u32::from_ne_bytes(*record.first_chunk::<4>()?);
            let modifier = u64::from_ne_bytes(*record.last_chunk::<8>()?);
            // An implicit modifier does not promise a linear allocation.
            if format == XRGB8888 && modifier == 0 {
                *self.linear.get_mut(i / 64)? |= 1 << (i % 64);
            }
        }
        Some(())
    }

    fn supports(&self, index: u16) -> Option<bool> {
        let i = usize::from(index);
        if i >= self.count {
            return None;
        }
        Some(self.linear.get(i / 64)? & (1 << (i % 64)) != 0)
    }
}

#[derive(Default)]
struct Tranche {
    target: Option<bool>,
    flags: bool,
    formats: bool,
    linear: bool,
}

#[derive(Default)]
struct Pending {
    main: Option<bool>,
    table_sent: bool,
    tranche: Option<Tranche>,
    complete: bool,
    supported: bool,
}

/// One feedback object, tied to the same locally selected DRM device
/// throughout. Each done event replaces the previous decision atomically.
pub struct Feedback {
    table: Table,
    pending: Pending,
    enabled: bool,
    refused: bool,
}

impl Default for Feedback {
    fn default() -> Self {
        Self {
            table: Table {
                count: 0,
                linear: [0; MASK_WORDS],
            },
            pending: Pending::default(),
            enabled: false,
            refused: false,
        }
    }
}

impl Feedback {
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Pass the exact native-endian event payload. For FORMAT_TABLE
    /// consume its descriptor even on refusal and supply the file bytes
    /// only here. Resolve primary and render nodes to a physical device
    /// before matching. An advertised dev_t never grants access.
    ///
    /// False permanently disables this object after a malformed event
    /// or a limit refusal. Only enabled() indicates a usable format.
    pub fn event(
        &mut self,
        opcode: u16,
        payload: &[u8],
        table: Option<&[u8]>,
        matches_device: impl FnOnce(u64) -> bool,
    ) -> bool {
        if self.refused || self.apply(opcode, payload, table, matches_device).is_none() {
            self.refused = true;
            self.enabled = false;
            return false;
        }
        true
    }

    fn apply(
        &mut self,
        opcode: u16,
        payload: &[u8],
        table: Option<&[u8]>,
        matches_device: impl FnOnce(u64) -> bool,
    ) -> Option<()> {
        if table.is_some() != (opcode == FORMAT_TABLE) {
            return None;
        }
        let next = &mut self.pending;
        match opcode {
            DONE if payload.is_empty() && next.complete && next.tranche.is_none() => {
                self.enabled = next.main? && next.supported;
                *next = Pending::default();
            }
            FORMAT_TABLE if !next.table_sent && !next.complete && next.tranche.is_none() => {
                let data = table?;
                if u32::from_ne_bytes(payload.try_into().ok()?) as usize != data.len() {
                    return None;
                }
                self.table.decode(data)?;
                next.table_sent = true;
            }
            MAIN_DEVICE if next.main.is_none() => {
                next.main = Some(matches_device(device(payload)?))
            }
            TRANCHE_DONE if payload.is_empty() => {
                let tranche = next.tranche.take()?;
                if !tranche.flags || !tranche.formats {
                    return None;
                }
                next.supported |= tranche.target? && tranche.linear;
                next.complete = true;
            }
            TRANCHE_TARGET_DEVICE..=TRANCHE_FLAGS
                if next.main.is_some() && self.table.count != 0 =>
            {
                let tranche = next.tranche.get_or_insert_with(Tranche::default);
                match opcode {
                    TRANCHE_TARGET_DEVICE if tranche.target.is_none() => {
                        tranche.target = Some(matches_device(device(payload)?))
                    }
                    TRANCHE_FORMATS => {
                        let (indices, tail) = array(payload)?.as_chunks::<2>();
                        if indices.is_empty() || !tail.is_empty() {
                            return None;
                        }
                        for &index in indices {
                            tranche.linear |= self.table.supports(u16::from_ne_bytes(index))?;
                        }
                        tranche.formats = true;
                    }
                    TRANCHE_FLAGS if !tranche.flags => {
                        let flags = u32::from_ne_bytes(payload.try_into().ok()?);
                        if flags & !SCANOUT != 0 {
                            return None;
                        }
                        tranche.flags = true;
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(())
    }
}

fn array(payload: &[u8]) -> Option<&[u8]> {
    let (length, data) = payload.split_first_chunk::<4>()?;
    let n = u32::from_ne_bytes(*length) as usize;
    if n.checked_next_multiple_of(4)? != data.len() {
        return None;
    }
    data.get(..n)
}

fn device(payload: &[u8]) -> Option<u64> {
    Some(u64::from_ne_bytes(array(payload)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(f: &mut Feedback, op: u16, data: &[u8]) -> bool {
        // Two DRM nodes resolved by the host to the same device.
        f.event(op, data, None, |node| matches!(node, 1 | 2))
    }

    fn dev(id: u64) -> [u8; 12] {
        let mut bytes = [0; 12];
        let (size, value) = bytes.split_at_mut(4);
        size.copy_from_slice(&8u32.to_ne_bytes());
        value.copy_from_slice(&id.to_ne_bytes());
        bytes
    }

    fn entry(format: u32, modifier: u64) -> [u8; 16] {
        let mut bytes = [0x55; 16];
        let (prefix, suffix) = bytes.split_at_mut(8);
        prefix
            .split_at_mut(4)
            .0
            .copy_from_slice(&format.to_ne_bytes());
        suffix.copy_from_slice(&modifier.to_ne_bytes());
        bytes
    }

    fn table(f: &mut Feedback, records: &[[u8; 16]]) -> bool {
        let data = records.as_flattened();
        f.event(1, &(data.len() as u32).to_ne_bytes(), Some(data), |_| false)
    }

    fn index(id: u16) -> [u8; 8] {
        let mut bytes = [0xa5; 8];
        let (size, value) = bytes.split_at_mut(4);
        size.copy_from_slice(&2u32.to_ne_bytes());
        value.split_at_mut(2).0.copy_from_slice(&id.to_ne_bytes());
        bytes
    }

    fn tranche(f: &mut Feedback, node: u64, id: u16) {
        assert!(send(f, 4, &dev(node)));
        assert!(send(f, 5, &index(id)));
        assert!(send(f, 6, &0u32.to_ne_bytes()));
        assert!(send(f, 3, &[]));
    }

    #[test]
    fn only_complete_feedback_changes_eligibility() {
        let mut f = Feedback::default();
        assert!(!f.enabled());
        assert!(table(
            &mut f,
            &[entry(XRGB8888, 0), entry(u32::from_le_bytes(*b"AR24"), 0)]
        ));
        assert!(send(&mut f, 2, &dev(1)));
        tranche(&mut f, 2, 0);
        assert!(!f.enabled());
        assert!(send(&mut f, 0, &[]));
        assert!(f.enabled());

        // The table survives done. Never combine a device and a format
        // from two different tranches.
        assert!(send(&mut f, 2, &dev(1)));
        tranche(&mut f, 3, 0);
        tranche(&mut f, 2, 1);
        assert!(f.enabled());
        assert!(send(&mut f, 0, &[]));
        assert!(!f.enabled());

        assert!(send(&mut f, 2, &dev(3)));
        tranche(&mut f, 2, 0);
        tranche(&mut f, 3, 1);
        assert!(send(&mut f, 0, &[]));
        assert!(!f.enabled());
    }

    #[test]
    #[allow(clippy::indexing_slicing)]
    fn duplicate_formats_split_arrays_and_table_replacement() {
        let mut records = [entry(XRGB8888, 1); 66];
        records[64] = entry(XRGB8888, 0);
        records[65] = entry(XRGB8888, 0);
        let mut f = Feedback::default();
        assert!(table(&mut f, &records));
        assert!(send(&mut f, 2, &dev(2)));
        assert!(send(&mut f, 4, &dev(2)));
        assert!(send(&mut f, 6, &1u32.to_ne_bytes()));
        assert!(send(&mut f, 5, &index(0)));
        assert!(send(&mut f, 5, &index(65)));
        assert!(send(&mut f, 3, &[]));
        assert!(send(&mut f, 0, &[]));
        assert!(f.enabled());

        assert!(table(
            &mut f,
            &[entry(XRGB8888, 0x00ff_ffff_ffff_ffff), entry(XRGB8888, 5)]
        ));
        assert!(send(&mut f, 2, &dev(2)));
        tranche(&mut f, 2, 0);
        tranche(&mut f, 2, 1);
        assert!(send(&mut f, 0, &[]));
        assert!(!f.enabled());
    }

    #[test]
    fn a_bad_update_revokes_the_old_choice_and_never_skips_a_bad_index() {
        for (op, data) in [
            (5, &index(1)[..]),
            (5, &[4, 0, 0, 0, 0, 0, 1, 0][..]),
            (5, &[1, 0, 0, 0, 0, 0, 0, 0][..]),
            (5, &[2, 0, 0, 0, 0, 0][..]),
            (3, &[][..]),
            (4, &dev(1)[..]),
            (0, &[][..]),
        ] {
            let mut f = Feedback::default();
            assert!(table(&mut f, &[entry(XRGB8888, 0)]));
            assert!(send(&mut f, 2, &dev(1)));
            tranche(&mut f, 1, 0);
            assert!(send(&mut f, 0, &[]));
            assert!(f.enabled());
            assert!(send(&mut f, 2, &dev(1)));
            assert!(send(&mut f, 4, &dev(1)));
            assert!(send(&mut f, 5, &index(0)));
            assert!(!send(&mut f, op, data));
            assert!(!f.enabled());
            assert!(!send(&mut f, 6, &0u32.to_ne_bytes()));
        }
    }

    #[test]
    fn table_bound_size_and_descriptor_must_agree() {
        for data in [&[][..], &[0; 15][..], &[0; TABLE_LIMIT + 16][..]] {
            assert!(!Feedback::default().event(
                1,
                &(data.len() as u32).to_ne_bytes(),
                Some(data),
                |_| true
            ));
        }
        assert!(!Feedback::default().event(1, &16u32.to_ne_bytes(), None, |_| true));
        assert!(!Feedback::default().event(1, &32u32.to_ne_bytes(), Some(&[0; 16]), |_| true));
        assert!(!Feedback::default().event(2, &dev(1), Some(&[0; 16]), |_| true));
        assert!(!send(&mut Feedback::default(), 2, &[0; 12]));
    }
}
