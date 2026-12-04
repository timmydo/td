#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! The AV1 encoder: its frames' geometry, the streams it writes for a
//! range of shapes and qualities, their reconstruction against the
//! source, and, with a `dav1d` on `PATH`, that a real decoder shows
//! exactly the picture the encoder reconstructed for itself. Without one
//! the decoder leg is skipped, saying so, not failed: the gate's sandbox
//! has no dav1d.

use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use td_photo::image::IMAGE_RESERVATIONS;

use td_photo::av1::{qindex, Encoder, Geometry, Reconstruction};
use td_photo::avif;

#[test]
fn worker_rows_share_the_callers_allowance() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use td_alloc::{Alloc, Reservations};

    struct Count(AtomicUsize);
    impl Reservations for Count {
        fn admit_allocation(&self) -> Result<(), td_alloc::Error> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    fn encode(
        threads: usize,
        finish: &(impl Reservations + Sync),
    ) -> Result<Vec<u8>, td_photo::av1::Error> {
        let mut encoder = Encoder::new(&IMAGE_RESERVATIONS, 8, 128, 50, threads)?;
        encoder.encode_rows(&IMAGE_RESERVATIONS, &[128; 8 * 128 * 3])?;
        encoder.finish(finish)
    }

    let count = Count(AtomicUsize::new(0));
    let expected = encode(1, &count).unwrap();
    let attempts = count.0.load(Ordering::Relaxed);
    assert!(attempts > 1);
    td_alloc::with_reservation_limit(0, || {
        assert!(matches!(
            encode(2, &Alloc::new(attempts - 1)),
            Err(td_photo::av1::Error::Allocation)
        ));
        assert_eq!(encode(2, &Alloc::new(attempts)).unwrap(), expected);
    });

    let mut encoder = Encoder::new(&IMAGE_RESERVATIONS, 8, 64, 50, 1).unwrap();
    assert!(matches!(
        encoder.encode_rows(&Alloc::new(0), &[0; 8 * 64 * 3]),
        Err(td_photo::av1::Error::Allocation)
    ));
    assert!(matches!(
        encoder.encode_rows(&IMAGE_RESERVATIONS, &[]),
        Err(td_photo::av1::Error::Allocation)
    ));
    assert!(matches!(
        encoder.finish(&IMAGE_RESERVATIONS),
        Err(td_photo::av1::Error::Allocation)
    ));
}

#[test]
fn a_worker_refusal_during_row_feeding_ends_the_frame() {
    use td_av1::intra::{Job, Runner};
    use td_photo::av1::{Error, PhotoLock, PhotoRunner};

    // Execute the batch on a different thread even when only one job is ready.
    struct Worker;
    impl Runner for Worker {
        type Lock<T> = PhotoLock<T>;
        type Signal = std::sync::Condvar;
        fn wait_while<'a, T>(
            signal: &Self::Signal,
            progress: &'a PhotoLock<T>,
            pending: impl Fn(&T) -> bool,
        ) -> std::sync::MutexGuard<'a, T> {
            PhotoRunner::wait_while(signal, progress, pending)
        }
        fn notify_all(signal: &Self::Signal) {
            PhotoRunner::notify_all(signal);
        }
        fn run(jobs: Vec<Job<'_, Self>>, _: usize) {
            std::thread::scope(|scope| {
                scope
                    .spawn(move || {
                        for job in jobs.into_iter().rev() {
                            job.run();
                        }
                    })
                    .join()
                    .unwrap();
            });
        }
    }
    struct CallerOnly(std::thread::ThreadId);
    impl td_alloc::Reservations for CallerOnly {
        fn admit_allocation(&self) -> Result<(), td_alloc::Error> {
            if std::thread::current().id() == self.0 {
                Ok(())
            } else {
                Err(td_alloc::Error)
            }
        }
    }
    let caller = CallerOnly(std::thread::current().id());
    let mut encoder = td_av1::intra::Encoder::<Worker>::new(&caller, 8, 256, 50, 1).unwrap();
    assert_eq!(
        encoder.encode_rows(&caller, &[128; 8 * 256 * 3]),
        Err(Error::Allocation)
    );
    assert_eq!(
        encoder.encode_rows(&IMAGE_RESERVATIONS, &[]),
        Err(Error::Allocation)
    );
    assert_eq!(encoder.finish(&IMAGE_RESERVATIONS), Err(Error::Allocation));
}

fn scratch(name: &str) -> std::path::PathBuf {
    // One directory to a stream, so a test removing its own never takes
    // one a parallel test is writing into.
    let dir = std::env::temp_dir().join(format!("td-photo-av1-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A synthetic photo: a soft gradient with a few edges and some noise.
fn picture(width: usize, height: usize) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(width * height * 3);
    let mut seed = 0x9E3779B97F4A7C15u64;
    for y in 0..height {
        for x in 0..width {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let noise = ((seed >> 60) as i32) - 8;
            let edge = if (x / 23 + y / 17) % 3 == 0 { 40 } else { 0 };
            let r = (x * 255 / width.max(1)) as i32 + noise;
            let g = (y * 255 / height.max(1)) as i32 + edge + noise;
            let b = ((x + y) * 128 / (width + height)) as i32 + 64 - edge / 2;
            rgb.push(r.clamp(0, 255) as u8);
            rgb.push(g.clamp(0, 255) as u8);
            rgb.push(b.clamp(0, 255) as u8);
        }
    }
    rgb
}

/// Ramps from black to a colour in 32-pixel cells, each cell's colour
/// and direction its own, so chroma follows luma with every sign in
/// blocks on and past the picture's edges.
fn hues(width: usize, height: usize) -> Vec<u8> {
    const COLOURS: [[i32; 3]; 12] = [
        [0, 0, 255],
        [255, 0, 0],
        [255, 0, 255],
        [0, 255, 0],
        [0, 255, 255],
        [255, 255, 0],
        [255, 128, 0],
        [128, 128, 255],
        // One chroma plane flat under BT.601: Cr twice, then Cb twice.
        [100, 70, 255],
        [200, 239, 0],
        [255, 0, 86],
        [0, 200, 132],
    ];
    let mut rgb = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        for x in 0..width {
            let cell = x / 32 * 5 + y / 32 * 3;
            let colour = COLOURS[cell % COLOURS.len()];
            let (u, v) = (x % 32, y % 32);
            let t = match cell % 3 {
                0 => u,
                1 => v,
                _ => (u + v) / 2,
            } as i32;
            for c in colour {
                rgb.push((16 + c * t / 40) as u8);
            }
        }
    }
    rgb
}

/// Encodes a synthetic picture, feeding rows in uneven pieces.
fn encode(width: usize, height: usize, quality: u8, threads: usize) -> (Vec<u8>, Reconstruction) {
    encode_tiled(width, height, quality, threads, (0, 0))
}

/// `encode`, asking for at least `tiles`' columns and rows, log2.
fn encode_tiled(
    width: usize,
    height: usize,
    quality: u8,
    threads: usize,
    tiles: (u32, u32),
) -> (Vec<u8>, Reconstruction) {
    encode_rgb(
        &picture(width, height),
        width,
        height,
        quality,
        threads,
        tiles,
    )
}

/// `encode_tiled` of a given picture.
fn encode_rgb(
    rgb: &[u8],
    width: usize,
    height: usize,
    quality: u8,
    threads: usize,
    (cols_log2, rows_log2): (u32, u32),
) -> (Vec<u8>, Reconstruction) {
    let geometry =
        Geometry::tiled(&IMAGE_RESERVATIONS, width, height, cols_log2, rows_log2).unwrap();
    let mut encoder = Encoder::with_geometry(geometry, quality, threads).unwrap();
    encoder.keep_reconstruction();
    let row = width * 3;
    let mut at = 0;
    let mut piece = 7;
    while at < rgb.len() {
        let end = (at + piece * row).min(rgb.len());
        encoder
            .encode_rows(&IMAGE_RESERVATIONS, &rgb[at..end])
            .unwrap();
        at = end;
        piece = piece * 3 % 61 + 1;
    }
    let (obus, reconstruction) = encoder.finish_with(&IMAGE_RESERVATIONS).unwrap();
    (obus, reconstruction.unwrap())
}

/// The `dav1d` on `PATH`, looked up once. Its absence is written to
/// stderr directly, which libtest does not capture, so a run that skipped
/// the decoder says so.
fn dav1d_binary() -> Option<&'static PathBuf> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            let found = td_fs::executable_on_path("dav1d");
            if found.is_none() {
                let _ = writeln!(
                    std::io::stderr(),
                    "dav1d not found on PATH: the AV1 decode oracle is skipped"
                );
            }
            found
        })
        .as_ref()
}

/// Decodes the OBUs with dav1d (a section-5 stream led by a temporal
/// delimiter) to raw 4:2:0 planes, or `None` without the binary.
fn dav1d(obus: &[u8], name: &str) -> Option<Vec<u8>> {
    let dav1d = dav1d_binary()?;
    let dir = scratch(name);
    let (input, output) = (dir.join("stream.obu"), dir.join("stream.yuv"));
    let mut stream = vec![0x12, 0x00];
    stream.extend_from_slice(obus);
    std::fs::write(&input, &stream).unwrap();
    let status = Command::new(dav1d)
        .arg("-q")
        .arg("-i")
        .arg(&input)
        .arg("-o")
        .arg(&output)
        .arg("--muxer")
        .arg("yuv")
        .status()
        .expect("dav1d runs");
    assert!(status.success(), "dav1d refused {name}");
    let decoded = std::fs::read(&output).unwrap();
    // The files are for the decoder; a failure above keeps them to look
    // at.
    std::fs::remove_file(&input).unwrap();
    std::fs::remove_file(&output).unwrap();
    let _ = std::fs::remove_dir(&dir);
    Some(decoded)
}

/// The luma peak signal-to-noise ratio of a reconstruction against the
/// picture it was made from, in decibels.
fn luma_psnr(rgb: &[u8], reconstruction: &Reconstruction) -> f64 {
    let (w, h) = (reconstruction.width, reconstruction.height);
    let mut sse = 0f64;
    for y in 0..h {
        for x in 0..w {
            let at = (y * w + x) * 3;
            let (r, g, b) = (
                i32::from(rgb[at]),
                i32::from(rgb[at + 1]),
                i32::from(rgb[at + 2]),
            );
            let luma = (77 * r + 150 * g + 29 * b + 128) >> 8;
            let d = f64::from(luma - i32::from(reconstruction.planes[0][y * w + x]));
            sse += d * d;
        }
    }
    let mse = sse / (w * h) as f64;
    if mse == 0.0 {
        99.0
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

#[test]
fn the_geometry_tiles_as_the_level_rules_require() {
    // A frame up to 4096 wide and the tile area is one tile.
    let g = Geometry::new(&IMAGE_RESERVATIONS, 640, 480).unwrap();
    assert_eq!(g.mi_grid(), (160, 120));
    assert_eq!(g.sb_grid(), (10, 8));
    assert_eq!((g.tile_cols(), g.tile_rows()), (1, 1));
    assert_eq!(g.level(), 4);
    assert_eq!(
        Geometry::new(&IMAGE_RESERVATIONS, 640, 400)
            .unwrap()
            .level(),
        1
    );
    let g = Geometry::new(&IMAGE_RESERVATIONS, 4096, 1024).unwrap();
    assert_eq!((g.tile_cols(), g.tile_rows()), (1, 1));
    assert_eq!(g.level(), 12);
    // Wider than 4096 needs two columns, of 47 superblocks here, and
    // the area rule then two rows.
    let g = Geometry::new(&IMAGE_RESERVATIONS, 6000, 4000).unwrap();
    assert_eq!(g.tile_col_starts(), [0, 47, 94]);
    assert_eq!(g.tile_row_starts(), [0, 32, 63]);
    assert_eq!(g.level(), 16);
    // Sixty-five superblocks across go in two columns, the last the
    // remainder; the area rule asks for one row, but the column's 33
    // rounded up past its share passes the tile area, so the rows
    // split again.
    let g = Geometry::new(&IMAGE_RESERVATIONS, 4160, 4480).unwrap();
    assert_eq!(g.tile_col_starts(), [0, 33, 65]);
    assert_eq!(g.tile_row_starts(), [0, 35, 70]);
    let g = Geometry::new(&IMAGE_RESERVATIONS, 4160, 8).unwrap();
    assert_eq!(g.tile_col_starts(), [0, 33, 65]);
    assert_eq!(g.level(), 4);
    // Past level 6 the columns and rows both grow.
    let g = Geometry::new(&IMAGE_RESERVATIONS, 16384, 16384).unwrap();
    assert_eq!((g.tile_cols(), g.tile_rows()), (4, 8));
    let g = Geometry::new(&IMAGE_RESERVATIONS, 9217, 14721).unwrap();
    assert_eq!(g.sb_grid(), (145, 231));
    assert_eq!(g.tile_col_starts(), [0, 37, 74, 111, 145]);
    assert_eq!(g.tile_row_starts(), [0, 58, 116, 174, 231]);
    assert_eq!(g.level(), 31);
    // Tiles on request, no more than the superblocks allow, and the
    // level accounts for them.
    let g = Geometry::tiled(&IMAGE_RESERVATIONS, 300, 300, 0, 1).unwrap();
    assert_eq!((g.tile_cols(), g.tile_rows()), (1, 2));
    assert_eq!(g.tile_row_starts(), [0, 3, 5]);
    let g = Geometry::tiled(&IMAGE_RESERVATIONS, 300, 300, 4, 4).unwrap();
    assert_eq!(g.tile_col_starts(), [0, 1, 2, 3, 4, 5]);
    assert_eq!(g.tile_row_starts(), [0, 1, 2, 3, 4, 5]);
    let g = Geometry::tiled(&IMAGE_RESERVATIONS, 520, 64, 1, 0).unwrap();
    assert_eq!(g.tile_col_starts(), [0, 5, 9]);
    assert_eq!(
        Geometry::tiled(&IMAGE_RESERVATIONS, 300, 300, 0, 4)
            .unwrap()
            .level(),
        0
    );
    // Twenty tiles are more than level 3 allows.
    assert_eq!(
        Geometry::tiled(&IMAGE_RESERVATIONS, 640, 640, 1, 4)
            .unwrap()
            .level(),
        8
    );
    assert_eq!(
        Geometry::new(&IMAGE_RESERVATIONS, 16384, 16384)
            .unwrap()
            .level(),
        31
    );
    assert!(Geometry::new(&IMAGE_RESERVATIONS, 0, 10).is_err());
    assert!(Geometry::new(&IMAGE_RESERVATIONS, 10, 16385).is_err());
    assert_eq!(qindex(100), 1);
    assert_eq!(qindex(1), 255);
    assert_eq!(qindex(50), 129);
    for q in 2..=100u8 {
        assert!(qindex(q) < qindex(q - 1));
    }
}

#[test]
fn every_shape_codes_and_decodes_to_the_encoders_own_reconstruction() {
    for (width, height, quality, threads, tiles) in [
        (64, 64, 80, 1, (0, 0)),
        (1, 1, 50, 1, (0, 0)),
        (7, 5, 90, 1, (0, 0)),
        (128, 64, 80, 1, (0, 0)),
        (64, 40, 80, 1, (0, 0)),
        (40, 64, 80, 1, (0, 0)),
        (65, 33, 30, 1, (0, 0)),
        (97, 61, 1, 1, (0, 0)),
        (150, 90, 22, 2, (0, 0)),
        (200, 130, 70, 2, (0, 0)),
        (300, 70, 95, 1, (0, 0)),
        (520, 40, 60, 2, (0, 0)),
        (4160, 8, 50, 1, (0, 0)),
        // Ten superblock rows over two batches on two threads, one and
        // two superblocks wide.
        (60, 600, 40, 2, (0, 0)),
        (130, 600, 40, 2, (0, 0)),
        // Tile rows: two, and one per superblock row with two columns;
        // columns one superblock wide.
        (200, 200, 75, 1, (0, 1)),
        (520, 150, 60, 2, (1, 2)),
        (300, 130, 50, 3, (4, 0)),
    ] {
        let name = format!("p{width}x{height}q{quality}t{tiles:?}");
        let (obus, reconstruction) = encode_tiled(width, height, quality, threads, tiles);
        assert!(obus.len() > 10, "{name}");
        assert_eq!(reconstruction.width, width);
        assert_eq!(reconstruction.height, height);
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        assert_eq!(reconstruction.planes[0].len(), width * height);
        assert_eq!(reconstruction.planes[1].len(), cw * ch);
        decodes_as_reconstructed(&obus, &reconstruction, &name);
    }
}

/// Asserts dav1d's decode is the encoder's reconstruction, if it runs.
fn decodes_as_reconstructed(obus: &[u8], reconstruction: &Reconstruction, name: &str) {
    if let Some(decoded) = dav1d(obus, name) {
        let mut planes = Vec::new();
        for plane in &reconstruction.planes {
            planes.extend_from_slice(plane);
        }
        assert_eq!(decoded.len(), planes.len(), "{name}");
        let mismatch = decoded.iter().zip(&planes).position(|(a, b)| a != b);
        assert_eq!(mismatch, None, "{name}: dav1d differs from the encoder");
    }
}

#[test]
fn chroma_from_luma_decodes_with_every_sign_and_past_the_edges() {
    // Colour ramps make chroma from luma win with each pair of alpha
    // signs, in 32-pixel blocks the right and bottom edges cut.
    for (width, height, quality) in [
        (184, 120, 15),
        (184, 120, 40),
        (184, 120, 80),
        (90, 250, 60),
    ] {
        let name = format!("h{width}x{height}q{quality}");
        let rgb = hues(width, height);
        let (obus, reconstruction) = encode_rgb(&rgb, width, height, quality, 1, (0, 0));
        decodes_as_reconstructed(&obus, &reconstruction, &name);
    }
}

/// Hard content for the filters: full-range noise, a flat field with
/// one hard diagonal edge and speckles, or a gradient under noise and a
/// chroma checkerboard.
fn hard(kind: usize, width: usize, height: usize) -> Vec<u8> {
    let mut seed = 0x1234_5678u64 + kind as u64;
    let mut next = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as i32
    };
    let mut rgb = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        for x in 0..width {
            let px = match kind {
                0 => [next() & 255, next() & 255, next() & 255],
                1 => {
                    let v = if x * 3 > y * 2 + width / 2 { 220 } else { 30 };
                    let s = if (x * 7 + y * 13) % 97 == 0 { 255 } else { v };
                    [s, v, 255 - s]
                }
                _ => {
                    let n = next() % 40 - 20;
                    let c = if (x / 3 + y / 3) % 2 == 0 { 60 } else { -60 };
                    [
                        (x * 255 / width) as i32 + n + c,
                        (y * 255 / height) as i32 + n,
                        128 - c + n,
                    ]
                }
            };
            for c in px {
                rgb.push(c.clamp(0, 255) as u8);
            }
        }
    }
    rgb
}

/// Gratings at an angle of their own in each `cell`, so directional
/// modes win at turned angles: in luma (red square or sinusoidal, blue
/// at another angle), or, with `chroma`, in chroma alone, blue against
/// red at a luma held level.
fn gratings(width: usize, height: usize, cell: usize, chroma: bool) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        for x in 0..width {
            let c = ((x / cell) * 131 + (y / cell) * 71) % 360;
            let th = (c as f64).to_radians();
            let period = 3.0 + (c % 7) as f64 * 1.7;
            let along = |th: f64, period: f64| {
                ((x as f64 * th.cos() + y as f64 * th.sin()) * std::f64::consts::TAU / period).sin()
            };
            let p = along(th, period);
            let px = if chroma {
                // BT.601 luma 128 whatever the red and blue.
                let (r, b) = (128.0 + 100.0 * p, 128.0 - 100.0 * p);
                [r, (128.0 - 0.299 * r - 0.114 * b) / 0.587, b]
            } else {
                let s = if c.is_multiple_of(2) { p.signum() } else { p };
                [
                    128.0 + 120.0 * s,
                    128.0 + 110.0 * p,
                    128.0 + 100.0 * along(th + 0.7, period * 1.5),
                ]
            };
            rgb.extend(px.map(|v| v.clamp(0.0, 255.0) as u8));
        }
    }
    rgb
}

#[test]
fn turned_angles_decode_on_gratings() {
    // Every directional mode of both planes at nonzero deltas, blocks
    // on the right and bottom edges reading replicated above-right and
    // below-left pixels among them, and 32x32s past both, whose edges the
    // filter cuts where the frame does; at 320x320 blocks on a
    // superblock's top right read the next superblock's row above.
    for (width, height, cell, quality, chroma) in [
        (320, 320, 8, 70, false),
        (97, 61, 16, 20, false),
        (118, 87, 32, 30, false),
        (118, 87, 32, 60, true),
        (131, 257, 8, 45, false),
        (300, 190, 32, 70, false),
        (257, 9, 16, 95, false),
        (193, 129, 16, 60, true),
        (300, 190, 32, 80, true),
    ] {
        let name = format!("a{width}x{height}c{cell}q{quality}{chroma}");
        let rgb = gratings(width, height, cell, chroma);
        let (obus, reconstruction) = encode_rgb(&rgb, width, height, quality, 1, (0, 0));
        decodes_as_reconstructed(&obus, &reconstruction, &name);
    }
}

/// Bands a block high or wide, alternating by 64x64, each a ramp of its
/// own: content the halvings win on, as `av1`'s unit test of them asserts
/// on the same pixels.
fn bands(width: usize, height: usize, band: usize) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        for x in 0..width {
            let (row, col) = ((y / band) as i32, (x / band) as i32);
            let across = 40 + (row * 57) % 150 + x as i32 * (row % 5 - 2) / 3;
            let down = 40 + (col * 37) % 150 + y as i32 * (col % 5 - 2) / 3;
            let v = if (x / 64 + y / 64) % 2 == 0 {
                across
            } else {
                down
            };
            let v = v.clamp(0, 255) as u8;
            rgb.extend([v, v / 2 + 60, 255 - v]);
        }
    }
    rgb
}

#[test]
fn halved_blocks_decode_past_the_edges() {
    // Horizontal and vertical halves of 32x32s and 16x16s, some past the
    // frame's right edge (118 wide) and bottom (125 and 61 high).
    for (width, height, band, quality) in [
        (118, 128, 16, 20),
        (118, 128, 16, 40),
        (184, 125, 16, 60),
        (86, 61, 8, 20),
    ] {
        let name = format!("b{width}x{height}b{band}q{quality}");
        let rgb = bands(width, height, band);
        let (obus, reconstruction) = encode_rgb(&rgb, width, height, quality, 1, (0, 0));
        decodes_as_reconstructed(&obus, &reconstruction, &name);
    }
}

/// A smooth curved ramp in every plane: content a 64x64 is coded whole
/// on, with a residual its prediction leaves.
fn ramp(width: usize, height: usize) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        for x in 0..width {
            let (x, y) = (x as i32, y as i32);
            let v = 30 + x / 2 + (x - 96) * (x - 96) / 200 + y / 3;
            let v = v.clamp(0, 255) as u8;
            rgb.extend([v, 255 - v / 2, v / 3 + 50]);
        }
    }
    rgb
}

#[test]
fn whole_64x64_blocks_decode() {
    // 64x64s coded whole, with coefficients and chroma modes without
    // CfL, as `av1`'s unit test finds them; beside the frame's right
    // and bottom edges, where the 64x64 nodes split; and in a second
    // tile and over threads.
    for (width, height, quality, threads, tiles) in [
        (192, 128, 20, 1, (0, 0)),
        (192, 128, 50, 1, (0, 0)),
        (200, 130, 35, 1, (0, 0)),
        (320, 192, 30, 2, (1, 0)),
    ] {
        let name = format!("w{width}x{height}q{quality}t{tiles:?}");
        let rgb = ramp(width, height);
        let (obus, reconstruction) = encode_rgb(&rgb, width, height, quality, threads, tiles);
        decodes_as_reconstructed(&obus, &reconstruction, &name);
    }
}

/// Four-pixel cells of unrelated colours.
fn cells(width: usize, height: usize) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(width * height * 3);
    for y in 0..height {
        for x in 0..width {
            let (row, col) = ((y / 4) as u32, (x / 4) as u32);
            let h =
                (row.wrapping_mul(2654435761) ^ col.wrapping_mul(40503)).wrapping_mul(2246822519);
            let (v, w) = ((h >> 24) as u8, (h >> 8) as u8);
            rgb.extend([v, w, v / 2 + w / 3]);
        }
    }
    rgb
}

#[test]
fn blocks_under_8x8_decode() {
    // 4x4s, 8x4s and 4x8s, the last of each 8x8 carrying its chroma, on
    // bands `av1`'s unit test finds them in, past the right and bottom
    // edges too; and on cells, whose chroma reads its left edge where the
    // bands' 4-wide blocks predict vertically, at the frame's left edge
    // and a second tile's.
    let bands =
        [(128, 128, 4), (128, 128, 8), (118, 125, 8), (86, 61, 4)].map(|(width, height, band)| {
            (
                format!("s{width}x{height}b{band}"),
                width,
                height,
                bands(width, height, band),
            )
        });
    let cells = [(64, 64), (520, 64)].map(|(width, height)| {
        (
            format!("c{width}x{height}"),
            width,
            height,
            cells(width, height),
        )
    });
    for (name, width, height, rgb) in bands.into_iter().chain(cells) {
        let (obus, reconstruction) = encode_rgb(&rgb, width, height, 97, 1, (0, 0));
        decodes_as_reconstructed(&obus, &reconstruction, &name);
    }
}

#[test]
fn the_filters_decode_on_hard_content() {
    // The strongest CDEF strengths meet noise, a hard edge and a
    // chroma checkerboard: each case was one of a wide adversarial
    // sweep's that caught a mistake in a rarely taken path (the clamp
    // to the taps' range, the variance's cap, luma's direction kept
    // when its adjusted strength is zero).
    for (kind, width, height, quality, tiles) in [
        (0, 257, 131, 1, (0, 0)),
        (1, 127, 129, 1, (0, 0)),
        (1, 127, 129, 8, (0, 0)),
        (0, 300, 300, 1, (0, 1)),
        (2, 300, 300, 1, (0, 1)),
        (2, 520, 150, 22, (1, 2)),
    ] {
        let name = format!("k{kind}w{width}h{height}q{quality}");
        let rgb = hard(kind, width, height);
        let (obus, reconstruction) = encode_rgb(&rgb, width, height, quality, 1, tiles);
        decodes_as_reconstructed(&obus, &reconstruction, &name);
    }
}

#[test]
fn quality_buys_fidelity_and_costs_bytes() {
    let rgb = picture(160, 96);
    let mut last_size = 0;
    let mut last_psnr = 0.0;
    for quality in [10, 40, 70, 95] {
        let (obus, reconstruction) = encode(160, 96, quality, 1);
        let psnr = luma_psnr(&rgb, &reconstruction);
        eprintln!("quality {quality}: {} bytes, {psnr:.2} dB", obus.len());
        assert!(obus.len() > last_size, "quality {quality} cost no more");
        assert!(psnr > last_psnr, "quality {quality} lost fidelity");
        last_size = obus.len();
        last_psnr = psnr;
    }
    assert!(last_psnr > 40.0, "{last_psnr}");
}

/// `f(n)` over a payload, most significant bit first.
fn bits(payload: &[u8], at: &mut usize, n: usize) -> u32 {
    let mut value = 0;
    for _ in 0..n {
        let bit = (payload[*at / 8] >> (7 - *at % 8)) & 1;
        value = (value << 1) | u32::from(bit);
        *at += 1;
    }
    value
}

#[test]
fn the_stream_opens_with_the_documented_headers() {
    let (obus, _) = encode(64, 48, 80, 1);
    // A sequence header OBU with a size field, then a frame OBU.
    assert_eq!(obus[0], 0x0A);
    let seq_len = usize::from(obus[1]);
    assert_eq!(obus[2 + seq_len], 0x32);
    let seq = &obus[2..2 + seq_len];
    let mut at = 0;
    assert_eq!(bits(seq, &mut at, 3), 0, "seq_profile");
    assert_eq!(bits(seq, &mut at, 1), 1, "still_picture");
    assert_eq!(bits(seq, &mut at, 1), 1, "reduced_still_picture_header");
    assert_eq!(bits(seq, &mut at, 5), 0, "seq_level_idx");
    assert_eq!(bits(seq, &mut at, 4), 15, "frame_width_bits_minus_1");
    assert_eq!(bits(seq, &mut at, 4), 15, "frame_height_bits_minus_1");
    assert_eq!(bits(seq, &mut at, 16), 63, "max_frame_width_minus_1");
    assert_eq!(bits(seq, &mut at, 16), 47, "max_frame_height_minus_1");
    assert_eq!(bits(seq, &mut at, 2), 0, "128x128, filter intra");
    assert_eq!(bits(seq, &mut at, 1), 1, "enable_intra_edge_filter");
    assert_eq!(bits(seq, &mut at, 1), 0, "enable_superres");
    assert_eq!(bits(seq, &mut at, 1), 1, "enable_cdef");
    assert_eq!(bits(seq, &mut at, 1), 0, "enable_restoration");
    assert_eq!(bits(seq, &mut at, 2), 0, "high_bitdepth, mono_chrome");
    assert_eq!(bits(seq, &mut at, 1), 1, "color_description_present_flag");
    assert_eq!(bits(seq, &mut at, 8), 1, "color_primaries BT.709");
    assert_eq!(bits(seq, &mut at, 8), 13, "transfer_characteristics sRGB");
    assert_eq!(bits(seq, &mut at, 8), 6, "matrix_coefficients BT.601");
    assert_eq!(bits(seq, &mut at, 1), 1, "color_range full");
    assert_eq!(bits(seq, &mut at, 2), 0, "chroma_sample_position");
    assert_eq!(
        bits(seq, &mut at, 2),
        0,
        "separate_uv_delta_q, film_grain_params_present"
    );
    assert_eq!(bits(seq, &mut at, 1), 1, "trailing one");
    assert_eq!(seq.len(), at.div_ceil(8));
}

#[test]
fn the_encoder_refuses_rows_that_do_not_fit() {
    let mut encoder = Encoder::new(&IMAGE_RESERVATIONS, 8, 4, 50, 1).unwrap();
    assert!(encoder
        .encode_rows(&IMAGE_RESERVATIONS, &[0; 8 * 3 + 1])
        .is_err());
    assert!(encoder
        .encode_rows(&IMAGE_RESERVATIONS, &[0; 8 * 3 * 5])
        .is_err());
    encoder
        .encode_rows(&IMAGE_RESERVATIONS, &[0; 8 * 3 * 3])
        .unwrap();
    assert!(encoder.finish(&IMAGE_RESERVATIONS).is_err());
    assert!(Encoder::new(&IMAGE_RESERVATIONS, 0, 4, 50, 1).is_err());
}

#[test]
#[ignore = "explicit encoder timing over a 24-megapixel picture"]
fn bench() {
    let (w, h) = (6000, 4000);
    let rgb = picture(w, h);
    for threads in [1, 8] {
        let start = std::time::Instant::now();
        let mut encoder = Encoder::new(&IMAGE_RESERVATIONS, w, h, 80, threads).unwrap();
        encoder.encode_rows(&IMAGE_RESERVATIONS, &rgb).unwrap();
        let obus = encoder.finish(&IMAGE_RESERVATIONS).unwrap();
        eprintln!(
            "{w}x{h} threads {threads}: {} bytes in {:?}",
            obus.len(),
            start.elapsed()
        );
    }
}

/// AVIF against the JPEG encoder export uses, td-jpeg's, over the camera thumbnail
/// fixture, at matched qualities: bytes and luma PSNR.
#[test]
#[ignore = "explicit size and PSNR report against td-jpeg"]
fn compare_with_jpeg() {
    let data = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../td-jpeg/tests/fixtures/z8-thumb.jpg"
    ))
    .unwrap();
    let source = td_jpeg::decode(&IMAGE_RESERVATIONS, &data, td_jpeg::Scale::Full).unwrap();
    let (w, h) = (source.width, source.height);
    eprintln!("source {w}x{h}");
    for quality in [30, 50, 70, 85, 92, 97] {
        let mut encoder = Encoder::new(&IMAGE_RESERVATIONS, w, h, quality, 1).unwrap();
        encoder.keep_reconstruction();
        encoder
            .encode_rows(&IMAGE_RESERVATIONS, &source.data)
            .unwrap();
        let (obus, reconstruction) = encoder.finish_with(&IMAGE_RESERVATIONS).unwrap();
        let avif_psnr = luma_psnr(&source.data, &reconstruction.unwrap());
        let mut je = td_jpeg::Encoder::new(w, h, quality).unwrap();
        je.encode_rows(&source.data, &td_jpeg::InOrder).unwrap();
        let jpg = je.finish(&td_jpeg::InOrder).unwrap();
        let back = td_jpeg::decode(&IMAGE_RESERVATIONS, &jpg, td_jpeg::Scale::Full).unwrap();
        let mut sse = 0f64;
        for (a, b) in source
            .data
            .as_chunks::<3>()
            .0
            .iter()
            .zip(back.data.as_chunks::<3>().0)
        {
            let la =
                (77 * i32::from(a[0]) + 150 * i32::from(a[1]) + 29 * i32::from(a[2]) + 128) >> 8;
            let lb =
                (77 * i32::from(b[0]) + 150 * i32::from(b[1]) + 29 * i32::from(b[2]) + 128) >> 8;
            sse += f64::from((la - lb) * (la - lb));
        }
        let jpeg_psnr = 10.0 * (255.0 * 255.0 / (sse / (w * h) as f64)).log10();
        eprintln!(
            "q{quality}: avif {} bytes {avif_psnr:.2} dB | jpeg {} bytes {jpeg_psnr:.2} dB",
            obus.len(),
            jpg.len()
        );
    }
}

/// FNV-1a-64 of the bytes.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// The streams and their reconstructions are the bytes dav1d decoded
/// once: the hashes were recorded from a run with dav1d on `PATH` and
/// every decode exact, so a change to any emitted symbol, or to the
/// filtered pixels of these pictures, reds here with or without the
/// decoder and is verified against it again before the hash moves. The coarse cases filter at
/// the strongest strengths. The thread count is not in the bytes, nor
/// where the batches of superblock rows end: one thread's batches are
/// four rows, three threads' twelve.
#[test]
fn the_streams_are_the_bytes_dav1d_decoded() {
    for (width, height, quality, tiles, hash) in [
        (65, 33, 30, (0, 0), 0xfda2f434c8fa3cbau64),
        (520, 40, 60, (1, 0), 0x8f0fa319538a8f50),
        (200, 200, 75, (0, 1), 0xcf61837a521661c6),
        (67, 45, 15, (0, 0), 0xda15606197a91103),
        (130, 70, 1, (0, 0), 0xabc6d4c9419aee08),
        (200, 330, 50, (0, 0), 0xcfe9360deb33c292),
    ] {
        let name = format!("g{width}x{height}q{quality}t{tiles:?}");
        let (obus, reconstruction) = encode_tiled(width, height, quality, 1, tiles);
        assert_eq!(
            encode_tiled(width, height, quality, 3, tiles).0,
            obus,
            "{name}: the thread count changes the bytes"
        );
        if let Some(decoded) = dav1d(&obus, &name) {
            let mut planes = Vec::new();
            for plane in &reconstruction.planes {
                planes.extend_from_slice(plane);
            }
            assert_eq!(decoded, planes, "{name}: dav1d differs from the encoder");
        }
        let mut bytes = obus;
        for plane in &reconstruction.planes {
            bytes.extend_from_slice(plane);
        }
        assert_eq!(fnv(&bytes), hash, "{name}: {:#018x}", fnv(&bytes));
    }
}

/// The container carries the stream where its `iloc` says, and the
/// stream it carries decodes: the item's extent read back from the file
/// is the OBUs, and dav1d decodes them to the reconstruction.
#[test]
fn the_container_carries_the_stream_where_it_says() {
    let (width, height, quality) = (300, 200, 60);
    let (obus, reconstruction) = encode(width, height, quality, 2);
    let geometry = Geometry::new(&IMAGE_RESERVATIONS, width, height).unwrap();
    let data = avif::file(&geometry, &obus, None);
    assert!(data.starts_with(b"\0\0\0\x20ftypavif"), "{:?}", &data[..16]);
    let at = data.windows(4).position(|w| w == b"iloc").unwrap();
    let offset = u32::from_be_bytes(data[at + 18..at + 22].try_into().unwrap()) as usize;
    let length = u32::from_be_bytes(data[at + 22..at + 26].try_into().unwrap()) as usize;
    assert_eq!(&data[offset..offset + length], &obus[..]);
    assert_eq!(
        &data[offset - 8..offset - 4],
        &(length as u32 + 8).to_be_bytes()
    );
    assert_eq!(&data[offset - 4..offset], b"mdat");
    assert_eq!(offset + length, data.len());
    if let Some(decoded) = dav1d(&data[offset..offset + length], "container") {
        let mut planes = Vec::new();
        for plane in &reconstruction.planes {
            planes.extend_from_slice(plane);
        }
        assert_eq!(decoded, planes, "dav1d differs from the encoder");
    }
}
