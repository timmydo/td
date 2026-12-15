//! Execute the diagnostic's PM4 and Wave32 subset one lane at a time.
//! The scalar reference never supplies a value to this interpreter.
#![allow(clippy::indexing_slicing, clippy::panic, clippy::unwrap_used)]
use super::*;
use td_gpu::scene::{Layer, Rect, Scene, Step};

const FETCH: u32 = 2 | 8;
const READ: u32 = 2;
const WRITE: u32 = 4;
const VECTOR: usize = 256;
// RSRC1.VGPRS=0 in Wave32 allocates eight vector registers.
type Registers = [Option<u32>; VECTOR + 8];

fn word(va: u64, access: u32) -> usize {
    let relative = va.checked_sub(BASE).unwrap();
    assert_eq!(relative % 4, 0);
    let page = (relative / PAGE) as usize;
    assert_eq!(sys::ACCESS[page] & access, access, "GPU access at {va:#x}");
    (relative / 4) as usize
}

fn pair(lo: u32, hi: u32) -> u64 {
    u64::from(lo) | (u64::from(hi) << 32)
}

fn lane(memory: &mut Image, code: &[u32], mut r: Registers) -> Option<usize> {
    let mut pc = code.iter().copied();
    let mut store = None;
    let mut pending = [None; 8];
    let mut store_pending = false;
    while let Some(op) = pc.next() {
        let w = op as usize;
        let loads_pending = pending.iter().any(Option::is_some);
        let read = |i: usize| r[i].unwrap_or_else(|| panic!("undefined register {i}"));
        match op {
            0xbfb00000 => {
                assert!(!loads_pending && !store_pending);
                return store;
            }
            0xbc7c0000 => store_pending = false,
            0xbf8903f7 => {
                for (reg, load) in r[VECTOR..].iter_mut().zip(&mut pending) {
                    if load.is_some() {
                        *reg = load.take();
                    }
                }
            }
            0xdc520000 | 0xdc6a0000 => {
                let args = pc.next().unwrap() as usize;
                let s = (args >> 16) & 127;
                assert!(s < 106 && s.is_multiple_of(2) && args & (1 << 23) == 0);
                let address = pair(read(s), read(s + 1)) + u64::from(read(VECTOR + (args & 255)));
                if op == 0xdc520000 {
                    assert!((SOURCE..OUTPUT + PAGE).contains(&address));
                    assert_eq!(args & 0xff00, 0);
                    let dst = args >> 24;
                    assert!(pending[dst].is_none());
                    pending[dst] = Some(memory.as_flattened()[word(address, READ)]);
                    r[VECTOR + dst] = None;
                } else {
                    assert!(!loads_pending && store.is_none() && args >> 24 == 0);
                    let index = word(address, WRITE);
                    memory.as_flattened_mut()[index] = read(VECTOR + ((args >> 8) & 255));
                    store_pending = true;
                    store = Some(index);
                }
            }
            _ if op >> 23 == 0x12c => {
                let dst = (w >> 16) & 127;
                assert!(dst < 106);
                r[dst] = Some(read(w & 255).wrapping_mul(read((w >> 8) & 255)));
            }
            _ if op >> 16 == 0x7d98 => {
                // CMPX_GT disables this lane for the remainder of our kernel.
                if read(w & 511) <= read(VECTOR + ((w >> 9) & 255)) {
                    assert!(store.is_none() && !loads_pending);
                    return None;
                }
            }
            _ if matches!(op >> 16, 0xd610 | 0xd646) => {
                assert!(!loads_pending);
                let args = pc.next().unwrap() as usize;
                assert_eq!(w & 0xff00, 0);
                assert_eq!(args >> 27, 0);
                let a = read(args & 511);
                let b = read((args >> 9) & 511);
                let c = read((args >> 18) & 511);
                r[VECTOR + (w & 255)] = Some(if op >> 16 == 0xd610 {
                    (a >> b) & ((1 << c) - 1)
                } else {
                    (a << b).wrapping_add(c)
                });
            }
            _ => {
                assert!(!loads_pending);
                let a = if w & 511 == 255 {
                    pc.next().unwrap()
                } else {
                    read(w & 511)
                };
                let dst = VECTOR + ((w >> 17) & 255);
                if op >> 25 == 0x3f {
                    assert_eq!((op >> 9) & 255, 1); // MOV
                    r[dst] = Some(a);
                    continue;
                }
                let b = read(VECTOR + ((w >> 9) & 255));
                r[dst] = Some(match op >> 25 {
                    0x1b => a & b,
                    0x19 => b >> a,
                    0x26 => a.wrapping_sub(b),
                    0x0b => (a & 0xffffff).wrapping_mul(b & 0xffffff),
                    0x25 => a.wrapping_add(b),
                    0x13 => a.min(b),
                    _ => panic!("unexpected instruction {op:#x}"),
                });
            }
        }
    }
    panic!("missing S_ENDPGM")
}

fn dispatch(memory: &mut Image, sh: &[Option<u32>], dimensions: &[u32]) -> usize {
    let &[nx, ny, 1, 0x8005] = dimensions else {
        panic!("unexpected dispatch")
    };
    assert!((1..=3).contains(&nx) && (1..=4).contains(&ny));
    let reg = |i: usize| sh[i].unwrap_or_else(|| panic!("missing SH register {i:#x}"));
    let check = |start: usize, expected: &[u32]| {
        for (i, &value) in expected.iter().enumerate() {
            assert_eq!(reg(start + i), value);
        }
    };
    let all = u32::MAX;
    check(0x215, &[0, all, all, 0, all, all]);
    check(0x22b, &[all, all, all, all, 64]);
    check(0x224, &[0; 5]); // USER_ACCUM_0..3 and PGM_RSRC3
    check(0x207, &[32, 1, 1]);
    assert!(reg(0x20d) < 0x80);
    let address = pair(reg(0x20c), reg(0x20d)) << 8;
    assert!((BASE..IB).contains(&address) && address.is_multiple_of(SLOT));
    let start = word(address, FETCH);
    let code: [u32; 64] = memory.as_flattened()[start..start + 64].try_into().unwrap();
    let users = ((reg(0x213) >> 1) & 31) as usize;
    assert!(matches!(users, 5 | 7));
    check(0x212, &[0x6000_0000, 0x180 | (users as u32) << 1]);
    let mut initial: Registers = [None; VECTOR + 8];
    for (i, user) in initial[..users].iter_mut().enumerate() {
        *user = Some(reg(0x240 + i));
    }
    // AMD inline integer operands 0 through 64.
    for (n, field) in initial[128..=192].iter_mut().enumerate() {
        *field = Some(n as u32);
    }
    let mut hits = [false; 1024];
    for y in 0..ny {
        initial[users + 1] = Some(y);
        for x in 0..nx {
            initial[users] = Some(x);
            for local in 0..reg(0x207) {
                initial[VECTOR] = Some(local);
                if let Some(index) = lane(memory, &code, initial) {
                    let pixel = index - word(OUTPUT, WRITE);
                    assert!(!hits[pixel], "duplicate output word {pixel}");
                    hits[pixel] = true;
                }
            }
        }
    }
    hits.iter().filter(|&&hit| hit).count()
}

pub(super) fn run(memory: &mut Image, pass: Pass) -> usize {
    let [flags, address, bytes, target] = sys::ib_descriptor(pass);
    assert_eq!((flags, bytes, target), (1 << 38, (1 << 32) | SLOT, 0));
    assert_eq!(address, IB + pass.offset());
    assert!(address + SLOT <= SOURCE);
    word(address + SLOT - 4, FETCH);
    let start = word(address, FETCH);
    let count = (bytes as u32 / 4) as usize;
    let ib: [u32; 64] = memory.as_flattened()[start..start + count]
        .try_into()
        .unwrap();
    let mut packets = ib.as_slice();
    let mut sh = [None; 0x300];
    let mut writes = None;
    while let Some(&header) = packets.first() {
        let length = 2 + ((header >> 16) & 0x3fff) as usize;
        let (packet, rest) = packets.split_at(length);
        match header & 0xc000_ffff {
            0xc000_7602 => {
                assert!(writes.is_none());
                let first = packet[1] as usize;
                assert!(length > 2);
                for (i, &value) in packet[2..].iter().enumerate() {
                    assert!(sh[first + i].is_none());
                    sh[first + i] = Some(value);
                }
            }
            0xc000_1502 => {
                assert!(writes.is_none());
                writes = Some(dispatch(memory, &sh, &packet[1..]));
            }
            0xc000_1000 => assert!(rest.is_empty()),
            _ => panic!("unexpected packet {header:#x}"),
        }
        packets = rest;
    }
    writes.unwrap()
}

#[test]
fn diagnostic_executes_each_pass_against_the_independent_reference() {
    for chip in [Chip::Gfx1103, Chip::Gfx1151] {
        let mut memory = [[0; 1024]; 4];
        prepare(chip, &mut memory).unwrap();
        let mut expected = memory;
        for &pass in PASSES {
            assert_eq!(
                run(&mut memory, pass),
                usize::from(WIDTH) * usize::from(HEIGHT)
            );
            reference(pass, &mut expected);
            assert!(memory == expected, "{chip:?} {pass:?}");
        }
    }
}

#[test]
#[should_panic(expected = "undefined register 260")]
fn over_needs_an_initialized_accumulator() {
    let mut memory = [[0; 1024]; 4];
    prepare(Chip::Gfx1103, &mut memory).unwrap();
    let start = Pass::Over.offset() as usize / 4;
    let init = memory[0][start..start + 64]
        .iter_mut()
        .find(|op| **op == 0x7e08_0280)
        .unwrap();
    *init = 0x7e0e_0280; // Redirect the accumulator clear from v4 to v7.
    run(&mut memory, Pass::Over);
}

#[test]
fn ordered_plan_preserves_all_pixels_outside_damage() {
    for chip in [Chip::Gfx1103, Chip::Gfx1151] {
        let output = Target {
            base: OUTPUT,
            bytes: PAGE,
            pitch: 320,
            width: WIDTH,
            height: HEIGHT,
        };
        let scene = Scene {
            chip,
            output,
            programs: BASE,
            background: COLOR,
        };
        let source = Target {
            base: SOURCE,
            bytes: PAGE / 2,
            pitch: 288,
            ..output
        };
        let layers = [
            Layer {
                source,
                x: -5,
                y: 1,
                mode: Blit::Copy,
            },
            Layer {
                source: Target {
                    base: SOURCE + PAGE / 2,
                    ..source
                },
                x: 3,
                y: -1,
                mode: Blit::Over,
            },
        ];
        for (left, top, width, height) in [1, 31, 32, 33, 63, 64, 65]
            .map(|w| (0, 0, w, 3))
            .into_iter()
            .chain([(2, 1, 61, 2)])
        {
            let damage = Rect {
                x: left as i32,
                y: top as i32,
                width,
                height,
            };
            let mut slots = [const { Step::Unused }; 3];
            let mut memory = [[0; 1024]; 4];
            prepare(chip, &mut memory).unwrap();
            memory[0].fill(0xbf9f0000);
            memory[1].fill(0);
            let [_, _, input, mut expected] = memory;
            for (y, row) in expected
                .chunks_mut(STRIDE)
                .enumerate()
                .skip(top)
                .take(height as usize)
            {
                for (x, pixel) in row.iter_mut().enumerate().skip(left).take(width as usize) {
                    *pixel = if y >= 1 && x < 60 {
                        input[(y - 1) * INPUT_STRIDE + x + 5] & 0xffffff
                    } else {
                        0x006723e1
                    };
                    if x >= 3 {
                        *pixel = over(*pixel, input[512 + (y + 1) * INPUT_STRIDE + x - 3]);
                    }
                }
            }
            for step in scene.plan(damage, &layers, &mut slots).unwrap() {
                match step {
                    Step::Fill(job) => install(&mut memory, Pass::Fill, job),
                    Step::Copy(job) => install(&mut memory, Pass::Copy, job),
                    Step::Over(job) => install(&mut memory, Pass::Over, job),
                    Step::Unused => panic!("empty step"),
                }
            }
            for (i, word) in expected.iter().enumerate() {
                assert_eq!(memory[3][i], *word, "{chip:?} {damage:?} word={i}");
            }
        }
    }
}

fn install<const N: usize>(memory: &mut Image, pass: Pass, job: &Dispatch<N>) {
    store(
        pass,
        memory,
        Ok(Dispatch {
            program: job.program,
            commands: job.commands,
        }),
    )
    .unwrap();
    run(memory, pass);
}
