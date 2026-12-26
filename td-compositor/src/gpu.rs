//! Per-output compute bookkeeping. No GPU device or KMS access.
use crate::buffer::DamageRegion;
#[cfg(test)]
use crate::buffer::{DamageRect, DmabufBuffer, Opacity, Surface};
#[cfg(test)]
use crate::ledger::LeaseToken;
use crate::output::Damage;
#[cfg(test)]
use std::sync::Arc;
use td_gpu::frames::Slot;
#[cfg(test)]
use td_gpu::frames::{Action, Failure, Flip, Frames, Job, Poll, Recovery, Reset};
use td_gpu::scene::Rect;
#[cfg(test)]
use td_gpu::scene::{Layer, Scene, Step};
#[cfg(test)]
use td_gpu::{Blit, Target};

/// Cumulative work on one output. Taking two snapshots needs no reset
/// and does not compete with another observer.
#[derive(Default, Clone, Copy)]
pub(crate) struct Stats {
    pub disabled: bool,
    pub gpu_flips: u64,
    pub cpu_flips: u64,
    pub submitted: u64,
    pub queued: u64,
    pub fallback: u64,
    pub late: u64,
    pub busy: u64,
    pub upload_bytes: u64,
    pub shm_fill_bytes: u64,
    pub shm_reuse_bytes: u64,
    pub dmabuf_reuse_bytes: u64,
    pub dmabuf_layers: u64,
    pub upload_us: u64,
    pub submit_us: u64,
    pub wait_us: u64,
    pub helper_gpu: u64,
    pub direct: u64,
    pub direct_bytes: u64,
    pub gpu_repairs: u64,
    pub helper_jobs: u64,
    pub helper_us: u64,
    pub lock_us: u64,
    pub landed: u64,
    pub read_bytes: u64,
    pub read_us: u64,
}

impl Stats {
    pub fn fields(&self) -> impl Iterator<Item = (&'static str, u64)> {
        [
            ("disabled", u64::from(self.disabled)),
            ("gpu_flips", self.gpu_flips),
            ("cpu_flips", self.cpu_flips),
            ("submitted", self.submitted),
            ("queued", self.queued),
            ("fallback", self.fallback),
            ("late", self.late),
            ("busy", self.busy),
            ("upload_bytes", self.upload_bytes),
            ("shm_fill_bytes", self.shm_fill_bytes),
            ("shm_reuse_bytes", self.shm_reuse_bytes),
            ("dmabuf_reuse_bytes", self.dmabuf_reuse_bytes),
            ("dmabuf_layers", self.dmabuf_layers),
            ("upload_us", self.upload_us),
            ("submit_us", self.submit_us),
            ("wait_us", self.wait_us),
            ("helper_gpu", self.helper_gpu),
            ("helper_jobs", self.helper_jobs),
            ("helper_us", self.helper_us),
            ("lock_us", self.lock_us),
            ("landed", self.landed),
            ("read_bytes", self.read_bytes),
            ("read_us", self.read_us),
            ("direct", self.direct),
            ("direct_bytes", self.direct_bytes),
            ("gpu_repairs", self.gpu_repairs),
        ]
        .into_iter()
    }
}

impl std::fmt::Display for Stats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (name, value) in self.fields() {
            writeln!(f, "{name}={value}")?;
        }
        Ok(())
    }
}

pub(crate) fn add_time(total: &mut u64, duration: std::time::Duration) {
    *total = total.saturating_add(u64::try_from(duration.as_micros()).unwrap_or(u64::MAX));
}

/// Keep one per pair of private slots. Recreate on a mode change.
pub struct Repairs {
    width: u16,
    height: u16,
    first: Option<DamageRegion>,
    second: Option<DamageRegion>,
}

impl Repairs {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            first: None,
            second: None,
        }
    }

    fn owed(&mut self, slot: Slot) -> &mut Option<DamageRegion> {
        match slot {
            Slot::First => &mut self.first,
            Slot::Second => &mut self.second,
        }
    }

    /// Include changes shown by the CPU and changes while work is in flight.
    pub fn record(&mut self, damage: Damage) {
        let region = match damage {
            Damage::Region(r) => Some(r.clipped(self.width.into(), self.height.into())),
            Damage::StatusBar => Some(DamageRegion::whole(
                self.width.into(),
                usize::from(self.height).min(crate::bar::BAR_HEIGHT),
            )),
            Damage::Unknown | Damage::Whole => None,
        };
        for slot in [&mut self.first, &mut self.second] {
            DamageRegion::accrue(slot, region.as_ref());
        }
    }

    pub fn invalidate(&mut self, slot: Slot) {
        *self.owed(slot) = None;
    }

    pub fn invalidate_all(&mut self) {
        self.first = None;
        self.second = None;
    }

    /// Clear only the changes handed off by a successful submission.
    /// A failed sender can have touched storage. Repaint the slot fully.
    /// Polling never clears damage accumulated since this call.
    pub fn submit<T, E>(
        &mut self,
        slot: Slot,
        send: impl FnOnce(Rect) -> Result<T, E>,
    ) -> Option<Result<T, E>> {
        let (width, height) = (self.width, self.height);
        if width == 0 || height == 0 {
            return None;
        }
        let owed = self.owed(slot);
        let area = match owed {
            None => Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            Some(region) => {
                let bounds = region
                    .rects()
                    .iter()
                    .copied()
                    .reduce(|a, b| a.bounding(&b))?;
                // Only rectangles clipped to the u16 output entered the region.
                Rect {
                    x: bounds.x0 as i32,
                    y: bounds.y0 as i32,
                    width: (bounds.x1 - bounds.x0) as u16,
                    height: (bounds.y1 - bounds.y0) as u16,
                }
            }
        };
        let sent = send(area);
        *owed = sent.is_ok().then(DamageRegion::default);
        Some(sent)
    }

    /// Trusted CPU drawing dirties only the slot it lands on.
    #[cfg(test)]
    pub fn drawn(&mut self, slot: Slot, region: &DamageRegion) {
        let region = region.clipped(self.width.into(), self.height.into());
        DamageRegion::accrue(self.owed(slot), Some(&region));
    }
}

/// Trusted placements in stacking order. Resident addresses belong to
/// the compositor's mapping of this surface's entire linear dmabuf.
/// Stable storage is a private copy or placeholder of the same geometry.
#[cfg(test)]
pub struct Client<'a> {
    pub surface: &'a Surface,
    pub x: i32,
    pub y: i32,
    pub resident: Option<u64>,
    pub stable: Option<(Target, Blit)>,
}

#[cfg(test)]
struct Read {
    _buffer: Arc<DmabufBuffer>,
    _token: Arc<LeaseToken>,
}

/// One per output. The owner keeps the mappings and command storage
/// until the corresponding job retires, including on shutdown.
#[cfg(test)]
pub struct Composition<const N: usize> {
    frames: Frames,
    repairs: Repairs,
    reads: [Option<Read>; N],
}

#[cfg(test)]
impl<const N: usize> Composition<N> {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            frames: Frames::default(),
            repairs: Repairs::new(width, height),
            reads: [const { None }; N],
        }
    }
    pub fn record(&mut self, damage: Damage) {
        self.repairs.record(damage);
    }

    /// Use only pre-resident input and output storage. No blocking waits
    /// or imports in send. Failure::Refused guarantees no work was sent.
    pub fn submit(
        &mut self,
        clients: &[Client<'_>],
        layers: &mut [Layer],
        send: impl FnOnce(Slot, Rect, &[Layer]) -> Result<u64, Failure>,
    ) -> Result<Job, Action> {
        self.checked_submit(
            clients,
            layers,
            |buf| crate::server::read_fence(buf).is_ok_and(|f| crate::fence::ready_for_read(&f)),
            send,
        )
    }

    fn checked_submit(
        &mut self,
        clients: &[Client<'_>],
        layers: &mut [Layer],
        mut ready: impl FnMut(&DmabufBuffer) -> bool,
        send: impl FnOnce(Slot, Rect, &[Layer]) -> Result<u64, Failure>,
    ) -> Result<Job, Action> {
        let Self {
            frames,
            repairs,
            reads,
        } = self;
        let mut clean = false;
        let result = frames.submit(|slot| {
            let mut retry = DamageRegion::default();
            let result = repairs
                .submit(slot, |rect| {
                    let layers = layers.get_mut(..clients.len()).ok_or(Failure::Refused)?;
                    let mut pins = reads.iter_mut();
                    for (client, layer) in clients.iter().zip(layers.iter_mut()) {
                        let surface = client.surface;
                        let width = u16::try_from(surface.width()).map_err(|_| Failure::Refused)?;
                        let height =
                            u16::try_from(surface.height()).map_err(|_| Failure::Refused)?;
                        let readable = client.resident.zip(surface.held_dmabuf()).and_then(
                            |(base, (buffer, token))| {
                                let token = token?;
                                ready(&buffer).then_some((base, buffer, token))
                            },
                        );
                        let (source, mode) = if let Some((base, buffer, token)) = readable {
                            let (_, offset, pitch) =
                                buffer.linear_plane().ok_or(Failure::Refused)?;
                            let offset = u64::from(offset);
                            let target = Target {
                                base: base.checked_add(offset).ok_or(Failure::Refused)?,
                                bytes: (buffer.charge().device_bytes() as u64)
                                    .checked_sub(offset)
                                    .ok_or(Failure::Refused)?,
                                pitch,
                                width,
                                height,
                            };
                            *pins.next().ok_or(Failure::Refused)? = Some(Read {
                                _buffer: buffer,
                                _token: token,
                            });
                            let mode = match surface.opacity() {
                                Opacity::Opaque => Blit::Copy,
                                Opacity::Alpha => Blit::Over,
                            };
                            (target, mode)
                        } else {
                            let (stable, mode) = client.stable.ok_or(Failure::Refused)?;
                            if (stable.width, stable.height) != (width, height) {
                                return Err(Failure::Refused);
                            }
                            if surface.is_dmabuf() {
                                retry.add(DamageRect::from_request(
                                    client.x,
                                    client.y,
                                    width.into(),
                                    height.into(),
                                ));
                            }
                            (stable, mode)
                        };
                        *layer = Layer {
                            source,
                            x: client.x,
                            y: client.y,
                            mode,
                        };
                    }
                    send(slot, rect, layers)
                })
                .unwrap_or_else(|| {
                    clean = true;
                    Err(Failure::Refused)
                });
            repairs.drawn(slot, &retry);
            result
        });
        if clean {
            return Err(Action::Ignore);
        }
        if let Err(action) = result {
            self.finish(action);
        }
        result
    }

    fn finish(&mut self, action: Action) {
        match action {
            Action::Cpu | Action::Retired | Action::Display(_) => self.reads.fill_with(|| None),
            Action::Recover(_) | Action::Disabled => self.repairs.invalidate_all(),
            Action::Ignore | Action::Late | Action::Wait => {}
        }
    }

    /// The callback returns all pixels changed by trusted drawing.
    pub fn poll(
        &mut self,
        job: Job,
        result: Poll,
        missed: bool,
        queue: impl FnOnce(Slot) -> Result<(Flip, DamageRegion), Failure>,
    ) -> Action {
        let action = self.frames.poll(job, result, missed, |slot| {
            // Compute retired before this callback. Even an ambiguous
            // KMS outcome can only keep the output slot busy.
            self.reads.fill_with(|| None);
            let (flip, touched) = queue(slot)?;
            self.repairs.drawn(slot, &touched);
            Ok(flip)
        });
        if matches!(action, Action::Cpu | Action::Retired | Action::Late) {
            self.repairs.invalidate(job.slot());
        }
        self.finish(action);
        action
    }
    pub fn flipped(&mut self, job: Job) -> bool {
        self.frames.flipped(job)
    }
    pub fn rendering(&self) -> bool {
        self.frames.rendering()
    }
    pub fn idle_front(&self) -> Option<Slot> {
        self.frames.idle_front()
    }
    pub fn cpu_presented(&mut self) {
        self.frames.cpu_presented();
    }
    pub fn reset(&mut self, cause: Reset) -> Action {
        self.repairs.invalidate_all();
        self.frames.reset(cause)
    }
    pub fn retired_onto_cpu(&mut self, recovery: Recovery) -> bool {
        if !self.frames.retired_onto_cpu(recovery) {
            return false;
        }
        self.reads.fill_with(|| None);
        true
    }
    pub fn rebuilt(&mut self, recovery: Recovery) -> bool {
        self.frames.rebuilt(recovery)
    }
    pub fn disable(&mut self) -> Action {
        self.frames.disable()
    }
}

/// Bind the same pair of disjoint, private allocations for the lifetime
/// of this output. The command and program allocations are separate.
#[cfg(test)]
pub struct Output<const N: usize> {
    composition: Composition<N>,
    first: Scene,
    second: Target,
}
#[cfg(test)]
pub struct Scratch<'a> {
    pub layers: &'a mut [Layer],
    pub steps: &'a mut [Step],
    pub commands: &'a mut [u32],
}
#[cfg(test)]
impl<const N: usize> Output<N> {
    pub fn new(first: Scene, second: Target) -> Option<Self> {
        let a = first.output;
        let b = second;
        if (a.width, a.height) != (b.width, b.height)
            || (a.base < b.base.checked_add(b.bytes)? && b.base < a.base.checked_add(a.bytes)?)
        {
            return None;
        }
        let second_scene = Scene { output: b, ..first };
        // Empty damage still validates the output and the program span.
        let empty = Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        first.plan(empty, &[], &mut []).ok()?;
        second_scene.plan(empty, &[], &mut []).ok()?;
        Some(Self {
            composition: Composition::new(a.width, a.height),
            first,
            second,
        })
    }

    pub fn record(&mut self, damage: Damage) {
        self.composition.record(damage);
    }
    pub fn poll(
        &mut self,
        job: Job,
        result: Poll,
        missed: bool,
        queue: impl FnOnce(Slot) -> Result<(Flip, DamageRegion), Failure>,
    ) -> Action {
        self.composition.poll(job, result, missed, queue)
    }
    pub fn flipped(&mut self, job: Job) -> bool {
        self.composition.flipped(job)
    }
    pub fn rendering(&self) -> bool {
        self.composition.rendering()
    }
    pub fn idle_front(&self) -> Option<Slot> {
        self.composition.idle_front()
    }
    pub fn cpu_presented(&mut self) {
        self.composition.cpu_presented();
    }
    pub fn reset(&mut self, cause: Reset) -> Action {
        self.composition.reset(cause)
    }
    pub fn retired_onto_cpu(&mut self, r: Recovery) -> bool {
        self.composition.retired_onto_cpu(r)
    }
    pub fn rebuilt(&mut self, r: Recovery) -> bool {
        self.composition.rebuilt(r)
    }
    pub fn disable(&mut self) -> Action {
        self.composition.disable()
    }

    /// The sender copies the entire prefix into resident IB storage and
    /// returns a single fence. No partial frame can reach the sender.
    pub fn render(
        &mut self,
        clients: &[Client<'_>],
        scratch: Scratch<'_>,
        send: impl FnOnce(Slot, &[u32]) -> Result<u64, Failure>,
    ) -> Result<Job, Action> {
        let Scratch {
            layers,
            steps,
            commands,
        } = scratch;
        self.composition
            .submit(clients, layers, |slot, rect, layers| {
                let scene = match slot {
                    Slot::First => self.first,
                    Slot::Second => Scene {
                        output: self.second,
                        ..self.first
                    },
                };
                let plan = scene
                    .plan(rect, layers, steps)
                    .map_err(|_| Failure::Refused)?;
                let words = td_gpu::batch::encode(plan, commands).map_err(|_| Failure::Refused)?;
                if words.is_empty() {
                    return Err(Failure::Refused);
                }
                send(slot, words)
            })
    }
}

pub const COMPUTE_CODE: u64 = 8 << 30;

struct Solid {
    start: usize,
    rows: usize,
    color: [u8; 4],
}

/// A blank stretch of a terminal or page can be a single dispatch.
/// Compare every pixel, including X. A missed opportunity is harmless.
fn solid_band(layer: &crate::scene::ClientRect<'_>, budget: &mut usize) -> Option<Solid> {
    const MIN_BYTES: usize = 256 * 1024;
    let surface = layer.surface;
    let (w, h) = layer.size;
    let (sx, sy) = layer.source;
    let row = w.checked_mul(4)?;
    let bytes = row.checked_mul(h)?;
    if bytes < MIN_BYTES
        || w < 256
        || surface.is_dmabuf()
        || surface.opacity() != crate::buffer::Opacity::Opaque
        || sx.checked_add(w)? > surface.width()
        || sy.checked_add(h)? > surface.height()
    {
        return None;
    }
    *budget = budget.checked_sub(bytes)?;
    let stride = surface.width().checked_mul(4)?;
    let first = sy.checked_mul(stride)?.checked_add(sx.checked_mul(4)?)?;
    let pixels = surface.linear_bytes()?.get(first..)?;
    let line = |i: usize| pixels.get(i.checked_mul(stride)?..)?.get(..row);
    let mut best = None;
    let mut start = 0usize;
    let mut needed = MIN_BYTES.div_ceil(row);
    while let Some(mut end) = start.checked_add(needed).filter(|&end| end <= h) {
        let color: [u8; 4] = line(end - 1)?.get(..4)?.try_into().ok()?;
        let matches = |i| {
            let line = line(i)?;
            Some(line.get(..4)? == color && line.get(4..)? == line.get(..row - 4)?)
        };
        // A mismatch rules out every start up to and including that row.
        // Dense text generally costs one row check per minimum band.
        let mut first = end;
        while first > start && matches(first - 1)? {
            first -= 1;
        }
        if first != start {
            start = first;
            continue;
        }
        while end < h && matches(end)? {
            end += 1;
        }
        let rows = end - start;
        best = Some(Solid { start, rows, color });
        needed = rows.checked_add(1)?;
        start = end;
    }
    best
}

const STEPS: usize = 24;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Packed {
    version: u64,
    start: usize,
    source: (usize, usize),
    size: (usize, usize),
}

impl Packed {
    fn subcrop(self, current: Self) -> Option<(td_gpu::Target, usize)> {
        if self.version != current.version || self.start != current.start {
            return None;
        }
        let x = current.source.0.checked_sub(self.source.0)?;
        let y = current.source.1.checked_sub(self.source.1)?;
        if x.checked_add(current.size.0)? > self.size.0
            || y.checked_add(current.size.1)? > self.size.1
        {
            return None;
        }
        let pitch = self.size.0.checked_mul(4)?;
        let end = self.start.checked_add(pitch.checked_mul(self.size.1)?)?;
        let first = self
            .start
            .checked_add(y.checked_mul(pitch)?)?
            .checked_add(x.checked_mul(4)?)?;
        let src = td_gpu::Target {
            base: COMPUTE_CODE.checked_add(first as u64)?,
            bytes: end.checked_sub(first)? as u64,
            pitch: u32::try_from(pitch).ok()?,
            width: u16::try_from(current.size.0).ok()?,
            height: u16::try_from(current.size.1).ok()?,
        };
        Some((src, end))
    }
}

/// Describes only the immediately preceding contents of this private
/// staging object. No client memory or buffer lifetime is retained.
#[derive(Default)]
pub(crate) struct Resident {
    packed: [Option<Packed>; STEPS],
    pub sources: [bool; 4],
}

/// Pack stable client crops and public text strips after the code and IB.
pub(crate) struct Batch<'a> {
    arena: &'a mut [u8],
    previous: Option<&'a Resident>,
    saved: Resident,
    padded: bool,
    used: usize,
    output: td_gpu::Target,
    steps: [td_gpu::scene::Step; STEPS],
    count: usize,
}

impl<'a> Batch<'a> {
    pub fn new(arena: &'a mut [u8], output: td_gpu::Target) -> Self {
        Self {
            arena,
            previous: None,
            saved: Resident::default(),
            padded: false,
            used: 8192,
            output,
            steps: std::array::from_fn(|_| td_gpu::scene::Step::Unused),
            count: 0,
        }
    }

    /// Retry without decorations or split layers on staging exhaustion.
    pub fn compose(
        arena: &mut [u8],
        output: td_gpu::Target,
        frame: &mut [u8],
        scene: &crate::scene::Scene,
        area: Rect,
        stats: &mut Stats,
        resident: &mut Resident,
    ) -> Option<(u32, crate::scene::Foreground)> {
        use crate::scene::{Paint, Stage};
        let target = (
            usize::from(output.width),
            usize::from(output.height),
            output.pitch as usize,
        );
        for desktop in [true, false] {
            let mut scan = if desktop {
                arena.len().saturating_sub(8192)
            } else {
                0
            };
            // A failed attempt may have overwritten any earlier crop.
            let previous = std::mem::take(resident);
            let mut batch = Batch::new(arena, output);
            batch.previous = Some(&previous);
            let mut expanded = false;
            let fg = scene.stage_clients(
                frame,
                target,
                area,
                &mut Stage {
                    desktop,
                    draw: &mut |part| match part {
                        Paint::Client(layer) => {
                            if scan != 0 && !layer.surface.is_dmabuf() {
                                let start = std::time::Instant::now();
                                let band = solid_band(&layer, &mut scan);
                                add_time(&mut stats.upload_us, start.elapsed());
                                if let Some(band) = band {
                                    expanded = true;
                                    return batch.split(layer, band, stats).is_some();
                                }
                            }
                            batch.stage(layer, stats).is_some()
                        }
                        Paint::Fill(rect, color) => {
                            expanded = true;
                            batch.fill(rect, color).is_some()
                        }
                        Paint::Title(placement) => {
                            expanded = true;
                            batch.title(scene, placement).is_some()
                        }
                    },
                },
            );
            let Some(mut fg) = fg else {
                if expanded || batch.padded {
                    continue;
                }
                return None;
            };
            // A background fill alone can repair a newly empty desktop.
            if batch.count == 0 {
                return None;
            }
            if fg.bar && batch.bar(scene, false).is_some() {
                fg.bar = false;
            }
            let saved = std::mem::take(&mut batch.saved);
            let bytes = batch.encode()?;
            *resident = saved;
            return Some((bytes, fg));
        }
        None
    }

    fn title(
        &mut self,
        scene: &crate::scene::Scene,
        mut placement: crate::layout::Placement,
    ) -> Option<()> {
        let band = &mut placement.band;
        let (w, h) = (band.width, band.height);
        let pixels = self.blit((band.x, band.y), (w, h), crate::buffer::Opacity::Opaque)?;
        band.x = 0;
        band.y = 0;
        scene.draw_title(pixels, w, h, w * 4, &placement);
        Some(())
    }

    fn fill(&mut self, rect: crate::layout::Rect, [b, g, r, _]: [u8; 4]) -> Option<()> {
        let dst = self.destination((rect.x, rect.y), (rect.width, rect.height))?;
        let job = td_gpu::Chip::Gfx1103
            .fill(COMPUTE_CODE, dst, [r, g, b])
            .ok()?;
        self.program(0, job.program)?;
        *self.steps.get_mut(self.count)? = td_gpu::scene::Step::Fill(job);
        self.count += 1;
        Some(())
    }

    fn split(
        &mut self,
        layer: crate::scene::ClientRect<'_>,
        band: Solid,
        stats: &mut Stats,
    ) -> Option<()> {
        let (x, y) = layer.destination;
        let (sx, sy) = layer.source;
        let (width, height) = layer.size;
        let crop = |offset: usize, rows| {
            Some(crate::scene::ClientRect {
                surface: layer.surface,
                source: (sx, sy.checked_add(offset)?),
                destination: (x, y.checked_add(offset)?),
                size: (width, rows),
            })
        };
        if band.start > 0 {
            self.stage(crop(0, band.start)?, stats)?;
        }
        let rect = crate::layout::Rect {
            x,
            y: y.checked_add(band.start)?,
            width,
            height: band.rows,
        };
        self.fill(rect, band.color)?;
        stats.shm_fill_bytes = stats
            .shm_fill_bytes
            .saturating_add((width * band.rows * 4) as u64);
        let end = band.start.checked_add(band.rows)?;
        if end < height {
            self.stage(crop(end, height - end)?, stats)?;
        }
        Some(())
    }

    pub fn stage(&mut self, layer: crate::scene::ClientRect<'_>, stats: &mut Stats) -> Option<()> {
        let (w, h) = layer.size;
        let (sx, sy) = layer.source;
        let surface = layer.surface;
        if sx.checked_add(w)? > surface.width() || sy.checked_add(h)? > surface.height() {
            return None;
        }
        let first = sy
            .checked_mul(surface.width())?
            .checked_add(sx)?
            .checked_mul(4)?;
        let src_stride = surface.width().checked_mul(4)?;
        if let Some(image) = surface.gpu_snapshot() {
            let (slot, base) = image.location()?;
            let dst = self.destination(layer.destination, layer.size)?;
            let src = td_gpu::Target {
                base: base.checked_add(first as u64)?,
                bytes: image.pixels().len().checked_sub(first)? as u64,
                pitch: u32::try_from(src_stride).ok()?,
                ..dst
            };
            self.transfer(src, dst, surface.opacity())?;
            *self.saved.sources.get_mut(slot)? = true;
            stats.dmabuf_layers = stats.dmabuf_layers.saturating_add(1);
            stats.direct_bytes = stats.direct_bytes.saturating_add((w * h * 4) as u64);
            return Some(());
        }
        let pixels = surface.linear_bytes()?.get(first..)?;
        // Packing advances monotonically. An exact start match proves
        // that no earlier write in this batch touched these bytes.
        let key = surface.snapshot_version().map(|version| Packed {
            version,
            start: self.used,
            source: layer.source,
            size: layer.size,
        });
        let index = self.count;
        let changes = if surface.is_dmabuf() {
            key.and_then(|current| {
                let old = self.previous?.packed.get(index)?.as_ref()?;
                if old.start != current.start
                    || old.source != current.source
                    || old.size != current.size
                {
                    return None;
                }
                surface.changes_since(old.version)
            })
        } else {
            if let Some((old, src, end)) = key.and_then(|current| {
                let old = *self
                    .previous?
                    .packed
                    .iter()
                    .flatten()
                    .find(|p| p.start == self.used)?;
                let (src, end) = old.subcrop(current)?;
                (end <= self.arena.len()).then_some((old, src, end))
            }) {
                let dst = self.destination(layer.destination, layer.size)?;
                self.transfer(src, dst, surface.opacity())?;
                // Reserve even the hidden rows for the next wider repair.
                self.used = end;
                self.padded |= old.size != layer.size;
                *self.saved.packed.get_mut(index)? = Some(old);
                stats.shm_reuse_bytes = stats.shm_reuse_bytes.saturating_add((w * h * 4) as u64);
                return Some(());
            }
            None
        };
        *self.saved.packed.get_mut(index)? = key;
        let staged = self.blit(layer.destination, layer.size, surface.opacity())?;
        let row = w.checked_mul(4)?;
        let (cols, rows) = if let Some(rect) = changes {
            let local = |v: i64, origin: usize, limit: usize| {
                usize::try_from(v)
                    .unwrap_or(0)
                    .saturating_sub(origin)
                    .min(limit)
            };
            (
                local(rect.x0, sx, w)..local(rect.x1, sx, w),
                local(rect.y0, sy, h)..local(rect.y1, sy, h),
            )
        } else {
            (0..w, 0..h)
        };
        let uploaded = cols.len().checked_mul(4)?.checked_mul(rows.len())?;
        let reused = staged.len().checked_sub(uploaded)? as u64;
        if surface.is_dmabuf() {
            stats.dmabuf_layers = stats.dmabuf_layers.saturating_add(1);
            stats.dmabuf_reuse_bytes = stats.dmabuf_reuse_bytes.saturating_add(reused);
        } else {
            stats.shm_reuse_bytes = stats.shm_reuse_bytes.saturating_add(reused);
        }
        if uploaded == 0 {
            return Some(());
        }
        let started = std::time::Instant::now();
        if src_stride == row && cols.len() == w {
            let range = rows.start * row..rows.end * row;
            let src = pixels.get(range.start..range.end)?;
            staged.get_mut(range)?.copy_from_slice(src);
        } else {
            let left = cols.start * 4;
            let right = cols.end * 4;
            for y in rows {
                let offset = y.checked_mul(src_stride)?;
                let src = pixels.get(offset.checked_add(left)?..offset.checked_add(right)?)?;
                staged
                    .get_mut(y * row + left..y * row + right)?
                    .copy_from_slice(src);
            }
        }
        add_time(&mut stats.upload_us, started.elapsed());
        stats.upload_bytes = stats.upload_bytes.saturating_add(uploaded as u64);
        Some(())
    }

    pub fn bar(&mut self, scene: &crate::scene::Scene, strip_only: bool) -> Option<()> {
        let width = usize::from(self.output.width);
        let rows = usize::from(self.output.height).min(crate::bar::BAR_HEIGHT);
        let pixels = self.blit((0, 0), (width, rows), crate::buffer::Opacity::Opaque)?;
        scene.paint_strip(pixels, width, rows, width * 4, strip_only);
        Some(())
    }

    fn destination(
        &self,
        (x, y): (usize, usize),
        (w, h): (usize, usize),
    ) -> Option<td_gpu::Target> {
        if w == 0
            || h == 0
            || x.checked_add(w)? > usize::from(self.output.width)
            || y.checked_add(h)? > usize::from(self.output.height)
        {
            return None;
        }
        let width = u16::try_from(w).ok()?;
        let height = u16::try_from(h).ok()?;
        let offset = (y as u64)
            .checked_mul(u64::from(self.output.pitch))?
            .checked_add((x as u64).checked_mul(4)?)?;
        Some(td_gpu::Target {
            base: self.output.base.checked_add(offset)?,
            bytes: self.output.bytes.checked_sub(offset)?,
            width,
            height,
            pitch: self.output.pitch,
        })
    }

    fn blit(
        &mut self,
        position: (usize, usize),
        dimensions: (usize, usize),
        opacity: crate::buffer::Opacity,
    ) -> Option<&mut [u8]> {
        use td_gpu::Target;
        let dst = self.destination(position, dimensions)?;
        let row = u32::from(dst.width) * 4;
        let size = (row as usize).checked_mul(usize::from(dst.height))?;
        let end = self.used.checked_add(size)?;
        if end > self.arena.len() {
            return None;
        }
        let src = Target {
            base: COMPUTE_CODE.checked_add(self.used as u64)?,
            bytes: size as u64,
            pitch: row,
            width: dst.width,
            height: dst.height,
        };
        self.transfer(src, dst, opacity)?;
        let start = self.used;
        self.used = end;
        self.arena.get_mut(start..end)
    }

    fn transfer(
        &mut self,
        src: td_gpu::Target,
        dst: td_gpu::Target,
        opacity: crate::buffer::Opacity,
    ) -> Option<()> {
        use crate::buffer::Opacity;
        use td_gpu::{scene::Step, Blit, Chip};
        let (mode, slot) = match opacity {
            Opacity::Opaque => (Blit::Copy, 256),
            Opacity::Alpha => (Blit::Over, 512),
        };
        let job = Chip::Gfx1103
            .blit(COMPUTE_CODE + slot, src, dst, mode)
            .ok()?;
        self.program(slot as usize, job.program)?;
        *self.steps.get_mut(self.count)? = match mode {
            Blit::Copy => Step::Copy(job),
            Blit::Over => Step::Over(job),
        };
        self.count += 1;
        Some(())
    }

    fn program(&mut self, start: usize, program: &[u32]) -> Option<()> {
        let code = self.arena.get_mut(start..start.checked_add(256)?)?;
        let mut words = program.iter().copied();
        for out in code.as_chunks_mut::<4>().0 {
            *out = words.next().unwrap_or(0xbf9f_0000).to_le_bytes();
        }
        words.next().is_none().then_some(())
    }

    pub fn encode(self) -> Option<u32> {
        let mut commands = [0; 1024];
        let words = td_gpu::batch::encode(self.steps.get(..self.count)?, &mut commands).ok()?;
        if words.is_empty() {
            return None;
        }
        let dst = self.arena.get_mut(4096..8192)?;
        for (out, word) in dst.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *out = word.to_le_bytes();
        }
        Some(std::mem::size_of_val(words) as u32)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use super::*;

    use Slot::{First, Second};

    #[test]
    fn solid_search_matches_an_exhaustive_walk_on_clipped_rows() {
        const W: usize = 1024;
        const H: usize = 257;
        let mut pixels = [7, 13, 27, 0].repeat((W + 2) * (H + 2));
        for (y, row) in pixels
            .as_chunks_mut::<{ (W + 2) * 4 }>()
            .0
            .iter_mut()
            .enumerate()
        {
            *row.first_mut().unwrap() = 31;
            *row.last_mut().unwrap() = 32;
            if y == 1 || y == 66 || y == 158 {
                *row.get_mut(W * 4).unwrap() = 8;
            }
            if y >= 175 {
                row.get_mut(4..4 + W * 4).unwrap().fill(99);
            }
        }
        let surface =
            Surface::from_shm_pixels(W + 2, H + 2, pixels, crate::buffer::SHM_XRGB8888).unwrap();
        for start in [1, 2, 4, 65, 67, 150, 158, 159, 174, 175, 176] {
            for end in start..=H {
                let h = end - start + 1;
                let layer = crate::scene::ClientRect {
                    surface: &surface,
                    source: (1, start),
                    destination: (0, 0),
                    size: (W, h),
                };
                let mut budget = W * h * 4;
                let found = solid_band(&layer, &mut budget);
                let mut short = W * h * 4 - 1;
                assert!(solid_band(&layer, &mut short).is_none());
                let expected = [(2, 65), (67, 157), (159, 174), (175, H)]
                    .into_iter()
                    .map(|(first, last)| (end.min(last) + 1).saturating_sub(start.max(first)))
                    .filter(|&rows| rows >= 64)
                    .max();
                assert_eq!(found.map(|s| s.rows), expected, "{start}..={end}");
            }
        }
    }

    #[test]
    #[allow(clippy::indexing_slicing)]
    fn smaller_shm_repairs_keep_the_full_packed_pitch_and_extent() {
        use crate::buffer::SHM_ARGB8888;
        use crate::scene::ClientRect;
        let pixels: [u8; 120] = std::array::from_fn(|i| i as u8);
        let mut surface = Surface::from_shm_pixels(6, 5, pixels.into(), SHM_ARGB8888).unwrap();
        let mut arena = [0; 8192 + 80];
        let mut last = Resident::default();
        let output = Target {
            base: COMPUTE_CODE + (64 << 20),
            ..PRIVATE
        };
        let mut check =
            |surface: &Surface, source, size: (usize, usize), offset, pitch, uploaded, fill| {
                let mut batch = Batch::new(&mut arena, output);
                batch.previous = Some(&last);
                if fill {
                    batch
                        .fill(
                            crate::layout::Rect {
                                x: 0,
                                y: 0,
                                width: 4,
                                height: 4,
                            },
                            [0; 4],
                        )
                        .unwrap();
                }
                let mut stats = Stats::default();
                let layer = ClientRect {
                    surface,
                    source,
                    destination: (0, 0),
                    size,
                };
                let dst = batch.destination(layer.destination, size).unwrap();
                batch.stage(layer, &mut stats).unwrap();
                assert_eq!(stats.upload_bytes, uploaded);
                assert_eq!(
                    stats.shm_reuse_bytes,
                    (size.0 * size.1 * 4) as u64 - uploaded
                );
                let src = Target {
                    base: COMPUTE_CODE + 8192 + offset,
                    bytes: 80 - offset,
                    pitch,
                    ..dst
                };
                let expected = td_gpu::Chip::Gfx1103
                    .blit(COMPUTE_CODE + 512, src, dst, Blit::Over)
                    .unwrap();
                let td_gpu::scene::Step::Over(job) = &batch.steps[batch.count - 1] else {
                    panic!()
                };
                assert_eq!(job.commands, expected.commands);
                let next = std::mem::take(&mut batch.saved);
                if pitch == 16 {
                    assert_eq!(batch.used, 8192 + 64);
                    batch
                        .blit((0, 0), (2, 2), crate::buffer::Opacity::Opaque)
                        .unwrap()
                        .fill(222);
                }
                batch.encode().unwrap();
                last = next;
                if pitch == 16 {
                    for y in 0..4 {
                        let packed = 8192 + 16 * y;
                        let original = 28 + 24 * y;
                        assert_eq!(
                            &arena[packed..packed + 16],
                            &pixels[original..original + 16]
                        );
                    }
                }
            };
        check(&surface, (1, 1), (4, 4), 0, 16, 64, true);
        check(&surface, (2, 2), (2, 2), 20, 16, 0, false);
        check(&surface, (4, 4), (1, 1), 60, 16, 0, false);
        check(&surface, (1, 1), (4, 4), 0, 16, 0, true);
        check(&surface, (4, 2), (2, 2), 0, 8, 16, false);
        surface.refill_target(6, 5, SHM_ARGB8888).unwrap().fill(99);
        check(&surface, (5, 3), (1, 1), 0, 4, 4, false);
    }

    #[test]
    fn resident_pixels_require_an_immutable_covering_crop_at_the_same_offset() {
        use crate::buffer::SHM_XRGB8888;
        let pixels: [u8; 32] = std::array::from_fn(|i| i as u8);
        let mut surface = Surface::from_shm_pixels(4, 2, pixels.into(), SHM_XRGB8888).unwrap();
        let mut arena = [0; 8192 + 128];
        let mut last = Resident::default();
        let mut check = |surface: &Surface, x, offset, hit| {
            let mut batch = Batch::new(
                &mut arena,
                Target {
                    base: COMPUTE_CODE + (64 << 20),
                    ..PRIVATE
                },
            );
            batch.previous = Some(&last);
            batch.used += offset;
            let mut stats = Stats::default();
            batch
                .stage(
                    crate::scene::ClientRect {
                        surface,
                        source: (x, 0),
                        destination: (0, 0),
                        size: (2, 2),
                    },
                    &mut stats,
                )
                .unwrap();
            assert_eq!(stats.shm_reuse_bytes, if hit { 16 } else { 0 });
            assert_eq!(stats.upload_bytes, if hit { 0 } else { 16 });
            let next = std::mem::take(&mut batch.saved);
            batch.encode().unwrap();
            last = next;
            let first = 8192 + offset;
            for y in 0..2 {
                let src = x * 4 + y * 16;
                let dst = first + y * 8;
                assert_eq!(
                    arena.get(dst..dst + 8).unwrap(),
                    surface.linear_bytes().unwrap().get(src..src + 8).unwrap()
                );
            }
        };
        check(&surface, 0, 0, false);
        check(&surface, 0, 0, true);
        check(&surface, 1, 0, false);
        check(&surface, 1, 4, false);
        check(&surface, 1, 4, true);
        surface.refill_target(4, 2, SHM_XRGB8888).unwrap().fill(77);
        check(&surface, 1, 4, false);
        check(&surface, 1, 4, true);
        let other = Surface::from_shm_pixels(4, 2, vec![44; 32], SHM_XRGB8888).unwrap();
        check(&other, 1, 4, false);
        check(&surface, 1, 4, false);
    }

    #[test]
    fn private_snapshots_repair_moving_damage_and_compose_without_staging() {
        let _pair = crate::drm::testing::SNAPSHOT_PAIR.lock().unwrap();
        let buffer = Arc::new(DmabufBuffer::for_test(4, 5, 4096));
        let mut surface = Surface::dmabuf_of(buffer, None, None);
        let mut front = crate::drm::testing::snapshot(0);
        front.pixels_mut().fill(7);
        assert!(surface
            .install_snapshot(front, &DamageRegion::whole(4, 5))
            .unwrap()
            .0
            .is_none());
        let mut spare = crate::drm::testing::snapshot(1);
        let mut expected = [7; 80];
        for (left, value, repair) in [(1, 20, 56), (1, 30, 0), (2, 40, 12)] {
            let mut damage = DamageRegion::default();
            damage.add(crate::buffer::DamageRect::from_request(left, 1, 2, 3));
            for row in 1..4 {
                let offset = row * 16 + left as usize * 4;
                expected[offset..offset + 8].fill(value);
                spare.pixels_mut()[offset..offset + 8].fill(value);
            }
            let (old, copied) = surface.install_snapshot(spare, &damage).unwrap();
            assert_eq!(copied, repair);
            assert_eq!(surface.linear_bytes().unwrap(), expected);
            spare = old.unwrap();
        }
        // Alternate overlapping and identical crops to catch stale
        // or misaddressed pixels.
        for (left, value, restore) in [(1, 50, true), (1, 60, false), (2, 70, true)] {
            let mut damage = DamageRegion::default();
            damage.add(crate::buffer::DamageRect::from_request(left, 1, 2, 3));
            let mut target = crate::copier::DirectTarget::prepare(spare, &surface, &damage);
            let repaired = target.simulate_repair(4);
            assert_eq!(repaired.is_some(), restore);
            if let Some(rect) = repaired {
                assert_eq!(
                    (rect.x0, rect.y0, rect.x1, rect.y1),
                    if left == 1 {
                        (2, 1, 4, 4)
                    } else {
                        (1, 1, 3, 4)
                    }
                );
            }
            let (mut image, planned) = target.completed();
            assert_eq!(planned, restore);
            for row in 1..4 {
                let offset = row * 16 + left as usize * 4;
                expected[offset..offset + 8].fill(value);
                image.pixels_mut()[offset..offset + 8].fill(value);
            }
            let (old, copied) = surface.install_snapshot(image, &damage).unwrap();
            assert_eq!(copied, 0);
            assert_eq!(surface.linear_bytes().unwrap(), expected);
            spare = old.unwrap();
        }
        let mut arena = [0; 8192];
        let mut batch = Batch::new(
            &mut arena,
            Target {
                base: COMPUTE_CODE + (64 << 20),
                ..PRIVATE
            },
        );
        let mut stats = Stats::default();
        batch
            .stage(
                crate::scene::ClientRect {
                    surface: &surface,
                    source: (1, 1),
                    destination: (0, 0),
                    size: (3, 3),
                },
                &mut stats,
            )
            .unwrap();
        assert_eq!(stats.upload_bytes, 0);
        assert_eq!(stats.direct_bytes, 36);
        assert_eq!(batch.saved.sources, [true, false, false, false]);
        batch.encode().unwrap();
        assert!(surface.snapshot_target(4, 5).is_none());
        let (pixels, restored) = surface.gpu_fallback(&DamageRegion::whole(4, 5)).unwrap();
        assert_eq!((pixels.len(), restored), (80, 0));
        assert_eq!(surface.take_pixels_for(4, 5).unwrap(), expected);
        assert!(surface.gpu_snapshot().is_none());
        surface
            .install_snapshot(spare, &DamageRegion::whole(4, 5))
            .unwrap();
        assert!(surface.replace_gpu_snapshot(vec![22; 79]).is_err());
        assert!(surface.gpu_snapshot().is_some());
        surface.replace_gpu_snapshot(vec![22; 80]).unwrap();
        assert_eq!(surface.linear_bytes().unwrap(), &[22; 80]);
        assert!(surface.gpu_snapshot().is_none());
    }

    #[test]
    fn retained_dmabuf_crop_tracks_landed_snapshots_across_buffer_changes() {
        let make = || Arc::new(DmabufBuffer::for_test(4, 5, 4096));
        let mut surface = Surface::dmabuf_of(make(), None, Some(vec![44; 80]));
        let mut arena = [0; 8192 + 128];
        let mut last = Resident::default();
        let mut check = |surface: &Surface, x, uploaded| {
            let width = 4 - x;
            let row = width * 4;
            let mut batch = Batch::new(
                &mut arena,
                Target {
                    base: COMPUTE_CODE + (64 << 20),
                    ..PRIVATE
                },
            );
            batch.previous = Some(&last);
            let mut stats = Stats::default();
            batch
                .stage(
                    crate::scene::ClientRect {
                        surface,
                        source: (x, 1),
                        destination: (0, 0),
                        size: (width, 3),
                    },
                    &mut stats,
                )
                .unwrap();
            assert_eq!(stats.upload_bytes, uploaded);
            assert_eq!(stats.dmabuf_reuse_bytes, (3 * row) as u64 - uploaded);
            assert_eq!(stats.dmabuf_layers, 1);
            assert_eq!(stats.shm_reuse_bytes, 0);
            let next = std::mem::take(&mut batch.saved);
            batch.encode().unwrap();
            last = next;
            for y in 0..3 {
                let src = (y + 1) * 16 + x * 4;
                let dst = 8192 + y * row;
                assert_eq!(
                    &arena[dst..dst + row],
                    &surface.linear_bytes().unwrap()[src..src + row]
                );
            }
        };
        check(&surface, 1, 36);
        assert!(surface.replace_dmabuf(&make(), None));
        check(&surface, 1, 0);
        let write = |surface: &mut Surface, x, y, value| {
            let before = surface.snapshot_version();
            let (slot, _) = surface.snapshot_target(4, 5).unwrap();
            let start = y * 16 + x * 4;
            slot.as_mut().unwrap()[start..start + 4].fill(value);
            let mut region = DamageRegion::default();
            region.add(DamageRect::from_request(x as i32, y as i32, 1, 1));
            surface.snapshot_landed(before, &region);
        };
        write(&mut surface, 2usize, 2usize, 99);
        check(&surface, 1, 4);
        write(&mut surface, 0, 3, 61);
        check(&surface, 1, 0);
        write(&mut surface, 1, 1, 17);
        write(&mut surface, 2, 2, 18);
        check(&surface, 1, 36);
        check(&surface, 0, 48);
        check(&surface, 0, 0);
        let before = surface.snapshot_version();
        let (slot, _) = surface.snapshot_target(4, 5).unwrap();
        slot.as_mut().unwrap()[32..64].fill(77);
        let mut region = DamageRegion::default();
        region.add(DamageRect::from_request(0, 2, 4, 2));
        surface.snapshot_landed(before, &region);
        check(&surface, 0, 32);
        // A short read may have changed bytes without completing a landing.
        surface.snapshot_target(4, 5).unwrap().0.as_mut().unwrap()[16] = 55;
        check(&surface, 0, 48);
    }

    #[test]
    fn live_batch_packs_clipped_pixels_and_encodes_only_private_addresses() {
        use crate::scene::ClientRect;
        let input = COMPUTE_CODE + 8192;
        let first = COMPUTE_CODE + (64 << 20);
        let output = Target {
            base: first,
            bytes: 4096,
            pitch: 64,
            width: 12,
            height: 9,
        };
        let mut arena = [0xa5; 8192 + 32];
        let pixels: [u8; 48] = std::array::from_fn(|i| i as u8);
        let opaque =
            Surface::from_shm_pixels(4, 3, pixels.into(), crate::buffer::SHM_XRGB8888).unwrap();
        let alpha =
            Surface::from_shm_pixels(4, 3, pixels.into(), crate::buffer::SHM_ARGB8888).unwrap();
        let layer = |surface| ClientRect {
            surface,
            source: (1, 1),
            destination: (4, 5),
            size: (2, 2),
        };
        let mut batch = Batch::new(&mut arena, output);
        let mut stats = Stats::default();
        assert!(batch
            .stage(
                ClientRect {
                    source: (usize::MAX, 0),
                    ..layer(&opaque)
                },
                &mut stats
            )
            .is_none());
        assert!(batch
            .stage(
                ClientRect {
                    destination: (11, 1),
                    ..layer(&opaque)
                },
                &mut stats
            )
            .is_none());
        batch.stage(layer(&opaque), &mut stats).unwrap();
        batch.stage(layer(&alpha), &mut stats).unwrap();
        assert!(batch.stage(layer(&alpha), &mut stats).is_none());
        assert_eq!(stats.upload_bytes, 32);
        assert_eq!(stats.dmabuf_layers, 0);
        let bytes = batch.encode().unwrap() as usize;
        let dst = Target {
            base: first + 336,
            bytes: 4096 - 336,
            width: 2,
            height: 2,
            ..output
        };
        let src = Target {
            base: input,
            bytes: 16,
            pitch: 8,
            width: 2,
            height: 2,
        };
        let chip = td_gpu::Chip::Gfx1103;
        let copy = chip.blit(COMPUTE_CODE + 256, src, dst, Blit::Copy).unwrap();
        let over = chip
            .blit(
                COMPUTE_CODE + 512,
                Target {
                    base: input + 16,
                    ..src
                },
                dst,
                Blit::Over,
            )
            .unwrap();
        for (slot, code) in [(256, copy.program), (512, over.program)] {
            for (i, word) in code.iter().enumerate() {
                assert_eq!(
                    arena.get(slot + i * 4..slot + i * 4 + 4).unwrap(),
                    word.to_le_bytes()
                );
            }
        }
        let mut commands = [0; 1024];
        let expected =
            td_gpu::batch::encode(&[Step::Copy(copy), Step::Over(over)], &mut commands).unwrap();
        assert_eq!(bytes, std::mem::size_of_val(expected));
        for (i, word) in expected.iter().enumerate() {
            assert_eq!(
                arena.get(4096 + i * 4..4100 + i * 4).unwrap(),
                word.to_le_bytes()
            );
        }
        for offset in [8192, 8208] {
            assert_eq!(
                arena.get(offset..offset + 8).unwrap(),
                pixels.get(20..28).unwrap()
            );
            assert_eq!(
                arena.get(offset + 8..offset + 16).unwrap(),
                pixels.get(36..44).unwrap()
            );
        }
    }

    fn paint(x: i32, y: i32) -> DamageRegion {
        let mut r = DamageRegion::default();
        r.add(DamageRect::from_request(x, y, 4, 4));
        r
    }
    fn next(r: &mut Repairs, slot: Slot) -> Option<Rect> {
        r.submit(slot, Ok::<_, ()>).map(Result::unwrap)
    }
    const ALL: Option<Rect> = Some(Rect {
        x: 0,
        y: 0,
        width: 64,
        height: 32,
    });
    #[test]
    fn repairs_include_fallback_and_changes_while_the_other_slot_is_busy() {
        let mut r = Repairs::new(64, 32);
        assert_eq!(next(&mut r, First), ALL);
        r.record(Damage::Region(paint(-2, 1)));
        assert_eq!(next(&mut r, Second), ALL);
        r.record(Damage::Region(paint(62, 25)));
        r.record(Damage::Region(paint(61, 24)));
        assert_eq!(
            next(&mut r, First),
            Some(Rect {
                x: 0,
                y: 1,
                width: 64,
                height: 28
            })
        );
        r.drawn(First, &paint(5, 5));
        assert_eq!(
            next(&mut r, Second),
            Some(Rect {
                x: 61,
                y: 24,
                width: 3,
                height: 5
            })
        );
        assert_eq!(
            next(&mut r, First),
            Some(Rect {
                x: 5,
                y: 5,
                width: 4,
                height: 4
            })
        );
        r.record(Damage::Region(paint(64, 0)));
        assert_eq!(next(&mut r, First), None);
        assert_eq!(next(&mut r, Second), None);
    }

    #[test]
    fn reset_and_trusted_clipping_respect_empty_and_invalid_slots() {
        for (w, h) in [(0, 32), (64, 0)] {
            assert_eq!(next(&mut Repairs::new(w, h), First), None);
        }
        let mut r = Repairs::new(64, 32);
        assert_eq!(next(&mut r, First), ALL);
        assert_eq!(next(&mut r, Second), ALL);
        r.drawn(First, &paint(63, 31));
        assert_eq!(
            next(&mut r, First),
            Some(Rect {
                x: 63,
                y: 31,
                width: 1,
                height: 1
            })
        );
        r.invalidate_all();
        r.drawn(First, &paint(1, 2));
        assert_eq!(next(&mut r, First), ALL);
        assert_eq!(next(&mut r, Second), ALL);
    }

    #[test]
    fn status_preserves_older_damage_on_each_slot() {
        let mut r = Repairs::new(64, 32);
        assert_eq!(next(&mut r, First), ALL);
        r.record(Damage::StatusBar);
        assert_eq!(next(&mut r, Second), ALL);
        r.record(Damage::Region(paint(4, 25)));
        assert_eq!(next(&mut r, First).unwrap().height, 29);
        r.record(Damage::StatusBar);
        assert_eq!(next(&mut r, Second).unwrap().height, 29);
        assert_eq!(
            next(&mut r, First).unwrap().height,
            crate::bar::BAR_HEIGHT as u16
        );
    }

    #[test]
    fn refused_or_lost_work_cannot_clear_repairs() {
        let mut r = Repairs::new(64, 32);
        for damage in [Damage::Whole, Damage::Unknown] {
            r.record(damage);
            assert_eq!(next(&mut r, First), ALL);
            assert_eq!(next(&mut r, Second), ALL);
            r.record(Damage::Region(paint(2, 3)));
            assert_eq!(r.submit(First, |_| Err::<(), _>(false)), Some(Err(false)));
            r.invalidate(Second);
            assert_eq!(next(&mut r, First), ALL);
            assert_eq!(next(&mut r, Second), ALL);
        }
    }

    const PRIVATE: Target = Target {
        base: 8192,
        bytes: 4096,
        pitch: 16,
        width: 4,
        height: 4,
    };
    const EMPTY: Layer = Layer {
        source: PRIVATE,
        x: 0,
        y: 0,
        mode: Blit::Copy,
    };
    fn client(surface: &Surface) -> Client<'_> {
        Client {
            surface,
            x: 3,
            y: 4,
            resident: Some(16384),
            stable: Some((PRIVATE, Blit::Copy)),
        }
    }
    fn surface(token: &Arc<LeaseToken>) -> Surface {
        Surface::dmabuf_of(
            Arc::new(DmabufBuffer::for_test(4, 4, 4096)),
            Some(Arc::clone(token)),
            None,
        )
    }
    fn no_flip(_: Slot) -> Result<(Flip, DamageRegion), Failure> {
        panic!("unexpected flip")
    }
    #[test]
    fn a_busy_client_uses_private_pixels_and_keeps_a_repair() {
        let mut c = Composition::<1>::new(64, 32);
        let token = Arc::new(LeaseToken::default());
        let busy = surface(&token);
        let other = Arc::new(LeaseToken::default());
        let live = surface(&other);
        let mut count = 0;
        let job = c
            .checked_submit(
                &[client(&busy), client(&live)],
                &mut [EMPTY; 2],
                |_| {
                    count += 1;
                    count == 2
                },
                |_, _, layers| {
                    let [a, b] = layers else { panic!() };
                    assert_eq!(a.source.base, PRIVATE.base);
                    assert_eq!(b.source.base, 16384);
                    assert_eq!(b.source.pitch, 16);
                    Ok(77)
                },
            )
            .unwrap();
        assert_eq!(count, 2);
        drop(busy);
        drop(live);
        assert_eq!(Arc::strong_count(&token), 1);
        assert_eq!(Arc::strong_count(&other), 2);
        assert_eq!(
            c.poll(job, Poll::Signalled, false, |_| Ok((
                Flip::Presented,
                DamageRegion::default()
            ))),
            Action::Display(Flip::Presented)
        );
        assert_eq!(Arc::strong_count(&other), 1);
        assert_eq!(
            next(&mut c.repairs, First),
            Some(Rect {
                x: 3,
                y: 4,
                width: 4,
                height: 4
            })
        );
    }

    #[test]
    fn a_late_read_holds_the_descriptor_and_lease_until_retirement() {
        let mut c = Composition::<1>::new(64, 32);
        let token = Arc::new(LeaseToken::default());
        let s = surface(&token);
        let buffer = Arc::downgrade(&s.held_dmabuf().unwrap().0);
        let job = c
            .checked_submit(&[client(&s)], &mut [EMPTY], |_| true, |_, _, _| Ok(1))
            .unwrap();
        drop(s);
        assert_eq!(c.poll(job, Poll::Busy, true, no_flip), Action::Late);
        c.record(Damage::Region(paint(8, 9)));
        assert!(!c.flipped(job));
        assert_eq!(
            c.submit(&[], &mut [], |_, _, _| panic!()),
            Err(Action::Ignore)
        );
        assert_eq!(buffer.strong_count(), 1);
        assert_eq!(Arc::strong_count(&token), 2);
        assert_eq!(
            c.poll(job, Poll::Signalled, false, no_flip),
            Action::Retired
        );
        assert_eq!(buffer.strong_count(), 0);
        assert_eq!(Arc::strong_count(&token), 1);
        let s = surface(&token);
        let next = c
            .checked_submit(&[client(&s)], &mut [EMPTY], |_| true, |_, _, _| Ok(1))
            .unwrap();
        assert_eq!(c.poll(job, Poll::Signalled, false, no_flip), Action::Ignore);
        assert_eq!(Arc::strong_count(&token), 3);
        let Action::Recover(old) = c.poll(next, Poll::Reset(Reset::Innocent), false, no_flip)
        else {
            panic!()
        };
        let Action::Recover(now) = c.reset(Reset::Innocent) else {
            panic!()
        };
        assert!(!c.retired_onto_cpu(old));
        assert_eq!(Arc::strong_count(&token), 3);
        assert!(c.retired_onto_cpu(now));
        assert_eq!(Arc::strong_count(&token), 2);
        assert!(c.rebuilt(now));
    }

    #[test]
    fn pin_capacity_refusal_and_unknown_acceptance_have_distinct_lifetimes() {
        let token = Arc::new(LeaseToken::default());
        let s = surface(&token);
        let mut c = Composition::<1>::new(64, 32);
        let clients = [client(&s), client(&s)];
        assert_eq!(
            c.checked_submit(&clients, &mut [EMPTY; 2], |_| true, |_, _, _| panic!()),
            Err(Action::Cpu)
        );
        assert_eq!(Arc::strong_count(&token), 2);
        assert_eq!(
            c.checked_submit(
                &[client(&s)],
                &mut [EMPTY],
                |_| true,
                |_, _, _| Err(Failure::Uncertain)
            ),
            Err(Action::Disabled)
        );
        drop(s);
        assert_eq!(Arc::strong_count(&token), 2);
        c.cpu_presented();
        assert_eq!(c.reset(Reset::Innocent), Action::Disabled);
        assert_eq!(c.disable(), Action::Disabled);
        assert_eq!(Arc::strong_count(&token), 2);
    }

    #[test]
    fn a_private_placeholder_has_its_own_blend_mode() {
        use crate::buffer::{DmabufPlane, DRM_FORMAT_MOD_LINEAR};
        let plane = DmabufPlane::new(
            std::fs::File::open("/dev/null").unwrap().into(),
            64,
            32,
            4096,
        );
        let buffer = DmabufBuffer::new(
            4,
            4,
            crate::output::DRM_FORMAT_ARGB8888,
            DRM_FORMAT_MOD_LINEAR,
            [Some(plane), None, None, None],
        )
        .unwrap();
        let token = Arc::new(LeaseToken::default());
        let s = Surface::dmabuf_of(Arc::new(buffer), Some(Arc::clone(&token)), None);
        let mut c = Composition::<1>::new(64, 32);
        for ready in [false, true] {
            let job = c
                .checked_submit(
                    &[client(&s)],
                    &mut [EMPTY],
                    |_| ready,
                    |_, _, layers| {
                        let [layer] = layers else { panic!() };
                        if ready {
                            assert_eq!(layer.mode, Blit::Over);
                            assert_eq!(
                                (layer.source.base, layer.source.bytes, layer.source.pitch),
                                (16448, 4032, 32)
                            );
                        } else {
                            assert_eq!(layer.mode, Blit::Copy);
                            assert_eq!(layer.source.base, PRIVATE.base);
                        }
                        Ok(2)
                    },
                )
                .unwrap();
            let action = c.poll(job, Poll::Signalled, !ready, |_| Err(Failure::Uncertain));
            assert_eq!(action, if ready { Action::Disabled } else { Action::Cpu });
            assert_eq!(Arc::strong_count(&token), 2);
        }
    }

    #[test]
    fn staged_sources_and_empty_damage_never_poll_or_pin() {
        let shm = Surface::from_shm_pixels(4, 4, vec![0; 64], crate::buffer::SHM_XRGB8888).unwrap();
        let unleased = Surface::dmabuf_for_test(4, 4, 4096);
        let token = Arc::new(LeaseToken::default());
        let unbound = surface(&token);
        let mut c = Composition::<0>::new(64, 32);
        let mut short = client(&shm);
        short.stable = Some((
            Target {
                width: 1,
                ..PRIVATE
            },
            Blit::Copy,
        ));
        assert_eq!(
            c.submit(&[short], &mut [EMPTY], |_, _, _| panic!()),
            Err(Action::Cpu)
        );
        assert_eq!(
            c.submit(&[client(&shm)], &mut [], |_, _, _| panic!()),
            Err(Action::Cpu)
        );
        for s in [&unleased, &unbound, &shm] {
            c.record(Damage::Region(paint(3, 4)));
            let mut input = client(s);
            if std::ptr::eq(s, &unbound) {
                input.resident = None;
            }
            let job = c
                .checked_submit(&[input], &mut [EMPTY], |_| panic!(), |_, _, _| Ok(1))
                .unwrap();
            assert_eq!(
                c.poll(job, Poll::Signalled, false, |_| Ok((
                    Flip::Queued,
                    DamageRegion::default()
                ))),
                Action::Display(Flip::Queued)
            );
            assert!(c.flipped(job));
            assert_eq!(next(&mut c.repairs, job.slot()).is_some(), s.is_dmabuf());
        }
        // The other slot still owes the change to shared memory.
        assert!(next(&mut c.repairs, Second).is_some());
        assert_eq!(
            c.submit(&[], &mut [], |_, _, _| panic!()),
            Err(Action::Ignore)
        );
        assert_eq!(Arc::strong_count(&token), 2);
    }

    #[test]
    fn reset_during_submit_retains_even_unfenced_reads() {
        let token = Arc::new(LeaseToken::default());
        let s = surface(&token);
        let mut c = Composition::<1>::new(64, 32);
        let Err(Action::Recover(r)) = c.checked_submit(
            &[client(&s)],
            &mut [EMPTY],
            |_| true,
            |_, _, _| Err(Failure::Reset(Reset::Innocent)),
        ) else {
            panic!()
        };
        drop(s);
        assert_eq!(Arc::strong_count(&token), 2);
        assert!(c.retired_onto_cpu(r));
        assert_eq!(Arc::strong_count(&token), 1);
    }

    #[test]
    fn poll_requires_readability_and_export_failure_never_samples_the_client() {
        use std::io::Write;
        use std::os::fd::OwnedFd;
        let (reader, mut writer) = std::io::pipe().unwrap();
        let file = std::fs::File::from(OwnedFd::from(reader));
        assert!(!crate::fence::ready_for_read(&file));
        writer.write_all(&[1]).unwrap();
        assert!(crate::fence::ready_for_read(&file));
        drop(writer);
        assert!(!crate::fence::ready_for_read(&file));
        let mut c = Composition::<1>::new(64, 32);
        let token = Arc::new(LeaseToken::default());
        let s = surface(&token);
        let mut input = client(&s);
        input.stable = None;
        assert_eq!(
            c.submit(&[input], &mut [EMPTY], |_, _, _| panic!()),
            Err(Action::Cpu)
        );
        assert_eq!(Arc::strong_count(&token), 2);
    }

    #[test]
    fn output_encodes_one_complete_batch_for_the_selected_back_buffer() {
        let first = Scene {
            chip: td_gpu::Chip::Gfx1103,
            programs: 4096,
            output: Target {
                base: 65536,
                bytes: 8192,
                width: 64,
                height: 32,
                pitch: 256,
            },
            background: [4, 5, 6],
        };
        assert!(Output::<1>::new(first, first.output).is_none());
        let second = Target {
            base: 131072,
            ..first.output
        };
        for bad in [
            Target {
                base: 65536 + 4096,
                ..second
            },
            Target {
                height: 16,
                ..second
            },
            Target {
                base: first.programs,
                ..second
            },
        ] {
            assert!(Output::<1>::new(first, bad).is_none());
        }
        let mut output = Output::<1>::new(first, second).unwrap();
        let s = surface(&Arc::new(LeaseToken::default()));
        let input = client(&s);
        let mut ib = [0; 128];
        let mut steps = [const { Step::Unused }; 2];
        let mut layers = [EMPTY];
        for (source, capacity) in [(PRIVATE, 1), (first.output, 2)] {
            let mut candidate = client(&s);
            candidate.stable = Some((
                Target {
                    width: 4,
                    height: 4,
                    ..source
                },
                Blit::Copy,
            ));
            assert_eq!(
                output.render(
                    &[candidate],
                    Scratch {
                        layers: &mut layers,
                        steps: steps.get_mut(..capacity).unwrap(),
                        commands: &mut ib
                    },
                    |_, _| panic!()
                ),
                Err(Action::Cpu)
            );
        }
        let mut issue = |out: &mut Output<1>, size, expected| {
            out.render(
                std::slice::from_ref(&input),
                Scratch {
                    layers: &mut layers,
                    steps: &mut steps,
                    commands: ib.get_mut(..size).unwrap(),
                },
                |slot, words| {
                    assert_eq!(size, 128);
                    assert_eq!(slot, expected);
                    assert_eq!(words.len(), 128);
                    let target = if slot == First { first.output } else { second };
                    assert_eq!(words.get(39), Some(&(target.base as u32)));
                    assert_eq!(words.get(79), Some(&(PRIVATE.base as u32)));
                    Ok(9)
                },
            )
        };
        assert_eq!(issue(&mut output, 64, First), Err(Action::Cpu));
        let job = issue(&mut output, 128, First).unwrap();
        assert_eq!(
            output.poll(job, Poll::Signalled, false, |_| Ok((
                Flip::Queued,
                paint(9, 9)
            ))),
            Action::Display(Flip::Queued)
        );
        assert_eq!(issue(&mut output, 128, Second), Err(Action::Ignore));
        assert!(output.flipped(job));
        let job = issue(&mut output, 128, Second).unwrap();
        assert_eq!(output.poll(job, Poll::Busy, true, no_flip), Action::Late);
        output.record(Damage::Region(paint(32, 16)));
        assert_eq!(
            output.poll(job, Poll::Signalled, false, no_flip),
            Action::Retired
        );
        let job = issue(&mut output, 128, Second).unwrap();
        assert_eq!(job.slot(), Second);
        assert_eq!(
            output.poll(job, Poll::Signalled, false, |_| Ok((
                Flip::Presented,
                DamageRegion::default()
            ))),
            Action::Display(Flip::Presented)
        );
        // First owes the busy client at (3,4), trusted drawing at
        // (9,9) and fallback damage up to (36,20).
        let repaired = output
            .render(
                &[input],
                Scratch {
                    layers: &mut layers,
                    steps: &mut steps,
                    commands: &mut ib,
                },
                |slot, words| {
                    assert_eq!(slot, First);
                    assert_eq!(
                        words.get(39),
                        Some(&(first.output.base as u32 + 4 * 256 + 3 * 4))
                    );
                    assert_eq!(words.get(43), Some(&33));
                    assert_eq!(words.get(46), Some(&16));
                    Ok(10)
                },
            )
            .unwrap();
        output.cpu_presented();
        let Action::Recover(token) = output.reset(Reset::Innocent) else {
            panic!()
        };
        assert_eq!(token.pending, Some(repaired));
        assert!(output.retired_onto_cpu(token));
        assert!(output.rebuilt(token));
        assert_eq!(output.disable(), Action::Disabled);
    }
}
