//! Use the same bounded worker pool for development and both encoders.
use crate::color::{CameraColor, Transfer};
use crate::image::Rgb8;
use crate::nef::{Cfa, Crop, Decoded};
use std::sync::Mutex;
pub use td_photo_core::develop::*;

pub(crate) struct Workers;
impl Runner for Workers {
    fn bands<T: Send>(items: Vec<T>, threads: usize, work: impl Fn(T) + Sync) {
        bands(items, threads, work)
    }
    fn log2(value: f32) -> f32 {
        value.log2()
    }
    fn exp2(value: f32) -> f32 {
        value.exp2()
    }
    fn exp(value: f32) -> f32 {
        value.exp()
    }
    fn gain(stops: f32) -> f32 {
        2.0f32.powf(stops)
    }
}

/// Runs `work` over every band exactly once, on up to `threads - 1` scoped
/// threads beside the caller, all pulling from one queue, the last item
/// first: an item is taken only once every item after it has been, which
/// is what lets an item wait on one after it. A thread the system refuses
/// to create is simply absent: the caller drains what is left, so the
/// result never depends on how many threads started. The one place the
/// crate spreads work across threads; the JPEG encoder borrows it for its
/// transform and the AV1 encoder for its tiles' superblock rows.
pub(crate) fn bands<T: Send>(items: Vec<T>, threads: usize, work: impl Fn(T) + Sync) {
    let threads = threads.clamp(1, MAX_THREADS);
    let queue = Mutex::new(items);
    let next = || queue.lock().unwrap_or_else(|e| e.into_inner()).pop();
    std::thread::scope(|scope| {
        for _ in 1..threads {
            let _ = std::thread::Builder::new().spawn_scoped(scope, || {
                while let Some(item) = next() {
                    work(item);
                }
            });
        }
        while let Some(item) = next() {
            work(item);
        }
    });
}

pub fn superpixel(
    decoded: &Decoded,
    cfa: Cfa,
    crop: Crop,
    black: u16,
    white: u16,
    threads: usize,
) -> Result<Level1, Error> {
    td_photo_core::develop::superpixel::<Workers>(decoded, cfa, crop, black, white, threads)
}

pub fn bilinear(source: &Source<'_>, region: Region, threads: usize) -> Result<Level1, Error> {
    td_photo_core::develop::bilinear::<Workers>(source, region, threads)
}

#[allow(clippy::too_many_arguments)]
pub fn export_band(
    source: &Source<'_>,
    export: &Export,
    first: usize,
    rows: usize,
    wb: [f32; 3],
    color: &CameraColor,
    transfer: &Transfer,
    params: &Params<'_>,
) -> Result<Rgb8, Error> {
    td_photo_core::develop::export_band::<Workers>(
        source, export, first, rows, wb, color, transfer, params,
    )
}

pub fn resample(
    src: &[f32],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    threads: usize,
) -> Result<Vec<f32>, Error> {
    td_photo_core::develop::resample::<Workers>(src, sw, sh, dw, dh, threads)
}

pub fn resample_u16(
    src: &[u16],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    threads: usize,
) -> Result<Vec<f32>, Error> {
    td_photo_core::develop::resample_u16::<Workers>(src, sw, sh, dw, dh, threads)
}

pub fn frame_maps(
    whole: &Level2,
    wb: [f32; 3],
    color: &CameraColor,
    params: &Params<'_>,
) -> Result<FrameMaps, Error> {
    td_photo_core::develop::frame_maps::<Workers>(whole, wb, color, params)
}

pub fn frame_base(
    level1: &Level1,
    crop: Option<[f32; 4]>,
    orientation: u16,
    wb: [f32; 3],
    color: &CameraColor,
    params: &Params<'_>,
) -> Result<FrameMaps, Error> {
    td_photo_core::develop::frame_base::<Workers>(level1, crop, orientation, wb, color, params)
}

pub fn shrink(image: Rgb8, width: usize, height: usize, threads: usize) -> Result<Rgb8, Error> {
    td_photo_core::develop::shrink::<Workers>(image, width, height, threads)
}

pub fn zoom_level2(
    level1: &Level1,
    view: Viewport,
    orientation: u16,
    threads: usize,
) -> Result<Level2, Error> {
    td_photo_core::develop::zoom_level2::<Workers>(level1, view, orientation, threads)
}

pub fn zoom_level2_full(
    source: &Source<'_>,
    view: Viewport,
    orientation: u16,
    threads: usize,
) -> Result<Level2, Error> {
    td_photo_core::develop::zoom_level2_full::<Workers>(source, view, orientation, threads)
}

pub fn level2(
    level1: &Level1,
    crop: Option<[f32; 4]>,
    long_edge: usize,
    orientation: u16,
    threads: usize,
) -> Result<Level2, Error> {
    td_photo_core::develop::level2::<Workers>(level1, crop, long_edge, orientation, threads)
}

pub fn level3(
    level2: &Level2,
    wb: [f32; 3],
    color: &CameraColor,
    transfer: &Transfer,
    params: &Params<'_>,
) -> Result<Rgb8, Error> {
    td_photo_core::develop::level3::<Workers>(level2, wb, color, transfer, params)
}

#[allow(clippy::too_many_arguments)]
pub fn render(
    level1: &Level1,
    crop: Option<[f32; 4]>,
    long_edge: usize,
    orientation: u16,
    wb: [f32; 3],
    color: &CameraColor,
    transfer: &Transfer,
    params: &Params<'_>,
) -> Result<Rgb8, Error> {
    td_photo_core::develop::render::<Workers>(
        level1,
        crop,
        long_edge,
        orientation,
        wb,
        color,
        transfer,
        params,
    )
}
