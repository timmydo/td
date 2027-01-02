//! Where a frame goes.
//!
//! `Framebuffer` was the only answer, and three of its properties had become
//! the renderer's: one implicit output, a `write(2)`-able device, and a
//! `paint` that returned when the pixels were on glass. None survives KMS
//! (applications/hardware-rendering.md), and the third is the expensive one to discover
//! late — a caller that reads "paint returned" as "the frame is visible" is
//! correct against fbdev and wrong against a page flip, and nothing in the
//! type would have said so.
//!
//! So scanout sits behind `OutputBackend`, and `paint` is defined as SUBMIT.
//! `Submission` is how a backend says which of the two it did.

use crate::buffer::DamageRegion;
use crate::scene::{Scene, SurfaceKey};

pub(crate) const REFRESH_HZ: u16 = 60;

/// A format a backend can put on glass, as a DRM fourcc.
///
/// Deliberately NOT `wl_shm`'s enumerant namespace, where XRGB8888 is 1 and
/// ARGB8888 is 0. Those describe what a client may hand td to COPY; these
/// describe what hardware may scan out, and they are the numbers KMS and
/// `zwp_linux_dmabuf_v1` both speak. The moment a client can name a format td
/// did not copy, the two namespaces have to be separate types or one of them
/// is silently reinterpreted as the other — which is the same mistake
/// `buffer.rs`'s `pixel_is_opaque` exists to prevent one layer down.
///
/// A newtype rather than an alias, because an alias would provide exactly no
/// separation: `SHM_XRGB8888` is a `u32` too, and the compiler would accept
/// one wherever the other belongs — the mix-up this type exists to name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fourcc(u32);

impl Fourcc {
    /// The four characters, in the order the code names them.
    pub fn code(self) -> [u8; 4] {
        self.0.to_le_bytes()
    }

    /// The number DRM and `zwp_linux_dmabuf_v1` carry, for diagnostics.
    pub const fn value(self) -> u32 {
        self.0
    }

    /// Any number as a fourcc, for tests that must name one td does not.
    #[cfg(test)]
    pub(crate) fn from_value(value: u32) -> Fourcc {
        Fourcc(value)
    }
}

/// `DRM_FORMAT_XRGB8888` — `fourcc_code('X', 'R', '2', '4')`.
pub const DRM_FORMAT_XRGB8888: Fourcc = Fourcc(0x3432_5258);

/// `DRM_FORMAT_ARGB8888` — `fourcc_code('A', 'R', '2', '4')`: XRGB8888's
/// layout with the fourth byte honoured as alpha.
pub const DRM_FORMAT_ARGB8888: Fourcc = Fourcc(0x3432_5241);

/// What the caller knows about what changed since the last frame. Copied
/// once a paint, so a region is carried by value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Damage {
    /// Only the status strip changed since the last successful paint.
    /// The software backends retain that frame in their render target.
    StatusBar,
    /// The caller does not know. A backend that can discover it cheaply may —
    /// fbdev compares its own shadow copy — and one that cannot must treat
    /// this as the whole output rather than as nothing.
    Unknown,
    /// Everything changed, or what the backend believes the device holds
    /// cannot be trusted. A tiling command is the caller's reason: it is what
    /// an operator reaches for when the screen looks wrong, so it repairs
    /// pixels the compositor did not write and its shadow copy cannot see.
    Whole,
    /// The frame differs from the one last handed to `present` only inside
    /// these output rectangles, as a clipped paint (`paint_clipped`) leaves
    /// it. A backend may copy just them.
    Region(DamageRegion),
}

/// One output's dimensions in pixels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutputDimensions {
    pub width: usize,
    pub height: usize,
}

/// The bytes a frame is rendered into, with the geometry describing them.
///
/// `stride` is the TARGET's, not the output's: a dumb buffer's pitch is the
/// kernel's to choose and need not be `width * 4`, exactly as fbdev's need
/// not be. Callers get it from here rather than from the output, because it
/// is a property of the memory and not of the screen.
pub struct FrameTarget<'a> {
    pub pixels: &'a mut [u8],
    pub width: usize,
    pub height: usize,
    pub stride: usize,
}

/// Bytes a backend already holds, read-only, with the geometry describing
/// them. The read side of `FrameTarget`: what the readbacks below compare,
/// so they belong to no one backend.
#[derive(Clone, Copy)]
pub struct FrameView<'a> {
    pub pixels: &'a [u8],
    pub width: usize,
    pub height: usize,
    pub stride: usize,
}

impl FrameView<'_> {
    /// The view, if its geometry describes its bytes: a non-empty frame, a
    /// pitch that holds a row, and rows that fit. The readbacks slice by
    /// this geometry, so a backend's view is checked rather than trusted.
    fn checked(self) -> Result<Self, String> {
        let row = self.width.checked_mul(4).ok_or("frame view row overflow")?;
        let rows = self
            .stride
            .checked_mul(self.height)
            .ok_or("frame view size overflow")?;
        if self.width == 0 || self.height == 0 || self.stride < row || rows > self.pixels.len() {
            return Err(format!(
                "frame view {}x{} at stride {} does not describe {} bytes",
                self.width,
                self.height,
                self.stride,
                self.pixels.len()
            ));
        }
        Ok(self)
    }
}

/// Which frame — minted when one is queued, compared when it completes.
///
/// This is the identity a completion is matched on. It is NOT invented
/// out of band: a nonblocking atomic commit takes a `u64 user_data` and the
/// kernel copies it into the completion event, so the correlation channel is
/// the ABI's and this newtype is what keeps it from being a bare integer that
/// any other number could be passed as.
///
/// A backend mints these; nothing else may. That is why there is no
/// `From<u64>`: a value arriving from the kernel is turned back into one by
/// `from_cookie` only where a completion event is parsed, and a `FrameId`
/// appearing anywhere else came from a backend that queued a frame.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FrameId(u64);

impl FrameId {
    /// The first frame a backend queues.
    ///
    /// One rather than zero, because zero is what an uninitialised `user_data`
    /// reads as. A completion carrying zero should be distinguishable from a
    /// completion for the first frame, and starting at one is the whole cost
    /// of that.
    pub const FIRST: FrameId = FrameId(1);

    /// The next frame's id.
    ///
    /// Wrapping rather than checked: a `u64` at sixty frames a second wraps
    /// after about ten billion years, so the overflow branch could never be
    /// taken and a `Result` here would be a lie the caller has to handle.
    pub const fn next(self) -> FrameId {
        FrameId(self.0.wrapping_add(1))
    }

    /// This id as the `u64` the kernel carries.
    pub fn cookie(self) -> u64 {
        self.0
    }

    /// Rebuild an id from a completion's `user_data`.
    ///
    /// Called only where a completion event has been parsed:
    /// `FlipEvents::next`. That is what makes the paragraph above a property
    /// rather than a wish.
    pub fn from_cookie(cookie: u64) -> FrameId {
        FrameId(cookie)
    }
}

/// What `present` did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Submission {
    /// The pixels are on glass. fbdev's write returned and there is no later
    /// moment for it to report.
    Presented,
    /// Submitted, and not yet visible. Completion arrives later as
    /// `OutputEvent::Presented` carrying THE SAME `FrameId`. No caller may
    /// read this as pixels on glass, which is the whole reason the two are
    /// distinguished before either backend that needs the distinction exists.
    ///
    /// The id is what makes the pair usable rather than merely present: a
    /// caller with two frames in flight can tell which completion is which,
    /// instead of assuming completions arrive in the order frames were
    /// queued.
    Queued(FrameId),
}

/// Something the backend originates rather than something a caller asked for.
///
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputEvent {
    /// The submission that answered `Queued` with this id reached the screen.
    Presented(FrameId),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ResetState {
    #[default]
    Clear,
    Repaint,
    InProgress,
}

/// A cursor plane's size in pixels, as td uses it: the driver's, capped at
/// the largest cursor td draws. Every image shown on it is padded to it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CursorPlaneSize {
    pub width: usize,
    pub height: usize,
}

/// An image for the cursor plane: `height` rows of `width` pixels, each
/// blue, green, red and alpha, tightly packed. Alpha is premultiplied, as a
/// `wl_shm` ARGB8888 buffer's is.
#[derive(Clone, Copy, Debug)]
pub struct CursorImage<'a> {
    pub pixels: &'a [u8],
    pub width: usize,
    pub height: usize,
    /// The fourth byte is padding, as in XRGB8888: shown opaque.
    pub opaque: bool,
    /// The pixel of the image the pointer sits on.
    pub hotspot: (i64, i64),
}

/// A cursor change staged for the next commit. Only an image or a move
/// waits for the frame clock: a clear is never put off.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StagedCursor {
    Nothing,
    Clear,
    Image,
}

/// What became of a cursor request the plane took.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorUpdate {
    /// Staged for the next commit.
    Staged,
    /// Not taken yet: the image buffers are both on glass or in flight.
    Deferred,
}

/// Why the cursor plane did not take a request. `Copy`, so a refusal on
/// the pointer's path allocates nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorFault {
    /// This backend has no cursor plane.
    Absent,
    /// The image is larger than the plane, or its bytes do not describe it.
    Image,
    /// The kernel refused the request; `errno` is 0 when it never answered
    /// one.
    Refused { operation: &'static str, errno: i32 },
}

impl std::fmt::Display for CursorFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            CursorFault::Absent => f.write_str("no cursor plane"),
            CursorFault::Image => f.write_str("the image does not fit the cursor plane"),
            CursorFault::Refused {
                operation,
                errno: 0,
            } => write!(f, "{operation} refused"),
            CursorFault::Refused { operation, errno } => write!(f, "{operation}: errno {errno}"),
        }
    }
}

/// Scanout, behind one interface.
pub trait OutputBackend {
    fn snapshot_spare(
        &mut self,
        _bytes: u64,
        _spare: Option<crate::drm::Snapshot>,
    ) -> Option<crate::drm::Snapshot> {
        None
    }

    /// Present only when the live compute backend was initialized.
    fn gpu_stats(&mut self) -> Option<&mut crate::gpu::Stats> {
        None
    }

    /// The output's size in pixels: what this backend scans out, what a
    /// frame is allocated at and what a client is told. One output, upright,
    /// at scale 1.
    fn dimensions(&self) -> OutputDimensions;

    /// The formats this backend can scan out. applications/hardware-rendering.md's rule is that
    /// nothing here may be advertised to a CLIENT until a linear CPU composition fallback exists;
    /// what a backend can put on glass and what td is willing to accept from a client are separate
    /// questions, and this answers the first one only.
    fn supported_formats(&self) -> &[Fourcc];

    /// The row pitch the next `begin_frame` target will carry, at least
    /// `width * 4` and so never zero. A property of this backend's memory,
    /// not of the output: a dumb buffer's pitch is the kernel's to choose.
    /// It is asked for ahead of a frame only by what pre-renders one at the
    /// exact target geometry, the trusted prompt.
    fn target_stride(&self) -> usize;

    /// The bytes the device is known to hold, or `None` while that is not
    /// established: before the first submission completes, and across a
    /// failed one, and while a submission is queued. The public capture and
    /// the application observer read only this, and only each row's
    /// visible `width * 4` bytes: row padding is never compared or captured,
    /// so a backend need not keep it in any particular state.
    fn completed(&self) -> Option<FrameView<'_>>;

    /// A reset invalidates even a queued frame. Its completion still
    /// retires the submission but leaves `completed` empty until repair.
    fn poll_reset(&mut self, _recovering: bool) -> Result<ResetState, String> {
        Ok(ResetState::Clear)
    }

    /// A test's way back to the concrete backend it built, for the fault
    /// hooks that are that backend's own rather than the trait's.
    #[cfg(test)]
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;

    /// Prepare a frame and hand back the bytes to render into. They hold
    /// what the last paint left, a whole frame after a successful one,
    /// while the output keeps its size: a status paint and a clipped paint
    /// redraw only part of them.
    fn begin_frame(&mut self, damage: Damage) -> Result<FrameTarget<'_>, String>;

    /// SUBMIT the frame prepared by the last `begin_frame`. Not "the pixels
    /// are now visible": the return value says which of the two happened.
    fn present(&mut self) -> Result<Submission, String>;

    /// The frame this backend answered `Queued(frame)` for reached the
    /// screen. Told, not asked: completions arrive on a descriptor the
    /// backend does not read, from a thread of their own, because a flip
    /// drained only from a repaint is never observed on an idle screen.
    /// A backend that queues nothing refuses every call.
    fn frame_presented(&mut self, frame: FrameId) -> Result<(), String>;

    /// A superseded flip can still report its cookie, but only the
    /// replacement modeset can establish the new front.
    fn replacing_primary(&self) -> bool {
        false
    }

    /// The frame queued as `frame` never completed. Put it on glass some
    /// other way, so the output stops waiting on an event that did not
    /// come; the completion that may still arrive afterwards is stale.
    fn recover_stalled_frame(&mut self, frame: FrameId) -> Result<(), String>;

    /// How long without physical input before the runtime turns this
    /// display off, or `None` for never. Only a backend that can sleep
    /// answers one.
    fn idle_sleep(&self) -> Option<std::time::Duration> {
        None
    }

    /// Turn the display off, answering whether this backend can. Asleep, the
    /// next `present` lights it again with the frame it presents; the
    /// runtime presents nothing until it means to wake it.
    fn sleep_display(&mut self) -> Result<bool, String> {
        Ok(false)
    }

    /// The cursor plane the pointer may be shown on, if this backend drives
    /// one. Cursor requests are STAGED: the next commit carries them, the
    /// next frame's `present` or, with no frame to make, `commit_cursor`.
    fn cursor_plane(&self) -> Option<CursorPlaneSize> {
        None
    }

    /// Stage `image` on the cursor plane with its top-left pixel at
    /// `corner` in output pixels, which may lie partly or wholly off the
    /// output. `Deferred` when no image buffer is free while a commit is in
    /// flight: nothing changed, and the caller asks again once it lands.
    fn show_cursor(
        &mut self,
        _image: CursorImage<'_>,
        _corner: (i64, i64),
    ) -> Result<CursorUpdate, CursorFault> {
        Err(CursorFault::Absent)
    }

    /// Stage the image last staged at `corner`.
    fn move_cursor(&mut self, _corner: (i64, i64)) -> Result<CursorUpdate, CursorFault> {
        Err(CursorFault::Absent)
    }

    /// Stage the cursor plane clear. A backend without one has nothing to
    /// hide.
    fn hide_cursor(&mut self) {}

    /// Commit a staged cursor change alone, when nothing is in flight and
    /// no frame is about to carry it, answering the commit's `FrameId`: it
    /// is in flight like a frame and completes like one. `None` when there
    /// is nothing to commit, or the plane refused it, which
    /// `take_cursor_fault` then reports.
    fn commit_cursor(&mut self) -> Option<FrameId> {
        None
    }

    /// The cursor plane refused a staged change a commit carried, once: the
    /// commit went ahead without it, and the plane takes no new image.
    fn take_cursor_fault(&mut self) -> Option<CursorFault> {
        None
    }

    /// Whether what the cursor plane shows is what was last staged: on
    /// glass, not still staged or in flight. Cursor evidence waits for it.
    fn cursor_settled(&self) -> bool {
        true
    }

    /// What cursor change is staged that `commit_cursor` would commit.
    fn staged_cursor(&self) -> StagedCursor {
        StagedCursor::Nothing
    }

    /// Did the accepted flip actually carry the staged cursor change?
    fn queued_cursor_change(&self) -> bool {
        false
    }

    /// How often the output's vblank comes, when the mode says simply; the
    /// frame clock's period. None leaves cursor changes committed at once.
    fn refresh_period(&self) -> Option<std::time::Duration> {
        None
    }

    /// Render `scene` into this backend's target and submit it.
    ///
    /// Named `paint` because that is what every caller has always called it,
    /// and returning `Submission` because submit is all it can honestly
    /// promise.
    fn paint(&mut self, scene: &Scene, damage: Damage) -> Result<Submission, String> {
        self.paint_cpu(scene, damage)
    }

    fn paint_cpu(&mut self, scene: &Scene, damage: Damage) -> Result<Submission, String> {
        let target = self.begin_frame(damage)?;
        if damage == Damage::StatusBar {
            scene.render_status(target.pixels, target.width, target.height, target.stride)?;
        } else {
            scene.render_display(target.pixels, target.width, target.height, target.stride)?;
        }
        self.present()
    }

    /// `paint` of a frame target that still holds the last paint, redrawing
    /// only `damage` (`Scene::render_clipped`). The result is the same frame
    /// a full render gives, and differs from the last only inside `damage`,
    /// which the backend is told. A scene that allows no clip is painted
    /// whole.
    fn paint_clipped(
        &mut self,
        scene: &Scene,
        damage: &DamageRegion,
    ) -> Result<Submission, String> {
        self.paint_clipped_cpu(scene, damage)
    }

    fn paint_clipped_cpu(
        &mut self,
        scene: &Scene,
        damage: &DamageRegion,
    ) -> Result<Submission, String> {
        if !scene.clip_allowed() {
            return self.paint_cpu(scene, Damage::Unknown);
        }
        let target = self.begin_frame(Damage::Region(*damage))?;
        scene.render_clipped(
            target.pixels,
            target.width,
            target.height,
            target.stride,
            damage,
        )?;
        self.present()
    }
}

/// Only completed bytes that match a public-scene render may be captured.
/// In particular, neither a failed write nor private attention pixels can be
/// relabeled as a public frame by the caller. `comparison` is the caller's
/// scratch frame, kept across captures so it is allocated once.
pub(crate) fn completed_public_ppm(
    completed: Option<FrameView<'_>>,
    comparison: &mut Vec<u8>,
    scene: &Scene,
    stamp: crate::headless::OutputStamp,
) -> Result<Vec<u8>, String> {
    let completed = completed
        .ok_or("output completion is not established")?
        .checked()?;
    fit(
        comparison,
        completed.pixels.len(),
        "reserve public capture comparison",
    )?;
    scene.render(
        comparison,
        completed.width,
        completed.height,
        completed.stride,
    );
    // Visible bytes only: the renderer never writes row padding, and what a
    // backend's padding holds is not part of the picture.
    let visible = completed
        .width
        .checked_mul(4)
        .ok_or("capture row overflow")?;
    let rows = comparison
        .chunks_exact(completed.stride)
        .zip(completed.pixels.chunks_exact(completed.stride))
        .take(completed.height);
    for (rendered, held) in rows {
        if rendered.get(..visible) != held.get(..visible) {
            return Err("completed output does not match the public scene".into());
        }
    }
    let pixels = completed
        .width
        .checked_mul(completed.height)
        .and_then(|n| n.checked_mul(3))
        .ok_or("capture byte count overflow")?;
    let header = format!(
        "P6\n# td-output-v1 {}\n{} {}\n255\n",
        stamp.record(),
        completed.width,
        completed.height
    );
    let length = pixels
        .checked_add(header.len())
        .ok_or("capture size overflow")?;
    let mut ppm = Vec::new();
    ppm.try_reserve_exact(length)
        .map_err(|_| "reserve public capture")?;
    ppm.extend_from_slice(header.as_bytes());
    let row_bytes = completed
        .width
        .checked_mul(4)
        .ok_or("capture row overflow")?;
    for row in completed
        .pixels
        .chunks_exact(completed.stride)
        .take(completed.height)
    {
        let row = row.get(..row_bytes).ok_or("capture row is truncated")?;
        for [blue, green, red, _] in row.as_chunks::<4>().0 {
            ppm.extend_from_slice(&[*red, *green, *blue]);
        }
    }
    if ppm.len() != length {
        return Err("capture frame is truncated".into());
    }
    Ok(ppm)
}

/// Exact final-output pixels attributable to `surface`. Re-rendering with
/// only that surface omitted makes hidden, clipped and occluded pixels
/// disappear from the count while leaving its descendants in place.
pub(crate) fn surface_rgb_pixel_counts(
    composed: FrameView<'_>,
    comparison: &mut Vec<u8>,
    scene: &Scene,
    surface: SurfaceKey,
    rgbs: [[u8; 3]; 2],
) -> Result<[usize; 2], String> {
    if scene.private_screen() {
        return Ok([0; 2]);
    }
    let composed = composed.checked()?;
    fit(
        comparison,
        composed.pixels.len(),
        "reserve application comparison frame",
    )?;
    scene.render_omitting(
        comparison,
        composed.width,
        composed.height,
        composed.stride,
        Some(surface),
    );
    Ok(attributed_rgb_counts(composed, comparison, rgbs))
}

/// Resize the caller's scratch frame to exactly `length` without a
/// panicking allocation. It changes size only when the frame does.
fn fit(scratch: &mut Vec<u8>, length: usize, what: &str) -> Result<(), String> {
    if scratch.len() != length {
        let additional = length.saturating_sub(scratch.len());
        scratch
            .try_reserve_exact(additional)
            .map_err(|_| what.to_string())?;
        scratch.resize(length, 0);
    }
    Ok(())
}

pub(crate) fn attributed_rgb_counts(
    rendered: FrameView<'_>,
    omitted: &[u8],
    rgbs: [[u8; 3]; 2],
) -> [usize; 2] {
    let mut counts = [0usize; 2];
    if rendered.stride == 0 {
        return counts;
    }
    let visible = rendered.width.saturating_mul(4);
    for (rendered_row, omitted_row) in rendered
        .pixels
        .chunks(rendered.stride)
        .zip(omitted.chunks(rendered.stride))
        .take(rendered.height)
    {
        let (Some(rendered_pixels), Some(omitted_pixels)) =
            (rendered_row.get(..visible), omitted_row.get(..visible))
        else {
            return [0; 2];
        };
        for (pixel, without) in rendered_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(omitted_pixels.as_chunks::<4>().0)
        {
            if pixel == without {
                continue;
            }
            let [blue, green, red, _] = pixel;
            let rgb = [*red, *green, *blue];
            for (index, expected) in rgbs.iter().enumerate() {
                if rgb == *expected {
                    if let Some(count) = counts.get_mut(index) {
                        *count = count.saturating_add(1);
                    }
                }
            }
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn application_color_counts_exclude_stride_padding() {
        let rendered = [
            0xff, 0x00, 0xff, 0, 0x00, 0xff, 0x00, 0, 0x00, 0xff, 0x00, 0,
        ];
        let mut omitted = [0u8; 12];
        let colors = [[0xff, 0x00, 0xff], [0x00, 0xff, 0x00]];
        let view = FrameView {
            pixels: &rendered,
            width: 2,
            height: 1,
            stride: 12,
        };
        assert_eq!(attributed_rgb_counts(view, &omitted, colors), [1, 1]);
        omitted[4..8].copy_from_slice(&rendered[4..8]);
        assert_eq!(attributed_rgb_counts(view, &omitted, colors), [1, 0]);
    }

    const STAMP: crate::headless::OutputStamp = crate::headless::OutputStamp {
        session: 7,
        output: 1,
    };

    #[test]
    fn a_view_whose_geometry_does_not_describe_its_bytes_is_refused_not_sliced() {
        let bytes = [0u8; 64];
        let view = |width, height, stride| FrameView {
            pixels: &bytes,
            width,
            height,
            stride,
        };
        for (width, height, stride) in [(0, 4, 16), (4, 0, 16), (4, 4, 0), (4, 4, 12), (4, 5, 16)] {
            let bad = view(width, height, stride);
            assert!(
                completed_public_ppm(Some(bad), &mut Vec::new(), &Scene::new(), STAMP).is_err()
            );
            let key = SurfaceKey {
                client: 1,
                object: 1,
            };
            let counts =
                surface_rgb_pixel_counts(bad, &mut Vec::new(), &Scene::new(), key, [[0; 3]; 2]);
            assert!(counts.is_err());
        }
        assert!(view(4, 4, 16).checked().is_ok());
        assert_eq!(
            attributed_rgb_counts(view(4, 4, 0), &bytes, [[0; 3]; 2]),
            [0; 2]
        );
    }

    /// Row padding is not the picture: a backend whose padding holds
    /// anything still captures, and a changed visible byte still refuses.
    #[test]
    fn a_public_capture_compares_visible_bytes_and_ignores_row_padding() {
        let (width, height, stride) = (4, 3, 24);
        let scene = Scene::new();
        let mut clean = vec![0u8; stride * height];
        scene.render(&mut clean, width, height, stride);
        let mut padded = clean.clone();
        for row in padded.chunks_exact_mut(stride) {
            row[width * 4..].fill(0xaa);
        }
        let capture = |pixels: &[u8]| {
            let view = FrameView {
                pixels,
                width,
                height,
                stride,
            };
            completed_public_ppm(Some(view), &mut Vec::new(), &scene, STAMP)
        };
        let expected = capture(&clean).unwrap();
        assert_eq!(capture(&padded).unwrap(), expected);
        padded[stride + 1] ^= 0xff;
        assert!(capture(&padded).is_err());
    }

    /// The comparison renders follow the scene's one answer for where the
    /// pointer is: a frame painted for the cursor plane, without it, is the
    /// public scene, and one with the pointer drawn is not.
    #[test]
    fn a_capture_compares_against_the_frame_painted_for_the_cursor_plane() {
        let (width, height, stride) = (80, 60, 320);
        let mut scene = Scene::new();
        scene.move_pointer(40, 40, width, height);
        let mut drawn = vec![0u8; stride * height];
        scene
            .render_display(&mut drawn, width, height, stride)
            .unwrap();
        scene.set_cursor_plane(Some(CursorPlaneSize {
            width: 64,
            height: 64,
        }));
        let mut planed = vec![0u8; stride * height];
        scene
            .render_display(&mut planed, width, height, stride)
            .unwrap();
        assert_ne!(drawn, planed, "the plane's frame still draws the pointer");
        let capture = |pixels: &[u8]| {
            let view = FrameView {
                pixels,
                width,
                height,
                stride,
            };
            completed_public_ppm(Some(view), &mut Vec::new(), &scene, STAMP)
        };
        assert!(capture(&planed).is_ok());
        assert!(capture(&drawn).is_err());
    }

    #[test]
    fn a_mismatched_trusted_raster_never_reaches_present() {
        use crate::authority::consent::{Operation, Request, Role};
        struct Backend {
            frame: Vec<u8>,
            width: usize,
            presents: usize,
        }
        impl OutputBackend for Backend {
            fn dimensions(&self) -> OutputDimensions {
                OutputDimensions {
                    width: 800,
                    height: 600,
                }
            }
            fn supported_formats(&self) -> &[Fourcc] {
                &[DRM_FORMAT_XRGB8888]
            }
            fn begin_frame(&mut self, _: Damage) -> Result<FrameTarget<'_>, String> {
                Ok(FrameTarget {
                    pixels: &mut self.frame,
                    width: self.width,
                    height: 600,
                    stride: 3200,
                })
            }
            fn target_stride(&self) -> usize {
                3200
            }
            fn completed(&self) -> Option<FrameView<'_>> {
                None
            }
            fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
                self
            }
            fn present(&mut self) -> Result<Submission, String> {
                self.presents += 1;
                Ok(Submission::Presented)
            }
            fn frame_presented(&mut self, _: FrameId) -> Result<(), String> {
                Err("this backend queues nothing".into())
            }
            fn recover_stalled_frame(&mut self, _: FrameId) -> Result<(), String> {
                Err("this backend queues nothing".into())
            }
        }
        let request = Request::new(
            [1; 32],
            1000,
            Operation::Unlock {
                role: Role::Primary,
            },
        )
        .unwrap();
        let mut scene = Scene::new();
        scene.set_attention(true);
        scene
            .prepare_attention_request(request.clone(), 800, 600, 3200)
            .unwrap();
        for (width, length) in [
            (799, 3200 * 600),
            (800, 3200 * 600 + 4096),
            (800, 3200 * 600 - 1),
        ] {
            let mut backend = Backend {
                frame: vec![0; length],
                width,
                presents: 0,
            };
            assert!(backend.paint(&scene, Damage::Whole).is_err());
            assert_eq!(backend.presents, 0);
        }
        let mut backend = Backend {
            frame: vec![0; 3200 * 600],
            width: 800,
            presents: 0,
        };
        assert_eq!(
            backend.paint(&scene, Damage::Whole).unwrap(),
            Submission::Presented
        );
        let prepared = crate::attention::Prepared::new(request, 800, 600, 3200).unwrap();
        let mut expected = vec![0; backend.frame.len()];
        assert!(prepared.paint(&mut expected, 800, 600, 3200));
        assert_eq!(backend.frame, expected);
        assert_eq!(backend.presents, 1);
    }

    /// Zero is what an uninitialised `user_data` reads as, so the first id a
    /// backend mints must not be zero — a completion carrying zero has to be
    /// distinguishable from a completion for the first frame.
    #[test]
    fn the_first_frame_id_is_not_zero() {
        assert_eq!(FrameId::FIRST.cookie(), 1);
    }

    /// Ids advance, and the cookie is what advances with them.
    #[test]
    fn frame_ids_advance_and_round_trip_through_a_cookie() {
        let first = FrameId::FIRST;
        let second = first.next();
        assert_ne!(first, second);
        assert!(second > first);
        assert_eq!(FrameId::from_cookie(second.cookie()), second);
    }

    /// The trait is the seam, so it has to be usable as one. A second backend
    /// that cannot be held behind a `dyn` would make every caller generic
    /// over which one it has, which is the coupling the split removes.
    #[test]
    fn the_backend_is_object_safe() {
        fn _accepts(_: &mut dyn OutputBackend) {}
    }

    #[test]
    fn each_fourcc_is_the_four_characters_it_names() {
        assert_eq!(&DRM_FORMAT_XRGB8888.code(), b"XR24");
        assert_eq!(&DRM_FORMAT_ARGB8888.code(), b"AR24");
    }
}
