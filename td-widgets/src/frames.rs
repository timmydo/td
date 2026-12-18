//! Frame lifecycle over host-owned Wayland backing files.
use crate::client::{frame_slot, FrameSlot, Objects, Tag};
use crate::present::{BufferState, Geometry, Layout, Presentation};
use crate::window::FrameText;
use td_std::{string::String, vec::Vec};

/// Overwrite the exact file extent in bounded positional writes.
/// A failed scrub stays pending and starts from zero on retry.
pub fn zero<E>(size: usize, mut write: impl FnMut(u64, &[u8]) -> Result<(), E>) -> Result<(), E> {
    static ZEROS: [u8; 64 * 1024] = [0; 64 * 1024];
    let mut at = 0;
    while at < size {
        let chunk = ZEROS.get(..size - at).unwrap_or(&ZEROS);
        write(at as u64, chunk)?;
        at += chunk.len();
    }
    Ok(())
}

/// Protocol identity, geometry and attachment state belong to the same slot.
pub struct Frame {
    id: u32,
    layout: Layout,
    state: BufferState,
}

impl Frame {
    fn new(id: u32, layout: Layout) -> Self {
        Self {
            id,
            layout,
            state: BufferState::default(),
        }
    }
    pub fn id(&self) -> u32 {
        self.id
    }
    pub fn size(&self) -> (usize, usize) {
        self.layout.extent()
    }
    pub fn busy(&self) -> bool {
        self.state.busy()
    }
    pub fn state_mut(&mut self) -> &mut BufferState {
        &mut self.state
    }
}

/// Access to the file requires an exclusive borrow of its owner.
pub trait FrameBuffer {
    type File;
    fn attach_file(frame: Frame, file: Self::File) -> Self;
    fn frame(&self) -> &Frame;
    fn id(&self) -> u32 {
        self.frame().id
    }
    fn layout(&self) -> Layout {
        self.frame().layout
    }
    fn state(&self) -> &BufferState {
        &self.frame().state
    }
    fn parts(&mut self) -> (&mut BufferState, &Self::File);

    /// On close or drop there may be no further release event.
    fn finish_scrub<E>(
        &mut self,
        zero: impl FnOnce(&Self::File, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        let bytes = self.layout().bytes();
        let (state, file) = self.parts();
        state.finish_scrub(|| zero(file, bytes))
    }
}

/// Host operations used between buffer selection and surface commit.
pub trait Output<F> {
    type Error;
    fn due(&self) -> bool;
    fn backing(&mut self, size: usize) -> Result<F, Self::Error>;
    fn write(&mut self, file: &F, offset: u64, rows: &[u8]) -> Result<(), Self::Error>;
    fn written(&mut self);
    /// Return success only if the host deferred the failed operation.
    fn recover(&mut self, presentation: &Presentation, error: Self::Error) -> Result<(), String>;
    fn send(&mut self, id: u32, opcode: u16, words: &[u32], file: Option<&F>)
        -> Result<(), String>;
}

pub trait FrameOutput<F>: Output<F> {
    fn describe(&mut self, id: u32, text: &str) -> Result<(), String>;
    fn submitted(&mut self);
    fn invalid(&self, reason: &'static str) -> String;

    /// Keep the text paired with the same commit on both presentation paths.
    fn frame_request(
        &mut self,
        id: u32,
        op: u16,
        words: &[u32],
        file: Option<&F>,
        description: Option<(u32, &FrameText)>,
    ) -> Result<(), String> {
        if id == crate::client::SURFACE && op == 6 {
            if let Some((object, text)) = description.filter(|(_, text)| !text.as_str().is_empty())
            {
                self.describe(object, text.as_str())?;
            }
        }
        self.send(id, op, words, file)
    }
}

/// The raster extent is in pixels. Window geometry uses surface units.
#[derive(Clone, Copy)]
pub struct FrameRequest {
    pub extent: (usize, usize),
    pub geometry: (usize, usize),
    pub xrgb: bool,
    pub description: Option<u32>,
}

pub struct Frames<B> {
    pub presentation: Presentation,
    buffers: Vec<B>,
    repaint: td_draw::Repaint,
    text: FrameText,
}

impl<B: FrameBuffer> Frames<B> {
    pub fn new_in(admission: &dyn td_alloc::Reservations) -> Result<Self, String> {
        Ok(Self {
            presentation: Presentation::default(),
            buffers: td_alloc::with_capacity_in(admission, crate::client::BUFFERS)
                .map_err(|_| String::new())?,
            repaint: td_draw::Repaint::default(),
            text: FrameText::default(),
        })
    }

    pub fn buffers(&self) -> &[B] {
        &self.buffers
    }
    pub fn buffers_mut(&mut self) -> &mut [B] {
        &mut self.buffers
    }
    pub fn pixels(&self) -> &[u8] {
        if self
            .presentation
            .presented
            .is_some_and(|id| id >= crate::data::SERVER_IDS)
        {
            return &[];
        }
        self.repaint.pixels()
    }

    pub(crate) fn imported(&mut self, buffer: u32, callback: u32) {
        self.repaint.invalidate();
        self.presentation.submitted(buffer, callback);
    }
    pub fn scrub<E>(
        &mut self,
        zero: impl FnMut(&B::File, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        scrub(&mut self.repaint, &mut self.buffers, zero)
    }

    pub fn release<E>(
        &mut self,
        id: u32,
        zero: impl FnOnce(&B::File, usize) -> Result<(), E>,
    ) -> Result<(), ReleaseError<E>> {
        release(&mut self.buffers, id, zero)
    }

    /// Stop presentation even if a pending scrub fails. Visit all files
    /// and leave failed scrubs pending for the owner's final drop.
    pub fn close<E>(
        &mut self,
        mut zero: impl FnMut(&B::File, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        self.presentation.closed = true;
        let mut result = Ok(());
        for buffer in &mut self.buffers {
            result = result.and(buffer.finish_scrub(&mut zero));
        }
        result
    }

    /// End the startup deadline only once the full commit succeeds.
    /// Only local file creation and pixel writes can enter recovery.
    pub fn present_in<T: Tag, O: FrameOutput<B::File>>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        request: FrameRequest,
        paint: impl FnOnce(&mut [u8], bool, Option<&mut FrameText>) -> Result<td_draw::Changed, String>,
        output: &mut O,
    ) -> Result<bool, String> {
        match self.try_present_in(admission, objects, request, paint, output) {
            Ok(submitted) => {
                if submitted {
                    output.submitted();
                }
                Ok(submitted)
            }
            Err(FrameError::Message(message)) => Err(message),
            Err(
                FrameError::Backing(error) | FrameError::Update(td_draw::UpdateError::Write(error)),
            ) => {
                output.recover(&self.presentation, error)?;
                Ok(false)
            }
            Err(FrameError::Update(td_draw::UpdateError::Raster)) => {
                Err(output.invalid("raster rows"))
            }
        }
    }

    /// An eligible turn can still be blocked on all three buffers. Never
    /// start painting until the matching backing file is available.
    fn try_present_in<T: Tag, O: FrameOutput<B::File>>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        request: FrameRequest,
        paint: impl FnOnce(&mut [u8], bool, Option<&mut FrameText>) -> Result<td_draw::Changed, String>,
        output: &mut O,
    ) -> Result<bool, FrameError<O::Error>> {
        let geometry = Geometry::new(request.geometry.0, request.geometry.1).map_err(|why| {
            FrameError::Message(td_alloc::string_in(admission, why).unwrap_or_default())
        })?;
        if !self.presentation.ready(request.xrgb, || output.due()) {
            return Ok(false);
        }
        let Some(plan) = prepare_in(
            admission,
            objects,
            &mut self.buffers,
            request.extent.0,
            request.extent.1,
            |id, op, words| output.send(id, op, words, None),
        )
        .map_err(FrameError::Message)?
        else {
            return Ok(false);
        };
        let fresh = plan
            .new_bytes()
            .map(|size| output.backing(size))
            .transpose()
            .map_err(FrameError::Backing)?;
        let written = plan.paint_in(
            admission,
            &mut self.repaint,
            &mut self.buffers,
            fresh,
            |pixels, held| {
                let text = request.description.map(|_| {
                    self.text.clear();
                    &mut self.text
                });
                paint(pixels, held, text)
            },
            |file, offset, rows| output.write(file, offset, rows),
        )?;
        output.written();
        written
            .submit_in(
                admission,
                objects,
                &mut self.presentation,
                geometry,
                |id, op, words, file| {
                    let description = request.description.map(|id| (id, &self.text));
                    output.frame_request(id, op, words, file, description)
                },
            )
            .map_err(FrameError::Message)?;
        Ok(true)
    }
}

/// A reusable index refers to the current pool only. Consume the plan
/// before mutating the pool again.
struct FramePlan {
    surface: td_draw::Surface,
    layout: Layout,
    reusable: Option<usize>,
}

enum Target<F> {
    Fresh(F),
    Reuse(usize),
}

/// Hold the pool exclusively until submission so the written file
/// cannot be replaced or attached by another frame.
struct Written<'a, B: FrameBuffer> {
    buffers: &'a mut Vec<B>,
    target: Target<B::File>,
    layout: Layout,
    frame: u64,
    bands: Option<Vec<core::ops::Range<usize>>>,
}

impl<B: FrameBuffer> Written<'_, B> {
    /// Publish a fresh buffer only after all pixel writes succeeded. Keep
    /// the frame stamp even if the commit fails, but never attach on error.
    fn submit_in<T: Tag>(
        self,
        admission: &dyn td_alloc::Reservations,
        objects: &mut Objects<T>,
        presentation: &mut Presentation,
        geometry: Geometry,
        mut send: impl FnMut(u32, u16, &[u32], Option<&B::File>) -> Result<(), String>,
    ) -> Result<(), String> {
        let error = |why| td_alloc::string_in(admission, why).unwrap_or_default();
        let buffers = self.buffers;
        let index = match self.target {
            Target::Fresh(file) => {
                if buffers.len() >= crate::client::BUFFERS {
                    return Err(error("buffer budget"));
                }
                td_alloc::reserve_vec(admission, buffers, 1).map_err(|_| String::new())?;
                let id = self
                    .layout
                    .publish_frame_in(admission, objects, &file, &mut send)?;
                let index = buffers.len();
                td_alloc::push_in(
                    admission,
                    buffers,
                    B::attach_file(Frame::new(id, self.layout), file),
                )
                .map_err(|_| String::new())?;
                index
            }
            Target::Reuse(index) => index,
        };
        let buffer = buffers.get_mut(index).ok_or_else(|| error("buffer slot"))?;
        let id = buffer.id();
        let callback = buffer
            .parts()
            .0
            .submit(self.frame, || {
                let callback = objects
                    .allocate(crate::client::Kind::Frame)
                    .map_err(error)?;
                geometry.submit(
                    self.layout,
                    id,
                    callback,
                    self.bands.as_deref(),
                    |object, opcode, body| send(object, opcode, body, None),
                )?;
                Ok::<_, String>(callback)
            })?
            .ok_or_else(|| error("buffer unavailable"))?;
        presentation.submitted(id, callback);
        Ok(())
    }
}

#[derive(Debug)]
enum FrameError<E> {
    Message(String),
    Backing(E),
    Update(td_draw::UpdateError<E>),
}

impl FramePlan {
    fn new_bytes(&self) -> Option<usize> {
        self.reusable.is_none().then(|| self.layout.bytes())
    }

    /// A failed write may have modified any prefix. Invalidate both
    /// histories so the next attempt repaints and writes every row.
    fn paint_in<'a, B: FrameBuffer, E>(
        self,
        admission: &dyn td_alloc::Reservations,
        repaint: &mut td_draw::Repaint,
        buffers: &'a mut Vec<B>,
        fresh: Option<B::File>,
        paint: impl FnOnce(&mut [u8], bool) -> Result<td_draw::Changed, String>,
        mut write: impl FnMut(&B::File, u64, &[u8]) -> Result<(), E>,
    ) -> Result<Written<'a, B>, FrameError<E>> {
        let error =
            |why| FrameError::Message(td_alloc::string_in(admission, why).unwrap_or_default());
        let (state, file) = match (self.reusable, fresh.as_ref()) {
            (None, Some(file)) => (None, file),
            (Some(index), None) => {
                let buffer = buffers
                    .get_mut(index)
                    .filter(|b| b.layout() == self.layout && b.state().available())
                    .ok_or_else(|| error("buffer slot"))?;
                let (state, file) = buffer.parts();
                (Some(state), file)
            }
            _ => return Err(error("buffer slot")),
        };
        let painted =
            repaint
                .paint_in(admission, self.surface, paint)
                .map_err(|why| match why {
                    td_draw::PaintError::Paint(message) => FrameError::Message(message),
                    td_draw::PaintError::Storage => FrameError::Message(String::new()),
                    td_draw::PaintError::FrameCount => error("frame count"),
                    td_draw::PaintError::Surface(_) => error("frame size"),
                })?;
        let held = state.as_deref().and_then(BufferState::held);
        if let Err(why) = painted.write_stale(held, |offset, rows| write(file, offset, rows)) {
            repaint.invalidate();
            if let Some(state) = state {
                state.invalidate();
            }
            return Err(FrameError::Update(why));
        }
        Ok(Written {
            buffers,
            target: match fresh {
                Some(file) => Target::Fresh(file),
                None => Target::Reuse(self.reusable.ok_or_else(|| error("buffer slot"))?),
            },
            layout: self.layout,
            frame: painted.frame,
            bands: painted.bands,
        })
    }
}

fn prepare_in<B: FrameBuffer, T: Tag>(
    admission: &dyn td_alloc::Reservations,
    objects: &mut Objects<T>,
    buffers: &mut Vec<B>,
    width: usize,
    height: usize,
    send: impl FnOnce(u32, u16, &[u32]) -> Result<(), String>,
) -> Result<Option<FramePlan>, String> {
    let error = |why| td_alloc::string_in(admission, why).unwrap_or_default();
    let (surface, slot) = frame_slot(width, height, buffers, |b| {
        b.state().available().then(|| b.layout().extent())
    })
    .map_err(error)?;
    let layout = Layout::frame(surface).map_err(error)?;
    let reusable = match slot {
        FrameSlot::Wait => return Ok(None),
        FrameSlot::Reuse(index) => Some(index),
        FrameSlot::Create => None,
        FrameSlot::Replace(index) => {
            let tail = buffers
                .get_mut(index..)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| error("buffer slot"))?;
            tail.rotate_left(1);
            let old = buffers.pop().ok_or_else(|| error("buffer slot"))?;
            send(old.id(), 0, &[])?;
            objects.retire(old.id()).map_err(error)?;
            None
        }
    };
    Ok(Some(FramePlan {
        surface,
        layout,
        reusable,
    }))
}

/// Attempt every scrub, retaining the first error. Busy buffers remain
/// pending until release or final cleanup.
fn scrub<B: FrameBuffer, E>(
    repaint: &mut td_draw::Repaint,
    buffers: &mut [B],
    mut zero: impl FnMut(&B::File, usize) -> Result<(), E>,
) -> Result<(), E> {
    repaint.scrub();
    let mut result = Ok(());
    for buffer in buffers {
        let bytes = buffer.layout().bytes();
        let (state, file) = buffer.parts();
        result = result.and(state.scrub(|| zero(file, bytes)));
    }
    result
}

#[derive(Debug, Eq, PartialEq)]
pub enum ReleaseError<E> {
    Missing,
    Duplicate,
    Zero(E),
}

fn release<B: FrameBuffer, E>(
    buffers: &mut [B],
    id: u32,
    zero: impl FnOnce(&B::File, usize) -> Result<(), E>,
) -> Result<(), ReleaseError<E>> {
    let buffer = buffers
        .iter_mut()
        .find(|b| b.id() == id)
        .ok_or(ReleaseError::Missing)?;
    let bytes = buffer.layout().bytes();
    let (state, file) = buffer.parts();
    if !state
        .release(|| zero(file, bytes))
        .map_err(ReleaseError::Zero)?
    {
        return Err(ReleaseError::Duplicate);
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    type Memory = Frame;
    impl Frame {
        fn for_test(id: u32, width: usize) -> Self {
            let surface = td_draw::Surface::new(width, 2, Default::default()).unwrap();
            Frame::new(id, Layout::frame(surface).unwrap())
        }
    }

    impl FrameBuffer for Frame {
        type File = u32;
        fn attach_file(frame: Frame, file: u32) -> Self {
            assert_eq!(file, frame.id);
            frame
        }
        fn frame(&self) -> &Frame {
            self
        }
        fn parts(&mut self) -> (&mut BufferState, &u32) {
            (&mut self.state, &self.id)
        }
    }

    #[test]
    fn zero_writes_exact_ranges_and_stops_on_failure() {
        let mut writes = Vec::new();
        let block = 64 * 1024;
        for (size, fail, expected) in [
            (0, false, &[][..]),
            (block, false, &[(0, block)]),
            (block * 2 + 3, true, &[(0, block), (65536, block)]),
            (
                block * 2 + 3,
                false,
                &[(0, block), (65536, block), (131072, 3)],
            ),
        ] {
            writes.clear();
            let result = zero(size, |offset, bytes| {
                assert!(bytes.iter().all(|b| *b == 0));
                writes.push((offset, bytes.len()));
                if fail && offset != 0 {
                    Err(7)
                } else {
                    Ok(())
                }
            });
            assert_eq!(result, if fail { Err(7) } else { Ok(()) });
            assert_eq!(writes, expected);
        }
    }

    #[test]
    fn protocol_releases_validate_the_slot_and_finish_its_scrub_before_delivery() {
        use crate::client::{EventStream, Handled, Kind, Protocol, Request};
        struct Quiet;
        impl EventStream for Quiet {
            type Right = ();
            fn request(&mut self, _: Request<'_>) -> Result<(), String> {
                Err(String::new())
            }
            fn pop_right(&mut self) -> Option<()> {
                None
            }
            fn keymap(_: (), _: u32, _: u32) -> Result<td_keyboard::keyboard::Keymap, String> {
                Err(String::new())
            }
        }
        let storage = td_alloc::Alloc::UNLIMITED;
        let none = td_alloc::Alloc::new(0);
        assert!(Protocol::<bool, Memory>::new_in(&none).is_err());
        let mut protocol = Protocol::<bool, Memory>::new_in(&storage).unwrap();
        let id = protocol.objects.allocate(Kind::Buffer).unwrap();
        let mut release = crate::wire::Message {
            object: id,
            opcode: 0,
            payload: Vec::new(),
        };
        assert!(!protocol.needs_descriptor_in(&none, &release).unwrap());
        let mut cleared = Vec::new();
        let mut zero = |file: &u32, size| {
            cleared.push((*file, size));
            Ok(())
        };
        assert_eq!(
            protocol
                .handle_in(&storage, &release, 0, &mut Quiet, &mut zero)
                .unwrap_err(),
            "missing buffer"
        );
        let mut buffer = Memory::for_test(id, 2);
        buffer.state.submit(1, || Ok::<_, ()>(())).unwrap();
        protocol.frames.buffers.push(buffer);
        protocol.frames.scrub(|_, _| Err(())).unwrap();
        release.payload.push(1);
        assert!(protocol
            .handle_in(&storage, &release, 0, &mut Quiet, &mut zero)
            .is_err());
        release.payload.clear();
        let delivery = protocol
            .handle_in(&none, &release, 0, &mut Quiet, &mut zero)
            .unwrap();
        assert!(matches!(delivery.event, Handled::Done));
        assert!(!delivery.show_cursor);
        assert_eq!(
            protocol
                .handle_in(&storage, &release, 0, &mut Quiet, &mut zero)
                .unwrap_err(),
            "duplicate buffer release"
        );
        assert_eq!(cleared, [(id, 16)]);
    }

    #[test]
    fn close_retries_only_remaining_scrubs_even_without_releases() {
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut frames = Frames::<Memory>::new_in(&storage).unwrap();
        for id in 10..13 {
            let mut buffer = Memory::for_test(id, 2);
            buffer.state.submit(1, || Ok::<_, ()>(())).unwrap();
            frames.buffers.push(buffer);
        }
        frames.scrub(|_, _| Err(())).unwrap();
        let mut cleared = Vec::new();
        let result = frames.close(|id, _| {
            cleared.push(*id);
            if *id == 11 {
                Ok(())
            } else {
                Err(*id)
            }
        });
        assert_eq!(result, Err(10));
        assert!(frames.presentation.closed);
        assert_eq!(cleared, [10, 11, 12]);
        frames
            .close(|id, _| {
                cleared.push(*id);
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(cleared, [10, 11, 12, 10, 12]);
        frames.close(|_, _| Err(())).unwrap();
    }

    #[test]
    fn cursor_recovery_never_retries_a_partial_publication() {
        use crate::present::{CursorOutput, Retry};
        #[derive(Default)]
        struct Cursor {
            retry: Retry<u64>,
            opens: usize,
            sent: usize,
            recovered: usize,
            cleaned: usize,
        }
        impl Output<u32> for Cursor {
            type Error = ();
            fn due(&self) -> bool {
                true
            }
            fn backing(&mut self, _: usize) -> Result<u32, ()> {
                self.opens += 1;
                if self.opens == 1 {
                    Err(())
                } else {
                    Ok(8)
                }
            }
            fn write(&mut self, _: &u32, _: u64, _: &[u8]) -> Result<(), ()> {
                Ok(())
            }
            fn written(&mut self) {
                self.retry.clear();
            }
            fn recover(&mut self, state: &Presentation, _: ()) -> Result<(), String> {
                assert!(state.may_retry());
                self.recovered += 1;
                self.retry.defer(|_| 5);
                Ok(())
            }
            fn send(&mut self, _: u32, _: u16, _: &[u32], _: Option<&u32>) -> Result<(), String> {
                self.sent += 1;
                if self.sent == 2 {
                    Err("send".into())
                } else {
                    Ok(())
                }
            }
        }
        impl CursorOutput<u32> for Cursor {
            type Deadline = u64;
            fn retry(&mut self) -> &mut Retry<u64> {
                &mut self.retry
            }
            fn cleanup(&mut self) {
                self.cleaned += 1;
            }
        }
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut protocol = crate::client::Protocol::<bool, Memory>::new_in(&storage).unwrap();
        let mut output = Cursor::default();
        protocol.frames.presentation.retry_live_pools = true;
        protocol.frames.presentation.presented = Some(10);
        protocol.seat.pointer = Some(5);
        protocol.surface.argb = true;
        protocol
            .show_cursor_in(&storage, || 1, &mut output)
            .unwrap();
        assert_eq!(output.cleaned, 1);
        protocol.seat.enter = Some(9);
        for now in [2, 4] {
            protocol
                .show_cursor_in(&storage, || now, &mut output)
                .unwrap();
        }
        assert_eq!((output.opens, output.sent, output.recovered), (1, 0, 1));
        assert_eq!(
            protocol
                .show_cursor_in(&storage, || 5, &mut output)
                .unwrap_err(),
            "send"
        );
        assert_eq!((output.opens, output.sent, output.recovered), (2, 2, 1));
        assert!(!output.retry.pending());
        assert!(protocol.cursor_image.is_none());
    }

    #[test]
    fn a_full_pool_does_no_work_until_release_and_then_reuses_storage() {
        #[derive(Default)]
        struct Sink {
            deferred: bool,
            full: bool,
            recovered: u32,
            submitted: u32,
            opened: u32,
            written: u32,
            sent: u32,
        }
        impl FrameOutput<u32> for Sink {
            fn describe(&mut self, id: u32, text: &str) -> Result<(), String> {
                assert_eq!((id, text), (52, "frame"));
                Err("description".into())
            }
            fn submitted(&mut self) {
                self.submitted += 1;
            }
            fn invalid(&self, reason: &'static str) -> String {
                reason.into()
            }
        }
        impl Output<u32> for Sink {
            fn recover(&mut self, state: &Presentation, _: ()) -> Result<(), String> {
                self.recovered += 1;
                if state.presented.is_some() {
                    Ok(())
                } else {
                    Err("startup".into())
                }
            }
            type Error = ();
            fn due(&self) -> bool {
                !self.deferred
            }
            fn backing(&mut self, size: usize) -> Result<u32, ()> {
                assert_eq!(size, 16);
                if self.full {
                    return Err(());
                }
                self.opened += 1;
                Ok(11 + (self.opened - 1) * 3)
            }
            fn write(&mut self, _: &u32, _: u64, _: &[u8]) -> Result<(), ()> {
                Ok(())
            }
            fn written(&mut self) {
                self.written += 1;
            }
            fn send(&mut self, _: u32, _: u16, _: &[u32], _: Option<&u32>) -> Result<(), String> {
                self.sent += 1;
                Ok(())
            }
        }
        let storage = td_alloc::Alloc::UNLIMITED;
        assert!(Frames::<Memory>::new_in(&td_alloc::Alloc::new(0)).is_err());
        let mut frames = Frames::<Memory>::new_in(&storage).unwrap();
        let mut objects = Objects::<bool>::default();
        let mut sink = Sink::default();
        let mut painted = 0;
        let request = FrameRequest {
            extent: (2, 2),
            geometry: (2, 2),
            xrgb: true,
            description: None,
        };
        let mut try_blocked =
            |frames: &mut Frames<Memory>, sink: &mut Sink, request: FrameRequest| {
                frames.present_in(
                    &storage,
                    &mut objects,
                    request,
                    |_, _, _| Err("unexpected paint".into()),
                    sink,
                )
            };
        assert!(try_blocked(
            &mut frames,
            &mut sink,
            FrameRequest {
                geometry: (0, 2),
                ..request
            }
        )
        .is_err());
        assert!(!try_blocked(&mut frames, &mut sink, request).unwrap());
        frames.presentation.configured = true;
        assert!(!try_blocked(
            &mut frames,
            &mut sink,
            FrameRequest {
                xrgb: false,
                ..request
            }
        )
        .unwrap());
        sink.deferred = true;
        assert!(!try_blocked(&mut frames, &mut sink, request).unwrap());
        sink.deferred = false;
        sink.full = true;
        assert_eq!(
            try_blocked(&mut frames, &mut sink, request).unwrap_err(),
            "startup"
        );
        sink.full = false;
        assert_eq!((sink.submitted, sink.recovered), (0, 1));
        assert_eq!((sink.opened, sink.sent), (0, 0));
        for turn in 0..5 {
            if turn == 1 {
                sink.full = true;
                assert_eq!(
                    frames.present_in(
                        &storage,
                        &mut objects,
                        request,
                        |_, _, _| Err(String::new()),
                        &mut sink
                    ),
                    Ok(false)
                );
                sink.full = false;
                assert_eq!((sink.submitted, sink.recovered), (1, 2));
            }
            if turn == 4 {
                frames.release(11, |_, _| Ok::<_, ()>(())).unwrap();
            }
            let submitted = frames
                .present_in(
                    &storage,
                    &mut objects,
                    request,
                    |_, _, text| {
                        assert!(text.is_none());
                        painted += 1;
                        Ok(td_draw::Changed::All)
                    },
                    &mut sink,
                )
                .unwrap();
            assert_eq!(submitted, turn != 3);
            if submitted {
                let id = frames.presentation.callback.unwrap();
                frames.presentation.complete(&mut objects, id).unwrap();
            }
        }
        assert_eq!(
            (sink.opened, painted, sink.written, sink.sent),
            (3, 4, 4, 29)
        );
        assert_eq!((sink.submitted, sink.recovered), (4, 2));
        assert_eq!(frames.presentation.presented, Some(11));
        frames.release(11, |_, _| Ok::<_, ()>(())).unwrap();
        let result = frames.present_in(
            &storage,
            &mut objects,
            FrameRequest {
                description: Some(52),
                ..request
            },
            |_, _, text| {
                use core::fmt::Write;
                text.unwrap().write_str("frame").unwrap();
                Ok(td_draw::Changed::All)
            },
            &mut sink,
        );
        assert_eq!(result, Err("description".into()));
        assert_eq!(sink.submitted, 4);
        assert!(frames.presentation.callback.is_none());
        assert!(!frames.buffers().first().unwrap().state().busy());
    }

    #[test]
    fn refused_slot_storage_sends_nothing_and_leaves_ids_free() {
        let mut presentation = Presentation::default();
        let mut objects = Objects::<bool>::default();
        let mut buffers: Vec<Memory> = Vec::new();
        let written = Written {
            buffers: &mut buffers,
            frame: 1,
            target: Target::Fresh(11),
            layout: Memory::for_test(11, 2).layout,
            bands: None,
        };
        let mut sent = 0;
        assert!(written
            .submit_in(
                &td_alloc::Alloc::new(0),
                &mut objects,
                &mut presentation,
                Geometry::new(2, 2).unwrap(),
                |_, _, _, _| {
                    sent += 1;
                    Ok(())
                }
            )
            .is_err());
        assert_eq!(sent, 0);
        assert_eq!(objects.get(10), Some(crate::client::Kind::Free));
    }

    #[test]
    fn only_a_complete_commit_attaches_the_written_buffer_and_arms_the_callback() {
        let storage = td_alloc::Alloc::UNLIMITED;
        let geometry = Geometry::new(2, 2).unwrap();
        for fail in 1..=9 {
            let mut presentation = Presentation::default();
            let mut buffers: Vec<Memory> = td_alloc::with_capacity_in(&storage, 3).unwrap();
            let mut objects = Objects::<bool>::default();
            let written = Written {
                buffers: &mut buffers,
                frame: 9,
                target: Target::Fresh(11),
                layout: Memory::for_test(11, 2).layout,
                bands: None,
            };
            let mut count = 0;
            let sent = written.submit_in(
                &storage,
                &mut objects,
                &mut presentation,
                geometry,
                |_, _, _, file| {
                    count += 1;
                    assert_eq!(file.is_some(), count == 1);
                    if count == fail {
                        Err(String::new())
                    } else {
                        Ok(())
                    }
                },
            );
            assert_eq!(count, fail.min(8));
            assert_eq!(sent.is_ok(), fail == 9);
            assert_eq!(buffers.len(), usize::from(fail > 3));
            if let Some(buffer) = buffers.first() {
                assert_eq!(buffer.state.held(), Some(9));
                assert_eq!(buffer.state.busy(), fail == 9);
            }
            assert_eq!(presentation.presented, (fail == 9).then_some(11));
            assert_eq!(presentation.callback, (fail == 9).then_some(12));
        }
    }

    #[test]
    fn a_partial_update_forces_a_full_repaint_and_a_full_rewrite() {
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut repaint = td_draw::Repaint::default();
        let surface = td_draw::Surface::new(2, 4, Default::default()).unwrap();
        let layout = Layout::frame(surface).unwrap();
        let plan = || FramePlan {
            surface,
            layout,
            reusable: Some(0),
        };
        let mut buffers = td_std::vec![Memory {
            id: 10,
            layout,
            state: BufferState::default(),
        }];
        let first = plan()
            .paint_in(
                &storage,
                &mut repaint,
                &mut buffers,
                None,
                |pixels, held| {
                    assert!(!held);
                    pixels.fill(1);
                    Ok(td_draw::Changed::All)
                },
                |_, _, _| Ok::<_, ()>(()),
            )
            .unwrap()
            .frame;
        let buffer = buffers.first_mut().unwrap();
        buffer.state.submit(first, || Ok::<_, ()>(())).unwrap();
        buffer.state.release(|| Ok::<_, ()>(())).unwrap();
        let mut offsets = Vec::new();
        let result = plan().paint_in(
            &storage,
            &mut repaint,
            &mut buffers,
            None,
            |_, held| {
                assert!(held);
                Ok(td_draw::Changed::Rows(td_std::vec![0..1, 3..4]))
            },
            |_, offset, _| {
                offsets.push(offset);
                if offset == 0 {
                    Ok(())
                } else {
                    Err(9)
                }
            },
        );
        assert!(matches!(
            result,
            Err(FrameError::Update(td_draw::UpdateError::Write(9)))
        ));
        assert_eq!(offsets, [0, 24]);
        assert_eq!(buffers.first().unwrap().state.held(), None);
        let mut runs = Vec::new();
        plan()
            .paint_in(
                &storage,
                &mut repaint,
                &mut buffers,
                None,
                |_, held| {
                    assert!(!held);
                    Ok(td_draw::Changed::Rows(Vec::new()))
                },
                |_, offset, rows| {
                    runs.push((offset, rows.len()));
                    Ok::<_, ()>(())
                },
            )
            .unwrap();
        assert_eq!(runs, [(0, 32)]);
    }

    #[test]
    fn replacement_preserves_pool_order_and_skips_unavailable_buffers() {
        use crate::client::Kind;
        let mut buffers = Vec::new();
        let mut objects = Objects::<bool>::default();
        for width in 1..=3 {
            buffers.push(Memory::for_test(
                objects.allocate(Kind::Buffer).unwrap(),
                width,
            ));
        }
        let mut requests = Vec::new();
        let mut send = |id, op, words: &[u32]| {
            requests.push((id, op, words.len()));
            Ok(())
        };
        let none = td_alloc::Alloc::new(0);
        let first = buffers.first_mut().unwrap();
        first.state.submit(1, || Ok::<_, ()>(())).unwrap();
        let plan = prepare_in(&none, &mut objects, &mut buffers, 3, 2, &mut send)
            .unwrap()
            .unwrap();
        assert_eq!(plan.reusable, Some(2));
        let plan = prepare_in(&none, &mut objects, &mut buffers, 1, 2, &mut send)
            .unwrap()
            .unwrap();
        assert_eq!(plan.reusable, None);
        assert_eq!(plan.layout.bytes(), 8);
        assert_eq!(requests, [(11, 0, 0)]);
        assert_eq!(objects.get(11), Some(Kind::RetiredBuffer));
        assert!(buffers.iter().map(FrameBuffer::id).eq([10, 12]));
    }

    #[test]
    fn replacing_the_first_slot_does_not_swap_the_two_survivors() {
        let mut buffers = Vec::new();
        let mut objects = Objects::<bool>::default();
        for width in 1..=3 {
            let id = objects.allocate(crate::client::Kind::Buffer).unwrap();
            buffers.push(Memory::for_test(id, width));
        }
        let plan = prepare_in(
            &td_alloc::Alloc::new(0),
            &mut objects,
            &mut buffers,
            4,
            2,
            |id, _, _| {
                assert_eq!(id, 10);
                Ok(())
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(plan.reusable, None);
        assert!(buffers.iter().map(FrameBuffer::id).eq([11, 12]));
    }

    #[test]
    fn scrub_visits_every_released_file_and_defers_busy_storage() {
        let mut buffers = [
            Memory::for_test(10, 1),
            Memory::for_test(11, 2),
            Memory::for_test(12, 3),
        ];
        let [_, busy, _] = &mut buffers;
        busy.state.submit(1, || Ok::<_, ()>(())).unwrap();
        let mut zeros = td_std::vec::Vec::new();
        let result = scrub(
            &mut td_draw::Repaint::default(),
            &mut buffers,
            |id, bytes| {
                zeros.push((*id, bytes));
                Err(*id)
            },
        );
        assert_eq!(result, Err(10));
        assert_eq!(zeros, [(10, 8), (12, 24)]);
        assert!(buffers
            .iter()
            .all(|b| !b.state.available() && b.state.held().is_none()));
        assert_eq!(
            release(&mut buffers, 11, |id, bytes| {
                zeros.push((*id, bytes));
                Ok::<_, ()>(())
            }),
            Ok(())
        );
        assert_eq!(zeros.last(), Some(&(11, 16)));
        assert_eq!(
            release(&mut buffers, 11, |_, _| Err(())),
            Err(ReleaseError::Duplicate)
        );
        assert_eq!(
            release(&mut buffers, 15, |_, _| Err(())),
            Err(ReleaseError::Missing)
        );
        assert_eq!(buffers.iter().filter(|b| b.state.available()).count(), 1);
    }
}
