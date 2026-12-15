//! Fixed-scene offscreen diagnostic. Only the compositor supplies the card.
#![deny(unsafe_code)]

mod desktop;
mod sys;

use std::os::fd::AsFd;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use td_gpu::{Blit, Chip, Dispatch, Target, COMPUTE_PREAMBLE};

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
    Encoding,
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
}
const SINGLE: &[Pass] = &[Pass::Fill, Pass::Copy, Pass::Over];

fn passes() -> impl Iterator<Item = Pass> {
    SINGLE.iter().copied().chain([Pass::Desktop])
}

impl Pass {
    fn bytes(self) -> u64 {
        if self == Self::Desktop {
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
        match self {
            Self::Fill => store(self, image, chip.fill(program, target, COLOR)),
            Self::Copy => store(self, image, chip.blit(program, source, target, Blit::Copy)),
            Self::Over => store(self, image, chip.blit(program, source, target, Blit::Over)),
            Self::Desktop => desktop::encode(chip, image),
        }
    }
}

fn store<const N: usize>(
    pass: Pass,
    image: &mut Image,
    job: std::result::Result<Dispatch<N>, td_gpu::Error>,
) -> Result<()> {
    let job = job.map_err(|_| Error::Encoding)?;
    let [code, ibs, ..] = image;
    let index = pass as usize;
    let slot = code
        .as_chunks_mut::<64>()
        .0
        .get_mut(index)
        .ok_or(Error::Encoding)?;
    slot.get_mut(..job.program.len())
        .ok_or(Error::Encoding)?
        .copy_from_slice(job.program);
    let ib = ibs
        .as_chunks_mut::<64>()
        .0
        .get_mut(index)
        .ok_or(Error::Encoding)?;
    let (setup, ib) = ib
        .split_at_mut_checked(COMPUTE_PREAMBLE.len())
        .ok_or(Error::Encoding)?;
    setup.copy_from_slice(COMPUTE_PREAMBLE);
    ib.get_mut(..N)
        .ok_or(Error::Encoding)?
        .copy_from_slice(&job.commands);
    // A type-3 NOP consumes the rest of the aligned IB, including its header.
    let count = ib
        .len()
        .checked_sub(N.saturating_add(2))
        .ok_or(Error::Encoding)?;
    *ib.get_mut(N).ok_or(Error::Encoding)? = 0xc000_1000 | ((count as u32) << 16);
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
    if pass == Pass::Desktop {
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
                Pass::Desktop => return,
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

fn execute(device: impl Device, mut expected: Image, budget: Duration) -> Result<()> {
    device.upload(&expected)?;
    let mut actual = [[0; 1024]; 4];
    for pass in passes() {
        device.state()?;
        let start = Instant::now();
        let submitted = device.submit(pass);
        if submitted.is_err() {
            device.state()?;
        }
        let seq = submitted?;
        loop {
            let done = device.done(seq);
            device.state()?;
            if done? {
                break;
            }
            if start.elapsed() >= budget {
                return Err(Error::Timeout);
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        let elapsed = start.elapsed().as_micros();
        let read = device.read(&mut actual, pass);
        device.state()?;
        read?;
        reference(pass, &mut expected);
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
        eprintln!("TD-GPU-SELFTEST {pass:?} ok fence={seq} submit_to_fence_us={elapsed}");
    }
    device.release()
}

fn run() -> Result<()> {
    sys::watch_supervisor()?;
    let input = std::io::stdin();
    let card = input.as_fd();
    let chip = sys::probe(card)?;
    eprintln!("TD-GPU-SELFTEST {chip:?} compute ring 0");
    let mut image = [[0; 1024]; 4];
    prepare(chip, &mut image)?;
    execute(sys::Compute::create(card)?, image, Duration::from_secs(1))
}

fn main() -> ExitCode {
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
