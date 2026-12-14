//! Driven requests with the toolkit's process-wide pinned face.
use crate::raster::{self, Composition, Surface};
use td_widgets::driven;
pub use td_widgets::driven::{
    bound, check, fnv1a64, help, text, text_in, Binding, BindingError, Controller, CustomReply,
    Fnv1a64, Frame, Input, Outcome, Payload, PointerPhase, StateReply, StateWriter, TextScratch,
    ARGUMENTS, KEY_BYTES, PAGE_BYTES, VERBS, WHEEL_LIMIT,
};

/// One request over the generic verbs, answered as `control` frames it.
/// A consumer's replay and socket both hand their payloads here.
pub fn request<C: Controller>(controller: &mut C, input: &[u8]) -> String {
    let mut out = String::new();
    request_into(controller, input, &mut out);
    out
}

/// Replace the previous reply, reusing its storage even for refusals.
pub fn request_into<C: Controller>(controller: &mut C, input: &[u8], out: &mut String) {
    Scratch::default().request_into(controller, input, out);
}

/// Retains readback capacity for one session. Drop it to release the buffers.
#[derive(Default)]
pub struct Scratch(driven::Scratch);

impl Scratch {
    pub fn request_into<C: Controller>(
        &mut self,
        controller: &mut C,
        input: &[u8],
        out: &mut String,
    ) {
        self.0
            .request_into(controller, input, out, crate::pinned_face::bitmap);
    }
}

/// Paints the composition into a fresh buffer through the pinned face.
pub fn paint(composition: &dyn Composition) -> Result<Frame, raster::Error> {
    let admission = td_alloc::Alloc::UNLIMITED;
    paint_in(&admission, composition)
}

/// Paints through the pinned cell face with one reservation for the frame's
/// pixels. The RGB result reuses the XRGB allocation.
pub fn paint_in(
    admission: &dyn td_alloc::Reservations,
    composition: &dyn Composition,
) -> Result<Frame, raster::Error> {
    driven::paint_in(admission, composition, crate::pinned_face::bitmap)
}

/// Pixel storage for successive captures through the pinned bitmap face.
#[derive(Default)]
pub struct FrameScratch {
    buffer: td_draw::FrameScratch,
}

impl FrameScratch {
    /// Paint over black and borrow the tight RGB rows until the next capture.
    pub fn capture(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        composition: &dyn Composition,
    ) -> Result<(Surface, &[u8]), raster::Error> {
        self.buffer
            .capture(admission, composition, crate::pinned_face::bitmap)
    }
}
