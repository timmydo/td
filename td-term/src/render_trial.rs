//! Client rendering. Each Wayland slot keeps its own completed image.
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use td_gpu_linux::{Layout, RenderNode, Surface};
use td_ui::client::{Client, DmabufSlot as Slot, Tag, BUFFERS};
use td_ui::font::Font;
use td_ui::vt_render::{self, Palette, Snapshot, Zoom};

type Size = (usize, usize);
type Result<T> = std::result::Result<T, String>;
static STORAGE: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

enum Device {
    Node(u64),
    #[cfg(test)]
    Scripted,
}

enum Backing {
    Gpu(Surface),
    #[cfg(test)]
    Scripted(std::fs::File),
}

impl Device {
    fn render(&self, layout: Layout, bytes: &[u8]) -> Option<Backing> {
        match self {
            Self::Node(device) => RenderNode::reopen(*device)?
                .render(layout, bytes)
                .map(Backing::Gpu),
            #[cfg(test)]
            Self::Scripted => {
                td_ui::wayland::backing_file(&std::env::temp_dir(), layout.output().bytes as usize)
                    .ok()
                    .map(Backing::Scripted)
            }
        }
    }
}

impl Backing {
    fn redraw(self, grid: &[u8], pixels: Option<Range<usize>>, previous: &[u8]) -> Option<Self> {
        match self {
            Self::Gpu(surface) => surface.redraw(grid, pixels, Some(previous)).map(Self::Gpu),
            #[cfg(test)]
            Self::Scripted(_) => Some(self),
        }
    }

    fn image(&self) -> &std::fs::File {
        match self {
            Self::Gpu(surface) => surface.image(),
            #[cfg(test)]
            Self::Scripted(file) => file,
        }
    }
}

struct Image {
    surface: Backing,
    cell: (u8, u8),
    size: Size,
    grid: Vec<u8>,
}

impl Image {
    fn damage(&self, grid: &vt_render::GlyphGrid<'_>, size: Size) -> Option<Range<usize>> {
        if size != self.size {
            return None;
        }
        grid.damage_since(
            &vt_render::GlyphGrid {
                cell: self.cell,
                bytes: &self.grid,
            },
            size,
        )
    }
}

pub(super) struct Prepared {
    pub index: usize,
    pub damage: Option<Range<usize>>,
}

#[derive(Default)]
pub(super) struct Trial {
    device: Option<Device>,
    enabled: bool,
    pending: Option<usize>,
    images: [Option<Image>; BUFFERS],
    scratch: Vec<u8>,
    previous: Option<usize>,
    #[cfg(test)]
    pub repainted: Option<Range<usize>>,
    times: Times,
    timed: bool,
}

impl Trial {
    #[cfg(test)]
    pub fn scripted() -> Self {
        Self {
            device: Some(Device::Scripted),
            ..Self::default()
        }
    }

    pub fn start<T: Tag>(client: &mut Client<T>, path: Option<PathBuf>) -> Result<Self> {
        let mut trial = Self {
            timed: path.is_some(),
            ..Self::default()
        };
        let node = match path.as_deref() {
            Some(p) if p == Path::new("cpu") => return Ok(trial),
            Some(p) => p.to_str().and_then(RenderNode::open),
            None if client.find_global("zwp_linux_dmabuf_v1", 4).is_some() => {
                RenderNode::discover()
            }
            None => None,
        };
        if let Some(node) = node {
            if client.bind_dmabuf(node.device(), None)? {
                trial.device = Some(Device::Node(node.device()));
            }
        }
        if trial.timed && trial.device.is_none() {
            let _ = writeln!(
                std::io::stderr().lock(),
                "TD-TERM-RENDER unavailable node or DMA-BUF global, using SHM"
            );
        }
        Ok(trial)
    }

    fn disable(&mut self, reason: &str) {
        if self.device.take().is_some() && self.timed {
            let _ = writeln!(
                std::io::stderr().lock(),
                "TD-TERM-RENDER {reason}, using SHM"
            );
        }
        self.enabled = false;
    }

    // Schedule a fresh snapshot once feedback or an import arrives, even
    // when the shell has gone quiet. A callback alone never frees an image.
    pub fn poll<T: Tag>(&mut self, client: &mut Client<T>, size: Size, cell: Size) -> Result<bool> {
        if client
            .dmabufs()
            .iter()
            .any(|slot| matches!(slot, Slot::Failed))
        {
            self.disable("import failed");
        }
        let enabled = self.device.is_some() && client.dmabuf_enabled();
        let mut refresh = enabled != self.enabled;
        self.enabled = enabled;
        for (i, image) in self.images.iter_mut().enumerate() {
            let discard = match client.dmabufs().get(i) {
                Some(Slot::Failed) => true,
                Some(Slot::Available { layout, .. }) => {
                    !enabled
                        || layout.extent() != size
                        || !image
                            .as_ref()
                            .is_some_and(|b| (usize::from(b.cell.0), usize::from(b.cell.1)) == cell)
                }
                _ => continue,
            };
            if self.pending == Some(i) {
                self.pending = None;
                // Even a stale reply frees the one pending import for a resize.
                refresh |= enabled;
            }
            if discard && client.discard_dmabuf(i)? {
                *image = None;
                if self.previous == Some(i) {
                    self.previous = None;
                }
            }
        }
        Ok(refresh)
    }

    /// Return an available slot containing this snapshot. A new import
    /// proceeds alongside the ordinary SHM paint for this turn.
    pub fn prepare<T: Tag>(
        &mut self,
        client: &mut Client<T>,
        snapshot: &Snapshot<'_>,
        palette: &Palette,
        font: &Font,
        outline: Option<&mut Zoom>,
        size: Size,
    ) -> Result<Option<Prepared>> {
        if !self.enabled {
            return Ok(None);
        }
        let slots = client.dmabufs();
        let available = slots
            .iter()
            .position(|s| matches!(s, Slot::Available { .. }));
        let Some(index) = available.or_else(|| {
            if self.pending.is_some() {
                None
            } else {
                slots.iter().position(|s| matches!(s, Slot::Empty))
            }
        }) else {
            return Ok(None);
        };
        let Some(bytes) = vt_render::glyph_grid_bytes(snapshot) else {
            return Ok(None);
        };
        if td_alloc::resize_in(&STORAGE, &mut self.scratch, bytes, 0).is_err() {
            self.disable("grid reservation failed");
            return Ok(None);
        }
        let Some(grid) = vt_render::glyph_grid(
            snapshot,
            palette,
            font,
            outline.map(Zoom::face_mut),
            &mut self.scratch,
            size,
        ) else {
            return Ok(None);
        };
        // Surface damage follows commits. The released slot can be older.
        let damage = self
            .previous
            .and_then(|i| self.images.get(i)?.as_ref()?.damage(&grid, size));
        let Some(image) = self.images.get_mut(index) else {
            return Ok(None);
        };
        if available.is_some() {
            let Some(old) = image.take() else {
                return Ok(None);
            };
            let pixels = if self.previous == Some(index) {
                // The baseline is about to be overwritten. Only record()
                // can reinstate it, after a successful Wayland commit.
                self.previous = None;
                damage.as_ref().map(|band| band.start..band.end)
            } else {
                old.damage(&grid, size)
            };
            #[cfg(test)]
            {
                self.repainted = pixels.as_ref().map(|band| band.start..band.end);
            }
            let Some(surface) = old.surface.redraw(grid.bytes, pixels, &old.grid) else {
                client.discard_dmabuf(index)?;
                self.disable("redraw failed");
                return Ok(None);
            };
            *image = Some(Image {
                surface,
                cell: grid.cell,
                size,
                grid: std::mem::replace(&mut self.scratch, old.grid),
            });
            return Ok(Some(Prepared { index, damage }));
        }

        // The window already checked both axes against MAX_AXIS.
        let Ok(layout) = Layout::new(size.0 as u16, size.1 as u16, grid.cell) else {
            return Ok(None);
        };
        let Some(surface) = self
            .device
            .as_ref()
            .and_then(|device| device.render(layout, grid.bytes))
        else {
            self.disable("initial render failed");
            return Ok(None);
        };
        if client.import_dmabuf(index, size, layout.output().pitch as usize, surface.image())? {
            *image = Some(Image {
                surface,
                cell: grid.cell,
                size,
                grid: std::mem::take(&mut self.scratch),
            });
            self.pending = Some(index);
        } else {
            self.disable("import refused");
        }
        Ok(None)
    }

    pub fn start_time(&self) -> Option<Instant> {
        self.timed.then(Instant::now)
    }

    pub fn record(&mut self, size: Size, gpu: Option<Prepared>, start: Option<Instant>) {
        if let Some(start) = start {
            self.times.record(size, gpu.is_some(), start.elapsed());
        }
        self.previous = gpu.map(|frame| frame.index);
    }
}

const SAMPLES: usize = 120;

struct Times {
    size: Size,
    samples: [u64; SAMPLES],
    count: usize,
    gpu: Option<bool>,
}

impl Default for Times {
    fn default() -> Self {
        Self {
            size: (0, 0),
            samples: [0; SAMPLES],
            count: 0,
            gpu: None,
        }
    }
}

impl Times {
    fn record(&mut self, size: Size, gpu: bool, elapsed: Duration) {
        let mode = if gpu { "gpu" } else { "shm" };
        if self.gpu != Some(gpu) || self.size != size {
            self.size = size;
            self.gpu = Some(gpu);
            self.count = 0;
            let _ = writeln!(
                std::io::stderr().lock(),
                "TD-TERM-RENDER {mode} {}x{}",
                size.0,
                size.1
            );
            return;
        }
        if let Some(sample) = self.samples.get_mut(self.count) {
            *sample = elapsed.as_micros() as u64;
            self.count += 1;
        }
        if self.count == SAMPLES {
            self.samples.sort_unstable();
            if let Some((p50, p95, max)) = self.summary() {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "TD-TERM-RENDER {mode} {}x{} samples={SAMPLES} paint_to_commit_us p50={p50} p95={p95} max={max}",
                    size.0, size.1
                );
            }
            self.count = 0;
        }
    }

    fn summary(&self) -> Option<(u64, u64, u64)> {
        let rank = |percent: usize| {
            self.samples
                .get((percent * SAMPLES).div_ceil(100).checked_sub(1)?)
                .copied()
        };
        Some((rank(50)?, rank(95)?, rank(100)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_paints_track_damage_without_timing() {
        let mut trial = Trial::scripted();
        assert!(trial.start_time().is_none());
        trial.record(
            (80, 60),
            Some(Prepared {
                index: 1,
                damage: None,
            }),
            None,
        );
        assert_eq!(trial.previous, Some(1));
        trial.record((80, 60), None, None);
        assert_eq!(trial.previous, None);
        assert_eq!(trial.times.gpu, None);
    }

    #[test]
    fn timings_exclude_warmup_and_never_mix_paths_or_sizes() {
        let mut times = Times::default();
        let size = (641, 325);
        for _ in 0..5 {
            times.record(size, false, Duration::from_secs(1));
        }
        assert_eq!(times.count, 4);
        times.record(size, true, Duration::from_secs(1));
        assert_eq!(times.count, 0);
        times.record(size, true, Duration::from_secs(1));
        let bigger = (900, 500);
        times.record(bigger, true, Duration::from_secs(1));
        assert_eq!(times.count, 0);
        for us in (1..=120).rev() {
            times.record(bigger, true, Duration::from_micros(us));
        }
        assert_eq!(times.count, 0);
        assert_eq!(times.summary(), Some((60, 114, 120)));
    }
}
