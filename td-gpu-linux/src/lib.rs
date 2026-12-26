//! Linux amdgpu client images and fixed-scene diagnostics.
#![deny(unsafe_code)]

mod desktop;
mod mixed;
mod render;
mod sys;

pub use mixed::MixedImage;
pub use sys::{LinearPlane, RenderNode, SnapshotError, Snapshotter, Surface, SNAPSHOT_IOCTLS};
pub use td_gpu::client::Layout;

/// A rectangle at a byte offset in a private snapshot allocation.
#[derive(Clone, Copy)]
pub struct Placement {
    pub pitch: u32,
    pub offset: u32,
    pub bytes: u64,
}

use std::os::fd::AsFd;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use td_gpu::scene::Step;
use td_gpu::{Blit, Chip, Target};

const PAGE: u64 = 4096;
const SLOT: u64 = 256;
const BASE: u64 = 1 << 32;
const IB: u64 = BASE + PAGE;
const SOURCE: u64 = IB + PAGE;
const OUTPUT: u64 = SOURCE + PAGE;
type Page = [u32; 1024];
type Image = [Page; 4];
const CANARY: u32 = 0xa55a_baad;
const WIDTH: u16 = 65;
const HEIGHT: u16 = 4;
const STRIDE: usize = 80;
const INPUT_STRIDE: usize = 72;
const COLOR: [u8; 3] = [0x67, 0x23, 0xe1];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Error {
    Unsupported,
    OpenRenderNode(std::io::ErrorKind),
    Encoding,
    Log,
    System(sys::Request, i32),
    Mapping,
    Reset(u64),
    Fence,
    Timeout,
    Mismatch {
        word: usize,
        expected: u32,
        actual: u32,
    },
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
enum Pass {
    Fill,
    Copy,
    Over,
    Desktop,
    Move,
    Glyphs,
}
const SINGLE: &[Pass] = &[Pass::Fill, Pass::Copy, Pass::Over];

fn passes() -> impl Iterator<Item = Pass> {
    initial_passes().chain([Pass::Glyphs])
}

fn initial_passes() -> impl Iterator<Item = Pass> {
    SINGLE.iter().copied().chain([Pass::Desktop, Pass::Move])
}

impl Pass {
    fn bytes(self) -> u64 {
        if matches!(self, Self::Desktop | Self::Move) {
            3 * SLOT
        } else {
            SLOT
        }
    }

    fn offset(self) -> u64 {
        match self {
            Self::Fill => 0,
            Self::Copy => SLOT,
            Self::Over => 2 * SLOT,
            Self::Desktop => 3 * SLOT,
            Self::Move => 6 * SLOT,
            Self::Glyphs => 9 * SLOT,
        }
    }

    fn encode(self, chip: Chip, image: &mut Image) -> Result<()> {
        let program = BASE + self.offset();
        let target = Target {
            base: OUTPUT,
            bytes: PAGE,
            pitch: STRIDE as u32 * 4,
            width: WIDTH,
            height: HEIGHT,
        };
        let skip = if self == Self::Over { PAGE / 2 } else { 0 };
        let source = Target {
            base: SOURCE + skip,
            bytes: PAGE - skip,
            pitch: INPUT_STRIDE as u32 * 4,
            ..target
        };
        let step = match self {
            Self::Fill => chip.fill(program, target, COLOR).map(Step::Fill),
            Self::Copy => chip
                .blit(program, source, target, Blit::Copy)
                .map(Step::Copy),
            Self::Over => chip
                .blit(program, source, target, Blit::Over)
                .map(Step::Over),
            Self::Desktop | Self::Move => return desktop::encode(chip, image, self),
            Self::Glyphs => desktop::glyphs(chip, program).map(Step::Glyphs),
        }
        .map_err(|_| Error::Encoding)?;
        store(self, image, step)
    }
}

fn store(pass: Pass, image: &mut Image, step: Step) -> Result<()> {
    let program = match &step {
        Step::Fill(job) => job.program,
        Step::Copy(job) | Step::Over(job) => job.program,
        Step::Glyphs(job) => job.program,
        Step::Unused => return Err(Error::Encoding),
    };
    let [code, ibs, ..] = image;
    let index = (pass.offset() / SLOT) as usize;
    let slot = code
        .as_chunks_mut::<64>()
        .0
        .get_mut(index)
        .ok_or(Error::Encoding)?;
    slot.get_mut(..program.len())
        .ok_or(Error::Encoding)?
        .copy_from_slice(program);
    let ib = ibs
        .as_chunks_mut::<64>()
        .0
        .get_mut(index)
        .ok_or(Error::Encoding)?;
    td_gpu::batch::encode(&[step], ib).map_err(|_| Error::Encoding)?;
    Ok(())
}

fn prepare(chip: Chip, image: &mut Image) -> Result<()> {
    let [code, ibs, input, output] = image;
    code.fill(0xbf9f_0000); // S_CODE_END
    ibs.fill(0);
    output.fill(CANARY);
    let (copy, blend) = input.split_at_mut(512);
    for (i, (background, foreground)) in copy.iter_mut().zip(blend).enumerate() {
        let n = i as u8;
        *background = u32::from_le_bytes([!n, n, n.rotate_left(3), 0x5a]);
        // Include fully transparent, opaque, partial and over-range channels.
        let a = n.wrapping_mul(37);
        *foreground = u32::from_le_bytes([a / 2, n.wrapping_mul(19), a, a]);
    }
    for pass in passes() {
        pass.encode(chip, image)?;
    }
    Ok(())
}

fn over(dst: u32, src: u32) -> u32 {
    let [b, g, r, a] = src.to_le_bytes();
    let [db, dg, dr, _] = dst.to_le_bytes();
    let mix = |d: u8, s: u8| s.saturating_add((u16::from(d) * u16::from(255 - a) / 255) as u8);
    u32::from_le_bytes([mix(db, b), mix(dg, g), mix(dr, r), 0])
}

fn reference(pass: Pass, image: &mut Image) {
    if matches!(pass, Pass::Desktop | Pass::Move | Pass::Glyphs) {
        return;
    }
    let [_, _, input, output] = image;
    let [r, g, b] = COLOR;
    let (copy, blend) = input.split_at(input.len() / 2);
    let layer = if pass == Pass::Over { blend } else { copy };
    for (src, dst) in layer
        .as_chunks::<INPUT_STRIDE>()
        .0
        .iter()
        .zip(output.as_chunks_mut::<STRIDE>().0)
        .take(usize::from(HEIGHT))
    {
        for (&s, d) in src.iter().zip(dst).take(usize::from(WIDTH)) {
            *d = match pass {
                Pass::Fill => u32::from_le_bytes([b, g, r, 0]),
                Pass::Copy => s & 0xffffff,
                Pass::Over => over(*d, s),
                Pass::Desktop | Pass::Move | Pass::Glyphs => return,
            };
        }
    }
}

trait Device {
    fn upload(&self, image: &Image) -> Result<()>;
    fn state(&self) -> Result<()>;
    fn submit(&self, pass: Pass) -> Result<u64>;
    fn done(&self, seq: u64) -> Result<bool>;
    fn read(&self, image: &mut Image, pass: Pass) -> Result<()>;
    fn release(self) -> Result<()>;
}

fn submit(device: &impl Device, pass: Pass, budget: Duration) -> Result<(u64, Duration)> {
    timed(
        budget,
        || device.state(),
        || device.submit(pass),
        |seq| device.done(seq),
    )
}

fn timed(
    budget: Duration,
    state: impl Fn() -> Result<()>,
    issue: impl FnOnce() -> Result<u64>,
    poll: impl Fn(u64) -> Result<bool>,
) -> Result<(u64, Duration)> {
    state()?;
    let start = Instant::now();
    let submitted = issue();
    if submitted.is_err() {
        state()?;
    }
    let seq = submitted?;
    loop {
        let done = poll(seq);
        state()?;
        if done? {
            break;
        }
        if start.elapsed() >= budget {
            return Err(Error::Timeout);
        }
        std::thread::sleep(Duration::from_micros(100));
    }
    Ok((seq, start.elapsed()))
}

fn verify(device: &impl Device, pass: Pass, expected: &mut Image) -> Result<Page> {
    let mut actual = [[0; 1024]; 4];
    let read = device.read(&mut actual, pass);
    device.state()?;
    read?;
    reference(pass, expected);
    for (word, (&expected, &actual)) in expected
        .as_flattened()
        .iter()
        .zip(actual.as_flattened())
        .enumerate()
    {
        if expected != actual {
            return Err(Error::Mismatch {
                word,
                expected,
                actual,
            });
        }
    }
    let [_, packets, ..] = actual;
    Ok(packets)
}

// One complete submitted IB per line, including preamble and NOP padding.
const RECORD_BYTES: usize = 64 + 3 * SLOT as usize * 2;

fn packet_record<'a>(
    chip: Chip,
    pass: Pass,
    packets: &Page,
    storage: &'a mut [u8],
) -> Result<&'a str> {
    use std::io::Write;
    let words = packets
        .get((pass.offset() / 4) as usize..)
        .and_then(|tail| tail.get(..(pass.bytes() / 4) as usize))
        .ok_or(Error::Encoding)?;
    let mut record = std::io::Cursor::new(&mut *storage);
    write!(record, "TD-GPU-PM4 {chip:?} {pass:?} ").map_err(|_| Error::Encoding)?;
    for word in words {
        write!(record, "{word:08x}").map_err(|_| Error::Encoding)?;
    }
    writeln!(record).map_err(|_| Error::Encoding)?;
    let used = record.position() as usize;
    std::str::from_utf8(storage.get(..used).ok_or(Error::Encoding)?).map_err(|_| Error::Encoding)
}

const SAMPLES: usize = 120;

#[derive(Debug, PartialEq, Eq)]
struct Latency {
    p50_us: u128,
    p95_us: u128,
    p99_us: u128,
    max_us: u128,
    over_60hz: usize,
}

fn latency(samples: &mut [Duration; SAMPLES]) -> Result<Latency> {
    samples.sort_unstable();
    let percentile = |rank: usize| {
        samples
            .get((rank * SAMPLES).div_ceil(100).saturating_sub(1))
            .map(Duration::as_micros)
            .ok_or(Error::Encoding)
    };
    Ok(Latency {
        p50_us: percentile(50)?,
        p95_us: percentile(95)?,
        p99_us: percentile(99)?,
        max_us: percentile(100)?,
        over_60hz: samples
            .iter()
            .filter(|t| t.as_nanos() * 60 > 1_000_000_000)
            .count(),
    })
}

fn execute(
    device: impl Device,
    chip: Chip,
    mut expected: Image,
    budget: Duration,
    mut emit: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    device.upload(&expected)?;
    for pass in initial_passes() {
        let (seq, elapsed) = submit(&device, pass, budget)?;
        verify(&device, pass, &mut expected)?;
        let elapsed = elapsed.as_micros();
        eprintln!("TD-GPU-SELFTEST {pass:?} ok fence={seq} submit_to_fence_us={elapsed}");
    }
    let mut full = [Duration::ZERO; SAMPLES];
    let mut damage = [Duration::ZERO; SAMPLES];
    let mut last = 0;
    for (a, b) in full.iter_mut().zip(&mut damage) {
        (_, *a) = submit(&device, Pass::Desktop, budget)?;
        (last, *b) = submit(&device, Pass::Move, budget)?;
    }
    verify(&device, Pass::Move, &mut expected)?;
    eprintln!("TD-GPU-SELFTEST final Move ok fence={last}");
    let (seq, _) = submit(&device, Pass::Desktop, budget)?;
    verify(&device, Pass::Desktop, &mut expected)?;
    eprintln!("TD-GPU-SELFTEST final Desktop ok fence={seq}");
    // The glyph dispatch deliberately leaves the right and bottom desktop margins intact.
    let (seq, _) = submit(&device, Pass::Glyphs, budget)?;
    verify(&device, Pass::Glyphs, &mut expected)?;
    eprintln!("TD-GPU-SELFTEST Glyphs ok fence={seq}");
    let mut glyphs = [Duration::ZERO; SAMPLES];
    for time in &mut glyphs {
        (last, *time) = submit(&device, Pass::Glyphs, budget)?;
    }
    let packets = verify(&device, Pass::Glyphs, &mut expected)?;
    eprintln!("TD-GPU-SELFTEST final Glyphs ok fence={last}");
    device.release()?;
    let mut storage = [0; RECORD_BYTES];
    for pass in passes() {
        emit(packet_record(chip, pass, &packets, &mut storage)?)?;
    }
    for (pass, times) in [
        (Pass::Desktop, &mut full),
        (Pass::Move, &mut damage),
        (Pass::Glyphs, &mut glyphs),
    ] {
        let stats = latency(times)?;
        eprintln!("TD-GPU-SELFTEST {pass:?} samples={SAMPLES} submit_to_fence={stats:?}");
    }
    Ok(())
}

fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    if let Some(mode) = args.next() {
        let node = args.next().ok_or(Error::Unsupported)?;
        if mode != "--client" || args.next().is_some() {
            return Err(Error::Unsupported);
        }
        return render::run(node.to_str().ok_or(Error::Unsupported)?);
    }
    sys::watch_supervisor()?;
    let input = std::io::stdin();
    let card = input.as_fd();
    let chip = sys::probe(card)?;
    eprintln!("TD-GPU-SELFTEST {chip:?} compute ring 0");
    let mut image = [[0; 1024]; 4];
    prepare(chip, &mut image)?;
    execute(
        sys::Compute::create(card)?,
        chip,
        image,
        Duration::from_secs(1),
        |line| {
            use std::io::Write;
            std::io::stderr()
                .write_all(line.as_bytes())
                .map_err(|_| Error::Log)
        },
    )
}

/// Entry point for the standalone td-gpu-selftest executable.
pub fn diagnostic() -> ExitCode {
    match run() {
        Ok(()) => {
            eprintln!("TD-GPU-SELFTEST PASS");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("TD-GPU-SELFTEST FAIL {why:?}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod checks;
#[cfg(test)]
mod model;
