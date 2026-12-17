//! Optional Linux DMA-BUF v4 feedback for a single client render device.
//! Device selection, descriptor ownership and I/O stay with the host.

use crate::present::Layout;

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

/// A single linear image starting at offset zero of a dedicated object.
/// The host verifies its actual size and retains ownership of the file.
pub struct Image<'a, F> {
    layout: Layout,
    stride: u32,
    file: &'a F,
}

impl<'a, F> Image<'a, F> {
    pub fn new(
        surface: td_draw::Surface,
        stride: usize,
        bytes: usize,
        file: &'a F,
    ) -> Option<Self> {
        surface.check_buffer(stride, bytes).ok()?;
        if bytes > td_draw::MAX_FRAME_BYTES {
            return None;
        }
        Some(Self {
            layout: Layout::frame(surface).ok()?,
            stride: u32::try_from(stride).ok()?,
            file,
        })
    }
}

/// Keep the params id live until created or failed arrives. Never use
/// create_immed, which can lose the whole connection on import failure.
pub struct Import {
    params: u32,
    layout: Layout,
}

impl Feedback {
    /// A disabled path spends no object id. The host supplies a bound v4
    /// manager and reserves a fresh client id for params. A transport
    /// error after any prefix is fatal to the connection.
    pub fn import<F, E>(
        &self,
        manager: u32,
        image: Image<'_, F>,
        reserve: impl FnOnce() -> Result<u32, E>,
        mut send: impl FnMut(u32, u16, &[u32], Option<&F>) -> Result<(), E>,
    ) -> Result<Option<Import>, E> {
        if !self.enabled() {
            return Ok(None);
        }
        let params = reserve()?;
        let (width, height) = image.layout.extent();
        send(manager, 1, &[params], None)?;
        // Plane 0, offset 0, explicit DRM_FORMAT_MOD_LINEAR.
        send(params, 1, &[0, 0, image.stride, 0, 0], Some(image.file))?;
        send(params, 2, &[width as u32, height as u32, XRGB8888, 0], None)?;
        Ok(Some(Import {
            params,
            layout: image.layout,
        }))
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Reply {
    Created { buffer: u32, layout: Layout },
    Failed,
    Invalid,
}

impl Import {
    pub fn params(&self) -> u32 {
        self.params
    }

    /// Route only the matching params event here. On a valid reply the
    /// host destroys and retires params. A created id must be registered
    /// in the server id space shared with clipboard offers before use.
    /// Invalid replies end the connection. Failed imports permit SHM.
    pub fn reply(self, message: &crate::wire::Message) -> Reply {
        if message.object != self.params {
            return Reply::Invalid;
        }
        match (message.opcode, message.payload.as_slice()) {
            (0, &[a, b, c, d]) => {
                let buffer = u32::from_ne_bytes([a, b, c, d]);
                if buffer < crate::data::SERVER_IDS {
                    return Reply::Invalid;
                }
                Reply::Created {
                    buffer,
                    layout: self.layout,
                }
            }
            (1, []) => Reply::Failed,
            _ => Reply::Invalid,
        }
    }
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
    #[allow(clippy::unwrap_used)]
    fn asynchronous_import_uses_one_linear_plane_and_server_ids() {
        use crate::wire::Message;
        let mut feedback = Feedback::default();
        let surface = td_draw::Surface::new(17, 3, Default::default()).unwrap();
        let fd = 42;
        let image = || Image::new(surface, 80, 4096, &fd).unwrap();
        assert!(Image::new(surface, 64, 4096, &fd).is_none());
        assert!(Image::new(surface, 69, 4096, &fd).is_none());
        assert!(Image::new(surface, 80, 239, &fd).is_none());
        assert!(Image::new(surface, 80, td_draw::MAX_FRAME_BYTES + 1, &fd).is_none());
        assert!(feedback
            .import(9, image(), || Err(()), |_, _, _, _| Err(()))
            .unwrap()
            .is_none());

        assert!(table(&mut feedback, &[entry(XRGB8888, 0)]));
        assert!(send(&mut feedback, 2, &dev(1)));
        tranche(&mut feedback, 2, 0);
        assert!(send(&mut feedback, 0, &[]));
        let import = || {
            let mut calls = 0;
            let pending = feedback
                .import(
                    9,
                    image(),
                    || Ok(24),
                    |id, op, args, file| {
                        match calls {
                            0 => assert_eq!((id, op, args, file), (9, 1, &[24][..], None)),
                            1 => assert_eq!(
                                (id, op, args, file),
                                (24, 1, &[0, 0, 80, 0, 0][..], Some(&fd))
                            ),
                            2 => assert_eq!(
                                (id, op, args, file),
                                (24, 2, &[17, 3, 0x34325258, 0][..], None)
                            ),
                            _ => return Err(()),
                        }
                        calls += 1;
                        Ok(())
                    },
                )
                .unwrap()
                .unwrap();
            assert_eq!(calls, 3);
            assert_eq!(pending.params(), 24);
            pending
        };
        let event = |object, opcode, payload: &[u8]| Message {
            object,
            opcode,
            payload: payload.to_vec(),
        };
        let buffer = 0xff00_0000u32;
        let created = event(24, 0, &buffer.to_ne_bytes());
        assert_eq!(
            import().reply(&created),
            Reply::Created {
                buffer,
                layout: Layout::frame(surface).unwrap()
            }
        );
        assert_eq!(import().reply(&event(24, 1, &[])), Reply::Failed);
        for bad in [
            event(24, 1, &[0; 4]),
            event(24, 0, &[]),
            event(24, 0, &42u32.to_ne_bytes()),
            event(25, 1, &[]),
            event(24, 2, &[]),
        ] {
            assert_eq!(import().reply(&bad), Reply::Invalid);
        }
        for fail in 1..=3 {
            let mut calls = 0;
            let result = feedback.import(
                9,
                image(),
                || Ok(24),
                |_, _, _, _| {
                    calls += 1;
                    if calls == fail {
                        Err(fail)
                    } else {
                        Ok(())
                    }
                },
            );
            assert_eq!(result.err(), Some(fail));
            assert_eq!(calls, fail);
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
