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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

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
