//! Wayland shared memory requests over caller-owned storage.
use crate::client::SHM;
use crate::pointer::{CURSOR_HEIGHT, CURSOR_WIDTH};
use td_draw::Surface;

/// Tight four-byte pixels, bounded by the raster or fixed cursor extent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Layout {
    width: u32,
    height: u32,
    format: u32,
}

impl Layout {
    pub const CURSOR: Self = Self {
        width: CURSOR_WIDTH as u32,
        height: CURSOR_HEIGHT as u32,
        format: 0,
    };

    pub fn frame(surface: Surface) -> Result<Self, &'static str> {
        surface.check().map_err(|_| "frame size")?;
        Ok(Self {
            width: surface.width as u32,
            height: surface.height as u32,
            format: 1,
        })
    }

    pub fn extent(self) -> (usize, usize) {
        (self.width as usize, self.height as usize)
    }

    pub fn bytes(self) -> usize {
        self.width as usize * self.height as usize * 4
    }

    /// Only the pool creation borrows the right. The buffer survives
    /// destruction of the temporary protocol pool.
    pub fn publish<R, E>(
        self,
        pool: u32,
        buffer: u32,
        file: &R,
        mut send: impl FnMut(u32, u16, &[u32], Option<&R>) -> Result<(), E>,
    ) -> Result<(), E> {
        send(SHM, 0, &[pool, self.bytes() as u32], Some(file))?;
        send(
            pool,
            0,
            &[
                buffer,
                0,
                self.width,
                self.height,
                self.width * 4,
                self.format,
            ],
            None,
        )?;
        send(pool, 1, &[], None)
    }
}

/// One immutable pointer image. Re-entering reasserts the role with
/// the new serial, without attaching the buffer a second time.
#[derive(Debug, Eq, PartialEq)]
pub struct CursorImage {
    surface: u32,
    buffer: u32,
    busy: bool,
}

impl CursorImage {
    pub fn ids(&self) -> (u32, u32) {
        (self.surface, self.buffer)
    }

    pub fn attach<E>(
        surface: u32,
        buffer: u32,
        device: u32,
        serial: u32,
        mut send: impl FnMut(u32, u16, &[u32]) -> Result<(), E>,
    ) -> Result<Self, E> {
        let image = Self {
            surface,
            buffer,
            busy: true,
        };
        image.show(device, serial, &mut send)?;
        send(surface, 1, &[buffer, 0, 0])?;
        send(
            surface,
            2,
            &[0, 0, Layout::CURSOR.width, Layout::CURSOR.height],
        )?;
        send(surface, 6, &[])?;
        Ok(image)
    }

    pub fn show<E>(
        &self,
        device: u32,
        serial: u32,
        send: impl FnOnce(u32, u16, &[u32]) -> Result<(), E>,
    ) -> Result<(), E> {
        send(device, 0, &[serial, self.surface, 0, 0])
    }

    pub fn release(&mut self, id: u32) -> bool {
        id == self.buffer && core::mem::take(&mut self.busy)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn cursor_role_precedes_attach_and_survives_one_release() {
        let mut seen = Vec::new();
        let mut image = CursorImage::attach(9, 11, 13, 15, |id, op, body| {
            seen.push((id, op, body.to_vec()));
            Ok::<_, ()>(())
        })
        .unwrap();
        assert_eq!(
            seen,
            [
                (13, 0, vec![15, 9, 0, 0]),
                (9, 1, vec![11, 0, 0]),
                (9, 2, vec![0, 0, 16, 24]),
                (9, 6, vec![])
            ]
        );
        assert_eq!(image.ids(), (9, 11));
        assert!(!image.release(10));
        assert!(image.release(11));
        assert!(!image.release(11));
        seen.clear();
        image
            .show(14, 17, |id, op, body| {
                seen.push((id, op, body.to_vec()));
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(seen, [(14, 0, vec![17, 9, 0, 0])]);
        assert!(!image.release(11));
        for stop in 1..=4 {
            let mut calls = 0;
            assert_eq!(
                CursorImage::attach(9, 11, 13, 15, |_, _, _| {
                    calls += 1;
                    if calls == stop {
                        Err("send")
                    } else {
                        Ok(())
                    }
                }),
                Err("send")
            );
            assert_eq!(calls, stop);
        }
    }

    #[test]
    fn only_pool_creation_carries_a_right_and_failures_stop_the_sequence() {
        let frame = Layout::frame(Surface::new(32, 64, Default::default()).unwrap()).unwrap();
        for (layout, size, words) in [
            (Layout::CURSOR, 1536, [11, 0, 16, 24, 64, 0]),
            (frame, 8192, [11, 0, 32, 64, 128, 1]),
        ] {
            for stop in 0..=3 {
                let mut seen = Vec::new();
                let result = layout.publish(10, 11, &42, |id, opcode, body, right| {
                    seen.push((id, opcode, body.to_vec(), right.copied()));
                    if seen.len() == stop + 1 {
                        Err(stop)
                    } else {
                        Ok(())
                    }
                });
                let expected = [
                    (SHM, 0, vec![10, size], Some(42)),
                    (10, 0, words.to_vec(), None),
                    (10, 1, vec![], None),
                ];
                assert_eq!(Some(seen.as_slice()), expected.get(..(stop + 1).min(3)));
                assert_eq!(result, if stop == 3 { Ok(()) } else { Err(stop) });
            }
        }
        assert!(Layout::frame(Surface {
            width: usize::MAX,
            height: 1,
            scale: Default::default()
        })
        .is_err());
    }
}
