//! Wayland shared memory requests over caller-owned storage.
use crate::client::{Kind, Objects, Tag, SHM};
use crate::pointer::{CURSOR_HEIGHT, CURSOR_WIDTH};
use core::time::Duration;
use td_draw::Surface;
use td_std::string::String;

/// Pacing for one live pool (frame or cursor). The host supplies the
/// monotonic clock and performs any diagnostic and file cleanup.
#[derive(Clone, Copy)]
pub struct Retry<D> {
    deadline: Option<D>,
}

impl<D> Default for Retry<D> {
    fn default() -> Self {
        Self { deadline: None }
    }
}

impl<D: Copy + Ord> Retry<D> {
    pub fn pending(&self) -> bool {
        self.deadline.is_some()
    }

    pub fn due(&self, now: impl FnOnce() -> D) -> bool {
        self.deadline.is_none_or(|deadline| now() >= deadline)
    }

    /// Let the host retain a file after unlink failure on every attempt,
    /// reporting only the first error in a deferred operation.
    pub fn recover<E>(
        &mut self,
        presentation: &Presentation,
        error: E,
        full: impl FnOnce(&E) -> bool,
        deferred: impl FnOnce(E, bool),
        after: impl FnOnce(Duration) -> D,
    ) -> Result<(), E> {
        if !presentation.may_retry() || !full(&error) {
            return Err(error);
        }
        deferred(error, !self.pending());
        self.defer(after);
        Ok(())
    }

    pub fn defer(&mut self, after: impl FnOnce(Duration) -> D) {
        self.deadline = Some(after(Duration::from_secs(1)));
    }

    pub fn clear(&mut self) {
        self.deadline = None;
    }

    /// An overdue frame may no longer be wanted after a resize. Keep
    /// polling at the idle cadence instead of spinning on the old time.
    pub fn cap_wait(
        &self,
        wait: Duration,
        idle: Duration,
        remaining: impl FnOnce(D) -> Option<Duration>,
    ) -> Duration {
        let Some(deadline) = self.deadline else {
            return wait;
        };
        wait.min(
            remaining(deadline)
                .unwrap_or(idle)
                .max(Duration::from_millis(1)),
        )
    }
}

/// Lifetime of submissions to the main surface. A callback permits the
/// next submission independently of whether its buffer has been released.
#[derive(Default)]
pub struct Presentation {
    pub configured: bool,
    pub closed: bool,
    pub retry_live_pools: bool,
    pub presented: Option<u32>,
    pub callback: Option<u32>,
}

impl Presentation {
    /// A failed acknowledgement cannot make a new surface drawable.
    pub fn acknowledge<E>(
        &mut self,
        serial: u32,
        send: impl FnOnce(u32, u16, &[u32]) -> Result<(), E>,
    ) -> Result<(), E> {
        send(crate::client::XDG_SURFACE, 4, &[serial])?;
        self.configured = true;
        Ok(())
    }

    /// Both the initial empty commit and frame submissions target the main surface.
    pub fn commit<E>(send: impl FnOnce(u32, u16, &[u32]) -> Result<(), E>) -> Result<(), E> {
        send(crate::client::SURFACE, 6, &[])
    }

    pub fn ready(&self, xrgb: bool, due: impl FnOnce() -> bool) -> bool {
        self.configured && xrgb && self.callback.is_none() && !self.closed && due()
    }

    /// Startup failures are terminal even when live retries are enabled.
    pub fn may_retry(&self) -> bool {
        self.retry_live_pools && self.presented.is_some()
    }

    pub fn submitted(&mut self, buffer: u32, callback: u32) {
        self.presented = Some(buffer);
        self.callback = Some(callback);
    }

    pub fn complete<T: crate::client::Tag>(
        &mut self,
        objects: &mut crate::client::Objects<T>,
        id: u32,
    ) -> Result<(), &'static str> {
        if self.callback != Some(id) {
            return Err("unexpected frame callback");
        }
        objects.retire(id)?;
        self.callback = None;
        Ok(())
    }
}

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

/// Reserve every id before sending the first request. Once a send fails,
/// the connection ends because the server may have seen a prefix.
struct Pool {
    id: u32,
    buffer: u32,
}

impl Pool {
    fn reserve<T: Tag>(objects: &mut Objects<T>, kind: Kind<T>) -> Result<Self, &'static str> {
        Ok(Self {
            id: objects.allocate(Kind::Pool)?,
            buffer: objects.allocate(kind)?,
        })
    }

    fn publish_in<R, T: Tag>(
        self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        layout: Layout,
        file: &R,
        send: impl FnMut(u32, u16, &[u32], Option<&R>) -> Result<(), String>,
    ) -> Result<u32, String> {
        layout.publish(self.id, self.buffer, file, send)?;
        objects
            .retire(self.id)
            .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        Ok(self.buffer)
    }
}

impl Layout {
    pub fn publish_frame_in<R, T: Tag>(
        self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        file: &R,
        send: impl FnMut(u32, u16, &[u32], Option<&R>) -> Result<(), String>,
    ) -> Result<u32, String> {
        let pool = Pool::reserve(objects, Kind::Buffer)
            .map_err(|why| td_alloc::string_in(admission, why).unwrap_or_default())?;
        pool.publish_in(admission, objects, self, file, send)
    }
}

/// Only a new image needs a backing file. A lost pointer or role
/// cancels any retry and allows the host to clean up a residual file.
#[derive(Debug, Eq, PartialEq)]
pub enum CursorAction<'a> {
    Cleanup,
    Wait,
    Show {
        image: &'a CursorImage,
        device: u32,
        serial: u32,
    },
    Create {
        device: u32,
        serial: u32,
    },
}

pub fn cursor_action<'a, D: Copy + Ord>(
    image: Option<&'a CursorImage>,
    seat: &crate::client::Seat,
    argb: bool,
    retry: &mut Retry<D>,
    now: impl FnOnce() -> D,
) -> CursorAction<'a> {
    let (Some(device), Some(serial), true) = (seat.pointer, seat.enter, argb) else {
        retry.clear();
        return CursorAction::Cleanup;
    };
    if let Some(image) = image {
        CursorAction::Show {
            image,
            device,
            serial,
        }
    } else if retry.due(now) {
        CursorAction::Create { device, serial }
    } else {
        CursorAction::Wait
    }
}

pub trait CursorOutput<F>: crate::frames::Output<F> {
    type Deadline: Copy + Ord;
    fn retry(&mut self) -> &mut Retry<Self::Deadline>;
    fn cleanup(&mut self);
}

#[derive(Debug, Eq, PartialEq)]
pub enum CursorError<E> {
    Storage(E),
    Message(String),
}

impl CursorAction<'_> {
    /// Return a new image only after its complete publication. Storage
    /// failure precedes any request and can be retried on a live surface.
    pub fn apply_in<T: Tag, F, O: CursorOutput<F>>(
        self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        output: &mut O,
    ) -> Result<Option<CursorImage>, CursorError<O::Error>> {
        match self {
            Self::Cleanup => output.cleanup(),
            Self::Wait => {}
            Self::Show {
                image,
                device,
                serial,
            } => {
                image
                    .show(device, serial, |id, op, words| {
                        output.send(id, op, words, None)
                    })
                    .map_err(CursorError::Message)?;
            }
            Self::Create { device, serial } => {
                let file = output
                    .backing(Layout::CURSOR.bytes())
                    .map_err(CursorError::Storage)?;
                output
                    .write(&file, 0, &crate::pointer::cursor_pixels())
                    .map_err(CursorError::Storage)?;
                output.written();
                return CursorImage::create_in(
                    admission,
                    objects,
                    &file,
                    device,
                    serial,
                    |id, op, words, right| output.send(id, op, words, right),
                )
                .map(Some)
                .map_err(CursorError::Message);
            }
        }
        Ok(None)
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
    pub fn create_in<R, T: Tag>(
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        file: &R,
        device: u32,
        serial: u32,
        mut send: impl FnMut(u32, u16, &[u32], Option<&R>) -> Result<(), String>,
    ) -> Result<Self, String> {
        let error = |why| td_alloc::string_in(admission, why).unwrap_or_default();
        let surface = objects.allocate(Kind::CursorSurface).map_err(error)?;
        let pool = Pool::reserve(objects, Kind::CursorBuffer).map_err(error)?;
        send(crate::client::COMPOSITOR, 0, &[surface], None)?;
        let buffer = pool.publish_in(admission, objects, Layout::CURSOR, file, &mut send)?;
        Self::attach(surface, buffer, device, serial, |id, op, body| {
            send(id, op, body, None)
        })
    }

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

/// Surface geometry is independent of the raster extent when scaled.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct Geometry {
    width: u32,
    height: u32,
}

impl Geometry {
    pub fn new(width: usize, height: usize) -> Result<Self, &'static str> {
        let axis = |v| i32::try_from(v).ok().filter(|&n| n > 0).map(|n| n as u32);
        Ok(Self {
            width: axis(width).ok_or("window width")?,
            height: axis(height).ok_or("window height")?,
        })
    }

    /// Request a frame callback even for unchanged pixels. Damage one
    /// row in that case so damage-driven compositors still repaint.
    pub fn submit<E>(
        self,
        layout: Layout,
        buffer: u32,
        callback: u32,
        bands: Option<&[core::ops::Range<usize>]>,
        mut send: impl FnMut(u32, u16, &[u32]) -> Result<(), E>,
    ) -> Result<(), E> {
        use crate::client::{SURFACE, XDG_SURFACE};
        let w = layout.width;
        let h = layout.height;
        send(XDG_SURFACE, 3, &[0, 0, self.width, self.height])?;
        send(SURFACE, 1, &[buffer, 0, 0])?;
        // Fall back to full damage for anything outside the painter's bounds.
        match bands.filter(|rows| {
            rows.len() <= td_draw::DAMAGE_BANDS
                && rows.iter().all(|r| r.start < r.end && r.end <= h as usize)
        }) {
            Some([]) => send(SURFACE, 9, &[0, 0, w, 1])?,
            Some(rows) => {
                for band in rows {
                    send(SURFACE, 9, &[0, band.start as u32, w, band.len() as u32])?;
                }
            }
            None => send(SURFACE, 9, &[0, 0, w, h])?,
        }
        send(SURFACE, 3, &[callback])?;
        Presentation::commit(send)
    }
}

/// Storage remains unavailable until the compositor releases it and
/// any requested zeroing has completed successfully.
#[derive(Debug, Default)]
pub struct BufferState {
    attached: bool,
    pending: bool,
    frame: Option<u64>,
}

impl BufferState {
    pub fn busy(&self) -> bool {
        self.attached
    }
    pub fn available(&self) -> bool {
        !self.attached && !self.pending
    }
    pub fn held(&self) -> Option<u64> {
        self.frame
    }

    pub fn invalidate(&mut self) {
        self.frame = None;
    }

    /// Record a completed write and attach only after a successful commit.
    pub fn submit<T, E>(
        &mut self,
        frame: u64,
        commit: impl FnOnce() -> Result<T, E>,
    ) -> Result<Option<T>, E> {
        if !self.available() {
            return Ok(None);
        }
        self.frame = Some(frame);
        let result = commit()?;
        self.attached = true;
        Ok(Some(result))
    }

    pub fn scrub<E>(&mut self, zero: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        self.pending = true;
        self.invalidate();
        if self.attached {
            return Ok(());
        }
        self.finish_scrub(zero)
    }

    pub fn release<E>(&mut self, zero: impl FnOnce() -> Result<(), E>) -> Result<bool, E> {
        if !core::mem::take(&mut self.attached) {
            return Ok(false);
        }
        self.finish_scrub(zero)?;
        Ok(true)
    }

    /// Also used on close, when there will be no later release.
    pub fn finish_scrub<E>(&mut self, zero: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        if self.pending {
            zero()?;
            self.pending = false;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn initial_commit_does_not_enable_frames_until_acknowledgement_succeeds() {
        let mut state = Presentation::default();
        Presentation::commit(|id, opcode, words| {
            assert_eq!((id, opcode, words), (crate::client::SURFACE, 6, &[][..]));
            Ok::<_, ()>(())
        })
        .unwrap();
        assert!(!state.ready(true, || true));
        for (serial, result, ready) in [(1, Err(7), false), (2, Ok(()), true), (3, Err(9), true)] {
            assert_eq!(
                state.acknowledge(serial, |id, opcode, words| {
                    assert_eq!((id, opcode), (crate::client::XDG_SURFACE, 4));
                    assert_eq!(words, [serial]);
                    result
                }),
                result
            );
            assert_eq!(state.ready(true, || true), ready);
        }
    }

    #[test]
    fn only_successful_submission_enables_live_retries_and_blocks_the_next_frame() {
        let mut state = Presentation {
            retry_live_pools: true,
            ..Default::default()
        };
        let mut retry = Retry::default();
        let ready =
            |state: &Presentation, retry: &Retry<u64>| state.ready(true, || retry.due(|| 7));
        assert!(!state.may_retry());
        assert!(!ready(&state, &retry));
        state.configured = true;
        assert!(!state.ready(false, || retry.due(|| 7)));
        assert!(ready(&state, &retry));
        let mut objects = crate::client::Objects::<bool>::default();
        let id = objects.allocate(crate::client::Kind::Frame).unwrap();
        state.submitted(8, id);
        assert!(state.may_retry());
        assert!(!ready(&state, &retry));
        assert!(state.complete(&mut objects, id + 1).is_err());
        assert_eq!(state.callback, Some(id));
        state.complete(&mut objects, id).unwrap();
        assert_eq!(state.presented, Some(8));
        assert!(ready(&state, &retry));
        retry.defer(|_| 8);
        assert!(!ready(&state, &retry));
        retry.clear();
        state.closed = true;
        assert!(!ready(&state, &retry));
    }

    #[test]
    fn a_cursor_retry_uses_the_latest_enter_or_cleans_up_after_leave() {
        let mut seat = crate::client::Seat {
            pointer: Some(8),
            enter: Some(10),
            ..Default::default()
        };
        let mut retry = Retry::default();
        assert_eq!(
            cursor_action(None, &seat, false, &mut retry, || 0),
            CursorAction::Cleanup
        );
        retry.defer(|_| 5);
        assert_eq!(
            cursor_action(None, &seat, true, &mut retry, || 4),
            CursorAction::Wait
        );
        seat.enter = Some(11);
        assert_eq!(
            cursor_action(None, &seat, true, &mut retry, || 5),
            CursorAction::Create {
                device: 8,
                serial: 11
            }
        );
        let image = CursorImage {
            surface: 20,
            buffer: 22,
            busy: false,
        };
        assert_eq!(
            cursor_action(Some(&image), &seat, true, &mut retry, || 4),
            CursorAction::Show {
                image: &image,
                device: 8,
                serial: 11
            }
        );
        seat.enter = None;
        assert_eq!(
            cursor_action(None, &seat, true, &mut retry, || 6),
            CursorAction::Cleanup
        );
        assert!(!retry.pending());
    }

    #[test]
    fn cursor_writes_before_publication_and_reentry_only_sets_the_role() {
        #[derive(Default)]
        struct Sink {
            full: bool,
            opens: usize,
            written: usize,
            sent: usize,
            cleaned: usize,
            retry: Retry<u64>,
        }
        impl crate::frames::Output<u32> for Sink {
            type Error = ();
            fn recover(&mut self, _: &Presentation, _: ()) -> Result<(), String> {
                Err(String::new())
            }
            fn due(&self) -> bool {
                true
            }
            fn backing(&mut self, size: usize) -> Result<u32, ()> {
                self.opens += 1;
                assert_eq!(size, Layout::CURSOR.bytes());
                Ok(42)
            }
            fn write(&mut self, file: &u32, offset: u64, pixels: &[u8]) -> Result<(), ()> {
                assert_eq!((*file, offset), (42, 0));
                assert_eq!(pixels, crate::pointer::cursor_pixels());
                if self.full {
                    Err(())
                } else {
                    Ok(())
                }
            }
            fn written(&mut self) {
                self.written += 1;
            }
            fn send(
                &mut self,
                _: u32,
                _: u16,
                _: &[u32],
                right: Option<&u32>,
            ) -> Result<(), String> {
                assert_eq!(self.written, 1);
                self.sent += 1;
                assert_eq!(right.copied(), (self.sent == 2).then_some(42));
                Ok(())
            }
        }
        impl CursorOutput<u32> for Sink {
            type Deadline = u64;
            fn retry(&mut self) -> &mut Retry<u64> {
                &mut self.retry
            }
            fn cleanup(&mut self) {
                self.cleaned += 1;
            }
        }
        let mut output = Sink {
            full: true,
            ..Default::default()
        };
        let mut objects = Objects::<bool>::default();
        let none = td_alloc::Alloc::new(0);
        let create = || CursorAction::Create {
            device: 5,
            serial: 7,
        };
        assert_eq!(
            create().apply_in(&none, &mut objects, &mut output),
            Err(CursorError::Storage(()))
        );
        assert_eq!((output.sent, output.written), (0, 0));
        output.full = false;
        let image = create()
            .apply_in(&none, &mut objects, &mut output)
            .unwrap()
            .unwrap();
        let requests = output.sent;
        for action in [
            CursorAction::Show {
                image: &image,
                device: 5,
                serial: 8,
            },
            CursorAction::Wait,
            CursorAction::Cleanup,
        ] {
            assert_eq!(action.apply_in(&none, &mut objects, &mut output), Ok(None));
        }
        assert_eq!((output.opens, output.written, output.cleaned), (2, 1, 1));
        assert_eq!(output.sent, requests + 1);
    }

    #[test]
    fn pool_ids_retire_only_after_the_full_publication_sequence() {
        let none = td_alloc::Alloc::new(0);
        for fail in 1..=9 {
            let mut objects = Objects::<bool>::default();
            let mut count = 0;
            let result =
                CursorImage::create_in(&none, &mut objects, &(), 5, 77, |_, _, _, right| {
                    count += 1;
                    assert_eq!(right.is_some(), count == 2);
                    if count == fail {
                        Err(String::new())
                    } else {
                        Ok(())
                    }
                });
            assert_eq!(count, fail.min(8));
            assert_eq!(result.is_ok(), fail == 9);
            assert_eq!(objects.get(10), Some(Kind::CursorSurface));
            assert_eq!(
                objects.get(11),
                Some(if fail > 4 { Kind::Retired } else { Kind::Pool })
            );
            assert_eq!(objects.get(12), Some(Kind::CursorBuffer));
        }
        let layout = Layout::frame(Surface::new(4, 3, Default::default()).unwrap()).unwrap();
        let mut objects = Objects::<bool>::default();
        assert_eq!(
            layout.publish_frame_in(&none, &mut objects, &(), |_, _, _, _| Ok(())),
            Ok(11)
        );
        assert_eq!(objects.get(10), Some(Kind::Retired));
        assert_eq!(objects.get(11), Some(Kind::Buffer));
    }

    #[test]
    fn live_storage_failures_retain_every_attempt_and_report_once_until_cleared() {
        let mut state = Presentation {
            retry_live_pools: true,
            ..Default::default()
        };
        let mut retry = Retry::default();
        let mut attempts = td_std::vec::Vec::new();
        let mut retain = |error, report| attempts.push((error, report));
        let seconds = Duration::from_secs;
        let full = |error: &u32| *error != 0;
        assert_eq!(retry.recover(&state, 1, full, &mut retain, |d| d), Err(1));
        state.submitted(10, 11);
        assert_eq!(retry.recover(&state, 0, full, &mut retain, |d| d), Err(0));
        assert!(!retry.pending());
        for time in 2..=3 {
            retry
                .recover(&state, time, full, &mut retain, |d| {
                    seconds(u64::from(time)) + d
                })
                .unwrap();
        }
        assert!(!retry.due(|| seconds(3)));
        assert!(retry.due(|| seconds(4)));
        retry.clear();
        retry.recover(&state, 4, full, &mut retain, |d| d).unwrap();
        assert_eq!(attempts, [(2, true), (3, false), (4, true)]);
    }

    #[test]
    fn live_pool_retries_are_independent_and_never_extend_the_wait() {
        let ms = Duration::from_millis;
        let mut frame = Retry::default();
        let mut cursor = Retry::default();
        let wait =
            |r: &Retry<Duration>, limit, now| r.cap_wait(limit, ms(100), |d| d.checked_sub(now));
        assert!(frame.due(|| ms(0)));
        assert_eq!(wait(&frame, ms(500), ms(0)), ms(500));
        frame.defer(|delay| ms(100) + delay);
        cursor.defer(|delay| ms(120) + delay);
        assert!(frame.pending());
        assert!(!frame.due(|| ms(1099)));
        assert!(frame.due(|| ms(1100)));
        assert!(!cursor.due(|| ms(1100)));
        assert_eq!(wait(&frame, ms(100), ms(1100)), ms(1));
        assert_eq!(wait(&frame, ms(100), ms(1101)), ms(100));
        assert_eq!(wait(&cursor, ms(100), ms(1101)), ms(19));
        assert_eq!(wait(&cursor, ms(5), ms(1101)), ms(5));
        frame.defer(|delay| ms(1101) + delay);
        assert!(!frame.due(|| ms(1102)));
        frame.clear();
        assert!(!frame.pending());
        assert!(frame.due(|| ms(1102)));
        assert!(cursor.pending());
    }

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
    fn surface_geometry_and_raster_damage_have_separate_units() {
        use crate::client::{SURFACE, XDG_SURFACE};
        let layout = Layout::frame(Surface::new(64, 48, Default::default()).unwrap()).unwrap();
        let geometry = Geometry::new(32, 24).unwrap();
        assert_eq!(Geometry::new(0, 24), Err("window width"));
        assert_eq!(Geometry::new(32, usize::MAX), Err("window height"));
        let bands = [4..6, 30..48];
        let expected = [
            (XDG_SURFACE, 3, vec![0, 0, 32, 24]),
            (SURFACE, 1, vec![11, 0, 0]),
            (SURFACE, 9, vec![0, 4, 64, 2]),
            (SURFACE, 9, vec![0, 30, 64, 18]),
            (SURFACE, 3, vec![12]),
            (SURFACE, 6, vec![]),
        ];
        for stop in 0..=expected.len() {
            let mut seen = Vec::new();
            let result = geometry.submit(layout, 11, 12, Some(&bands), |id, op, body| {
                if seen.len() == stop {
                    return Err(stop);
                }
                seen.push((id, op, body.to_vec()));
                Ok(())
            });
            assert_eq!(Some(seen.as_slice()), expected.get(..stop));
            assert_eq!(result.is_ok(), stop == expected.len());
        }
        for (bands, rows) in [
            (None, 48),
            (Some(&[][..]), 1),
            (Some(&[3..4, 5..usize::MAX][..]), 48),
        ] {
            let mut damage = Vec::new();
            geometry
                .submit(layout, 11, 12, bands, |_, op, body| {
                    if op == 9 {
                        damage.push(body.to_vec());
                    }
                    Ok::<_, ()>(())
                })
                .unwrap();
            assert_eq!(damage, [vec![0, 0, 64, rows]]);
        }
    }

    #[test]
    fn scrub_failure_blocks_reuse_until_zeroing_succeeds() {
        let mut state = BufferState::default();
        assert!(state.available());
        assert_eq!(state.submit(1, || Err::<(), _>("send")), Err("send"));
        assert!(state.available());
        assert_eq!(state.held(), Some(1));
        assert_eq!(state.submit(2, || Ok::<_, ()>(1)), Ok(Some(1)));
        assert!(state.busy());
        assert_eq!(state.scrub(|| Err("too soon")), Ok(()));
        assert_eq!(state.held(), None);
        assert_eq!(state.release(|| Err("full")), Err("full"));
        assert!(!state.available());
        assert_eq!(state.submit(3, || Err::<(), _>("pending")), Ok(None));
        assert!(!state.busy());
        assert_eq!(state.release(|| Err("duplicate")), Ok(false));
        assert_eq!(state.scrub(|| Err("full")), Err("full"));
        state.finish_scrub(|| Ok::<_, ()>(())).unwrap();
        assert!(state.available());
        assert_eq!(state.finish_scrub(|| Err("already cleared")), Ok(()));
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
