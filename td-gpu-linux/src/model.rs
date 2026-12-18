//! Execute the diagnostic's PM4 and Wave32 subset one lane at a time.
//! The scalar reference never supplies a value to this interpreter.
#![allow(clippy::indexing_slicing, clippy::panic, clippy::unwrap_used)]
use super::*;
use td_gpu::scene::{Layer, Rect, Scene};

const FETCH: u32 = 2 | 8;
const READ: u32 = 2;
const WRITE: u32 = 4;
const VECTOR: usize = 256;
// RSRC1.VGPRS=0 in Wave32 allocates eight vector registers.
type Registers = [Option<u32>; VECTOR + 8];

#[cfg(test)]
mod storage {
    use super::*;
    pub(super) fn hits(len: usize) -> Vec<bool> {
        vec![false; len]
    }
    pub(super) fn snapshot(words: &[u32]) -> Vec<u32> {
        words.to_vec()
    }
    pub(super) fn desktop_image(image: &Image) -> Vec<u32> {
        image
            .as_flattened()
            .iter()
            .copied()
            .chain((0..desktop::WORDS).map(desktop::initial))
            .collect()
    }
}

fn word(va: u64, access: u32) -> usize {
    let relative = va.checked_sub(BASE).unwrap();
    assert_eq!(relative % 4, 0);
    let mut end = 0;
    let page = sys::LENGTHS
        .iter()
        .position(|len| {
            end += len;
            relative < end
        })
        .unwrap();
    assert_eq!(sys::ACCESS[page] & access, access, "GPU access at {va:#x}");
    (relative / 4) as usize
}

fn pair(lo: u32, hi: u32) -> u64 {
    u64::from(lo) | (u64::from(hi) << 32)
}

fn lane(
    memory: &mut [u32],
    code: &[u32],
    mut r: Registers,
    word: impl Fn(u64, u32) -> usize + Copy,
) -> Option<usize> {
    let mut pc = code.iter().copied();
    let mut store = None;
    let mut pending = [None; 8];
    let mut store_pending = false;
    let mut loads_pending = false;
    while let Some(op) = pc.next() {
        let w = op as usize;

        let read = |i: usize| r[i].unwrap_or_else(|| panic!("undefined register {i}"));
        match op {
            0xbfb00000 => {
                assert!(!loads_pending && !store_pending);
                return store;
            }
            0xbc7c0000 => store_pending = false,
            0xbf8903f7 => {
                loads_pending = false;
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
                    assert!(address >= SOURCE);
                    assert_eq!(args & 0xff00, 0);
                    let dst = args >> 24;
                    assert!(pending[dst].is_none());
                    pending[dst] = Some(memory[word(address, READ)]);
                    loads_pending = true;
                    r[VECTOR + dst] = None;
                } else {
                    assert!(!loads_pending && store.is_none() && args >> 24 == 0);
                    let index = word(address, WRITE);
                    memory[index] = read(VECTOR + ((args >> 8) & 255));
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

fn dispatch(
    memory: &mut [u32],
    sh: &[Option<u32>],
    dimensions: &[u32],
    word: impl Fn(u64, u32) -> usize + Copy,
) -> usize {
    let &[nx, ny, nz, 0x8005] = dimensions else {
        panic!("unexpected dispatch")
    };
    assert!((1..=1080).contains(&ny));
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
    assert_eq!(word(address + 252, FETCH), start + 63);
    let code: [u32; 64] = memory[start..start + 64].try_into().unwrap();
    let users = ((reg(0x213) >> 1) & 31) as usize;
    let groups = if users == 12 {
        assert!((1..=191).contains(&nx) && (1..=32).contains(&nz));
        0x380
    } else {
        assert!(matches!(users, 5 | 7) && (1..=60).contains(&nx) && nz == 1);
        0x180
    };
    check(0x212, &[0x6000_0000, groups | (users as u32) << 1]);
    let mut initial: Registers = [None; VECTOR + 8];
    for (i, user) in initial[..users].iter_mut().enumerate() {
        *user = Some(reg(0x240 + i));
    }
    // AMD inline integer operands 0 through 64.
    for (n, field) in initial[128..=192].iter_mut().enumerate() {
        *field = Some(n as u32);
    }
    for (n, field) in initial[193..=208].iter_mut().enumerate() {
        *field = Some(u32::MAX - n as u32);
    }
    let mut hits = storage::hits(memory.len());
    for z in 0..nz {
        if users == 12 {
            initial[users + 2] = Some(z);
        }
        for y in 0..ny {
            initial[users + 1] = Some(y);
            for x in 0..nx {
                initial[users] = Some(x);
                for local in 0..reg(0x207) {
                    initial[VECTOR] = Some(local);
                    if let Some(pixel) = lane(memory, &code, initial, word) {
                        assert!(!hits[pixel], "duplicate output word {pixel}");
                        hits[pixel] = true;
                    }
                }
            }
        }
    }
    hits.iter().filter(|&&hit| hit).count()
}

fn commands(page: &Page, pass: Pass) -> &[u32] {
    let [flags, address, bytes, target] = sys::ib_descriptor(pass);
    let len = pass.bytes();
    assert_eq!((flags, bytes, target), (1 << 38, (1 << 32) | len, 0));
    assert_eq!(address, IB + pass.offset());
    assert!(address + len <= SOURCE);
    word(address + len - 4, FETCH);
    let start = word(address, FETCH);
    let count = (bytes as u32 / 4) as usize;
    &page[start - 1024..start - 1024 + count]
}

pub(super) fn run(memory: &mut Image, pass: Pass) -> usize {
    let page = memory[1];
    let ib = commands(&page, pass);
    assert!(SINGLE.contains(&pass));
    execute_ib(memory.as_flattened_mut(), ib)
}

fn desktop_pass(memory: &Image, all: &mut [u32], pass: Pass) {
    let ib = commands(&memory[1], pass);
    let count = if pass == Pass::Glyphs {
        1910 * 1071
    } else if pass == Pass::Move {
        974 * 449 + 671 * 185 + 30 * 440 + 640 * 449
    } else {
        1920 * 1080 + 1280 * 720 + 799 * 440 + 640 * 449
    };
    let writes = execute_ib(all, ib);
    assert_eq!(writes, count);
    assert_eq!(&all[..4096], memory.as_flattened());
    for (i, &actual) in all[4096..].iter().enumerate() {
        assert_eq!(actual, desktop::expected(i, pass), "desktop word {i}");
    }
}

fn execute_ib(memory: &mut [u32], packets: &[u32]) -> usize {
    execute_mapped(memory, packets, word)
}

fn execute_mapped(
    memory: &mut [u32],
    mut packets: &[u32],
    word: impl Fn(u64, u32) -> usize + Copy,
) -> usize {
    let mut sh = [None; 0x300];
    let mut writes = 0;
    loop {
        let header = packets[0];
        let length = 2 + ((header >> 16) & 0x3fff) as usize;
        let (packet, rest) = packets.split_at(length);
        match header & 0xc000_ffff {
            0xc000_7602 => {
                let first = packet[1] as usize;
                assert!(length > 2);
                for (i, &value) in packet[2..].iter().enumerate() {
                    assert!(sh[first + i].is_none());
                    sh[first + i] = Some(value);
                }
            }
            0xc000_1502 => {
                writes += dispatch(memory, &sh, &packet[1..], word);
                // A terminal dispatch is padded to the end of the IB.
                if rest[0] & 0xc000_ffff == 0xc000_1000 {
                    assert_eq!(rest.len(), 2 + ((rest[0] >> 16) & 0x3fff) as usize);
                    return writes;
                }
                let (flush, rest) = rest.split_at(2);
                assert_eq!(flush, &[0xc0004600, 0x80000407], "missing compute drain");
                let (acquire, rest) = rest.split_at(8);
                assert_eq!(
                    acquire,
                    &[0xc0065800, 0, u32::MAX, 0xffffff, 0, 0, 10, 0x300],
                    "missing cache invalidation"
                );
                // Require each dispatch to program its own complete state.
                sh[0x207..0x215].fill(None);
                sh[0x228] = None;
                sh[0x240..0x24c].fill(None);
                packets = rest;
                continue;
            }
            _ => panic!("unexpected packet {header:#x}"),
        }
        packets = rest;
    }
}

#[test]
fn moving_the_popup_and_restoring_the_desktop_matches_every_reference_word() {
    for chip in [Chip::Gfx1103, Chip::Gfx1151] {
        let mut memory = [[0; 1024]; 4];
        prepare(chip, &mut memory).unwrap();
        let mut all = storage::desktop_image(&memory);
        for pass in [Pass::Desktop, Pass::Move, Pass::Desktop, Pass::Glyphs] {
            desktop_pass(&memory, &mut all, pass);
        }
    }
}

#[test]
fn grid_cells_reuse_masks_without_writing_padding_or_inputs() {
    // The same code and masks survive a change of indices. Vary the high
    // bits independently of every index and color, including slot 255.
    let mut image = [[0; 1024]; 4];
    let chip = Chip::Gfx1103;
    prepare(chip, &mut image).unwrap();
    for (w, h) in [(1, 1), (7, 17), (32, 32)] {
        let source = td_gpu::GlyphGrid {
            base: OUTPUT + PAGE,
            bytes: 256 * 1024 + 1024 + 24,
            cell_width: w,
            cell_height: h,
        };
        let target = Target {
            base: source.base + desktop::INPUT_WORDS as u64 * 4,
            bytes: 400 * 64,
            width: 3 * u16::from(w),
            height: 2 * u16::from(h),
            pitch: 400,
        };
        let pass = Pass::Glyphs;
        let job = chip.glyph_grid(BASE + pass.offset(), source, target);
        store(pass, &mut image, Step::Glyphs(job.unwrap())).unwrap();
        let ib = commands(&image[1], pass);
        let mut all = storage::desktop_image(&image);
        let table = word(source.base, READ) + 65536;
        let dst = word(target.base, WRITE);
        let mask =
            |slot: usize, byte: usize| (slot as u8).wrapping_add((byte as u8).rotate_left(3));
        let color = |a: u8| u32::from_le_bytes([a, !a, a.rotate_left(3), 0xee]);
        for slot in 0..256 {
            for i in 0..256 {
                all[4096 + slot * 256 + i] =
                    u32::from_le_bytes(std::array::from_fn(|j| mask(slot, 4 * i + j)));
            }
            all[table + slot] = color(slot as u8);
        }
        let (w, h) = (usize::from(w), usize::from(h));
        for ids in [[0, 1, 255, 123, 1, 0], [255, 0, 0, 0, 255, 255]] {
            for (i, id) in ids.iter().enumerate() {
                all[table + 256 + i] = 0xffff_ff00 | *id as u32;
            }
            let mut expected = storage::snapshot(&all);
            for y in 0..2 * h {
                for x in 0..3 * w {
                    let a = mask(ids[y / h * 3 + x / w], y % h * 32 + x % w);
                    expected[dst + y * 100 + x] = color(a) & 0xffffff;
                }
            }
            assert_eq!(execute_ib(&mut all, ib), 6 * w * h);
            assert_eq!(all.iter().zip(&expected).position(|(a, b)| a != b), None);
        }
    }
}

#[test]
fn glyphs_share_a_batch_with_the_background_and_an_overlay() {
    for chip in [Chip::Gfx1103, Chip::Gfx1151] {
        let mut image = [[0; 1024]; 4];
        prepare(chip, &mut image).unwrap();
        let mut all = storage::desktop_image(&image);
        let source = td_gpu::GlyphGrid {
            base: OUTPUT + PAGE,
            bytes: 256 * 1024 + 1024 + 8,
            cell_width: 10,
            cell_height: 21,
        };
        let screen = Target {
            base: source.base + desktop::INPUT_WORDS as u64 * 4,
            bytes: 100 * 24,
            width: 22,
            height: 24,
            pitch: 100,
        };
        let grid = Target {
            width: 20,
            height: 21,
            ..screen
        };
        let pixel = Target {
            width: 1,
            height: 1,
            ..screen
        };
        let draw = || {
            Step::Glyphs(
                chip.glyph_grid(BASE + Pass::Glyphs.offset(), source, grid)
                    .unwrap(),
            )
        };
        let steps = [
            Step::Fill(chip.fill(BASE, screen, [1, 2, 3]).unwrap()),
            draw(),
            draw(),
            Step::Fill(chip.fill(BASE, pixel, [4, 5, 6]).unwrap()),
        ];
        let mut commands = [0; 256];
        let ib = td_gpu::batch::encode(&steps, &mut commands).unwrap();
        let masks = word(source.base, READ);
        let table = masks + 65536;
        all[masks..masks + 256].fill(0);
        all[masks + 256..masks + 512].fill(u32::MAX);
        all[table] = 0x112233;
        all[table + 255] = 0x445566;
        all[table + 256..table + 258].copy_from_slice(&[1, 0]);
        let mut expected = storage::snapshot(&all);
        let start = word(screen.base, WRITE);
        for y in 0..24 {
            for x in 0..22 {
                expected[start + 25 * y + x] = match (x, y) {
                    (0, 0) => 0x040506,
                    (0..=9, 0..=20) => 0x445566,
                    (10..=19, 0..=20) => 0x112233,
                    _ => 0x010203,
                };
            }
        }
        assert_eq!(execute_ib(&mut all, ib), 22 * 24 + 2 * 20 * 21 + 1);
        assert_eq!(all.iter().zip(&expected).position(|(a, b)| a != b), None);
    }
}

#[test]
fn diagnostic_executes_each_pass_against_the_independent_reference() {
    for chip in [Chip::Gfx1103, Chip::Gfx1151] {
        let mut memory = [[0; 1024]; 4];
        prepare(chip, &mut memory).unwrap();
        let mut expected = memory;
        for &pass in SINGLE {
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
            render(&mut memory, scene, damage, &layers, &mut slots);
            for (i, word) in expected.iter().enumerate() {
                assert_eq!(memory[3][i], *word, "{chip:?} {damage:?} word={i}");
            }
        }
    }
}

fn render(memory: &mut Image, scene: Scene, damage: Rect, layers: &[Layer], slots: &mut [Step]) {
    let plan = scene.plan(damage, layers, slots).unwrap();
    let mut ib = [0; 256];
    let words = td_gpu::batch::encode(plan, &mut ib).unwrap();
    let start = word(IB, FETCH);
    let end = word(IB + words.len() as u64 * 4 - 4, FETCH);
    memory.as_flattened_mut()[start..=end].copy_from_slice(words);
    let page = memory[1];
    assert!(execute_ib(memory.as_flattened_mut(), &page[..words.len()]) > 0);
}

#[test]
#[should_panic(expected = "missing cache invalidation")]
fn a_lost_invalidation_is_not_covered_up_by_serial_execution() {
    let mut memory = [[0; 1024]; 4];
    let chip = Chip::Gfx1103;
    prepare(chip, &mut memory).unwrap();
    let target = Target {
        base: OUTPUT,
        bytes: PAGE,
        width: 32,
        height: 1,
        pitch: 128,
    };
    let steps = [
        Step::Fill(chip.fill(BASE, target, COLOR).unwrap()),
        Step::Over(
            chip.blit(
                BASE + 2 * SLOT,
                Target {
                    base: SOURCE,
                    ..target
                },
                target,
                Blit::Over,
            )
            .unwrap(),
        ),
    ];
    let mut ib = [0; 128];
    let len = td_gpu::batch::encode(&steps, &mut ib).unwrap().len();
    ib[58] = 0;
    execute_ib(memory.as_flattened_mut(), &ib[..len]);
}

#[test]
fn whole_frames_survive_late_completion_and_reset_with_reused_fences() {
    use td_gpu::frames::{Action, Flip, Frames, Poll, Reset, Slot};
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
        let damage = Rect {
            x: 0,
            y: 0,
            width: WIDTH,
            height: HEIGHT,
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
                x: 0,
                y: 0,
                mode: Blit::Copy,
            },
            Layer {
                source: Target {
                    base: SOURCE + PAGE / 2,
                    ..source
                },
                x: 0,
                y: 0,
                mode: Blit::Over,
            },
        ];
        let mut frames = Frames::default();
        let mut memory = [[[0; 1024]; 4]; 2];
        for image in &mut memory {
            prepare(chip, image).unwrap();
        }
        let mut cpu = memory[0];
        let mut steps = [const { Step::Unused }; 2];
        let index = |slot| if slot == Slot::First { 0 } else { 1 };
        for pass in [Pass::Copy, Pass::Over] {
            reference(pass, &mut cpu);
        }
        let first = frames
            .submit(|slot| {
                render(&mut memory[index(slot)], scene, damage, &layers, &mut steps);
                Ok(1)
            })
            .unwrap();
        assert_eq!(
            frames.poll(first, Poll::Signalled, false, |slot| {
                assert_eq!(memory[index(slot)][3], cpu[3]);
                Ok(Flip::Queued)
            }),
            Action::Display(Flip::Queued)
        );
        assert!(frames.flipped(first));
        let front = memory[index(first.slot())][3];
        let late = frames.submit(|_| Ok(2)).unwrap();
        assert_ne!(late.slot(), first.slot());
        assert_eq!(
            frames.poll(late, Poll::Busy, true, |_| panic!()),
            Action::Late
        );
        // While the late job still targets slot two, the CPU paints a newer frame.
        reference(Pass::Fill, &mut cpu);
        let fallback = cpu[3];
        render(
            &mut memory[index(late.slot())],
            scene,
            damage,
            &layers,
            &mut steps,
        );
        assert_eq!(
            frames.poll(late, Poll::Signalled, false, |_| panic!()),
            Action::Retired
        );
        assert_eq!(memory[index(first.slot())][3], front);
        assert_eq!(cpu[3], fallback);
        let lost = frames.submit(|_| Ok(3)).unwrap();
        let Action::Recover(token) =
            frames.poll(lost, Poll::Reset(Reset::Innocent), false, |_| panic!())
        else {
            panic!()
        };
        assert!(frames.retired_onto_cpu(token));
        for image in &mut memory {
            prepare(chip, image).unwrap();
        }
        assert!(frames.rebuilt(token));
        let recovered = frames
            .submit(|slot| {
                render(&mut memory[index(slot)], scene, damage, &[], &mut steps);
                Ok(1)
            })
            .unwrap();
        assert_eq!(
            frames.poll(first, Poll::Signalled, false, |_| panic!()),
            Action::Ignore
        );
        assert_eq!(
            frames.poll(recovered, Poll::Signalled, false, |slot| {
                assert_eq!(memory[index(slot)][3], fallback);
                Ok(Flip::Presented)
            }),
            Action::Display(Flip::Presented)
        );
    }
}

#[cfg(test)]
mod client {
    use super::*;
    use td_gpu::client::{glyph_frame, Layout, WORDS};
    use td_widgets::{
        font,
        vt::Terminal,
        vt_render::{self, Palette, Snapshot},
    };

    #[test]
    fn text_resolves_all_ramps_and_preserves_literals_and_padding() {
        assert!(Layout::text(0, 1).is_err());
        assert!(Layout::text(8192, 1024).is_err());
        let layout = Layout::text(257, 32).unwrap();
        let word = |va, access| client_word(layout, va, access);
        let input = word(Layout::INPUT, READ);
        let out = word(layout.output().base, WRITE);
        let mut data = vec![0; 16384 + 257 * 32 * 4];
        for (i, chunk) in data.chunks_exact_mut(4).enumerate() {
            let value = if i < 4096 {
                0xff000000 | (i as u32 * 317)
            } else if i % 2 == 0 {
                0x7fff0000 | ((i - 4096) / 2) as u32
            } else {
                0xff000000 | (i as u32 * 287)
            };
            chunk.copy_from_slice(&value.to_le_bytes());
        }
        for chip in [Chip::Gfx1103, Chip::Gfx1151] {
            let mut words = [0; WORDS];
            assert!(layout.encode(chip, &data[4..], &mut words).is_err());
            assert!(layout.encode_rows(chip, &data, 0..1, &mut words).is_err());
            let frame = layout.encode(chip, &data, &mut words).unwrap();
            let mut all = vec![CANARY; out + layout.output().bytes as usize / 4 + 1024];
            all[..frame.upload.len()].copy_from_slice(frame.upload);
            for (dst, src) in all[input..input + data.len() / 4]
                .iter_mut()
                .zip(sys::input_words(&data))
            {
                *dst = src;
            }
            let mut expected = storage::snapshot(&all);
            for i in 0..257 * 32 {
                let v = all[input + 4096 + i];
                let rgb = if v >> 31 == 1 {
                    v
                } else {
                    all[input + (v as usize & 4095)]
                };
                expected[out + i / 257 * 320 + i % 257] = rgb & 0xffffff;
            }
            let ib = word(frame.ib, FETCH);
            let packets = storage::snapshot(&all[ib..ib + frame.ib_bytes as usize / 4]);
            assert_eq!(execute_mapped(&mut all, &packets, word), 257 * 32);
            assert!(all == expected);
        }
    }

    #[test]
    fn layout_bounds_include_row_padding_and_the_whole_input() {
        let maximum = Layout::new(8192, 1024, (8, 16)).unwrap();
        assert_eq!(maximum.output().bytes, 32 * 1024 * 1024);
        assert_eq!(maximum.output().pitch, 32768);
        assert_eq!(maximum.input_bytes(), 129 * PAGE);
        for (w, h, cell) in [
            (0, 1, (1, 1)),
            (8, 15, (8, 16)),
            (8, 16, (0, 16)),
            (8, 64, (8, 33)),
            (8193, 1, (1, 1)),
            (1, 8193, (1, 1)),
            (u16::MAX, u16::MAX, (32, 32)),
            (8192, 1025, (8, 16)),
            (4097, 2040, (8, 16)),
            (8192, 1024, (1, 1)),
        ] {
            assert!(Layout::new(w, h, cell).is_err(), "{w}x{h} {cell:?}");
        }
        let small = Layout::new(1, 1, (1, 1)).unwrap();
        assert_eq!(small.output().pitch, 256);
        assert_eq!(small.output().bytes, PAGE);
        assert_eq!(small.input_bytes(), 65 * PAGE);
        assert_eq!(Layout::PAGE, PAGE);
        assert_eq!(Layout::EXECUTABLE, BASE);
        assert_eq!(Layout::INPUT, BASE + 2 * PAGE);
        assert_eq!(small.output().base, Layout::INPUT + 66 * PAGE);
        let mut storage = [CANARY; WORDS];
        let data = vec![0; small.input_bytes() as usize];
        assert!(small.encode(Chip::Gfx1103, &data, &mut storage).is_err());
        assert_eq!(storage, [CANARY; WORDS]);
    }

    #[test]
    #[should_panic(expected = "unmapped client word")]
    fn client_input_ends_at_its_last_page() {
        let layout = render::layout().unwrap();
        client_word(layout, Layout::INPUT + layout.input_bytes(), READ);
    }

    fn client_word(layout: Layout, va: u64, access: u32) -> usize {
        assert!(va.is_multiple_of(4));
        for (base, size, allowed) in [
            (Layout::EXECUTABLE, PAGE, READ | FETCH),
            (Layout::INPUT, layout.input_bytes(), READ),
            (layout.output().base, layout.output().bytes, READ | WRITE),
        ] {
            if (base..base + size).contains(&va) {
                assert_eq!(allowed & access, access, "client access at {va:#x}");
                return ((va - BASE) / 4) as usize;
            }
        }
        panic!("unmapped client word at {va:#x}");
    }

    #[test]
    fn render_node_proof_writes_only_visible_pixels_and_keeps_the_private_upload() {
        let mut grid = [0; std::mem::size_of::<render::Grid>()];
        let layout = render::layout().unwrap();
        assert_eq!(layout.input_bytes(), 303104);
        assert_eq!(layout.output().bytes, 8290304);
        assert_eq!(layout.output().pitch, 7680);
        let word = |va, access| client_word(layout, va, access);
        let input = word(Layout::INPUT, READ);
        let output = word(layout.output().base, WRITE);
        let end = output + layout.output().bytes as usize / 4;
        let mut all = vec![CANARY; end + 1024];
        for chip in [Chip::Gfx1103, Chip::Gfx1151] {
            render::prepare(&mut grid);
            all.fill(CANARY);
            all[output..end].fill(0);
            for inverted in [false, true] {
                if inverted {
                    render::invert(&mut grid);
                }
                let mut words = [0; WORDS];
                let frame = layout.encode(chip, &grid, &mut words).unwrap();
                assert_eq!(frame.ib, BASE + 512);
                assert_eq!(frame.ib_bytes, 768);
                all[..frame.upload.len()].copy_from_slice(frame.upload);
                let input_end = input + layout.input_bytes() as usize / 4;
                for (dst, src) in all[input..input_end]
                    .iter_mut()
                    .zip(sys::input_words(&grid))
                {
                    *dst = src;
                }
                assert!(all[input + grid.len() / 4..input_end]
                    .iter()
                    .all(|&n| n == 0));
                let mut expected = storage::snapshot(&all);
                for (i, pixel) in expected[output..end].iter_mut().enumerate() {
                    *pixel = render::expected(i, inverted);
                }
                let ib = word(frame.ib, FETCH);
                let last = word(frame.ib + u64::from(frame.ib_bytes) - 4, FETCH);
                assert_eq!(last + 1, frame.upload.len());
                let packets = storage::snapshot(&all[ib..=last]);
                assert_eq!(execute_mapped(&mut all, &packets, word), 1919 * 1079);
                assert_eq!(all.iter().zip(expected).position(|(a, b)| *a != b), None);
                imported_pixels(chip, &all[output..end], inverted);
            }
        }
    }

    #[test]
    fn redraw_reads_matching_cells_and_writes_only_complete_dirty_rows() {
        let layout = render::layout().unwrap();
        let word = |va, access| client_word(layout, va, access);
        let input = word(Layout::INPUT, READ);
        let output = word(layout.output().base, WRITE);
        let end = output + layout.output().bytes as usize / 4;
        let mut grid = [0; std::mem::size_of::<render::Grid>()];
        render::prepare(&mut grid);
        let mut all = vec![CANARY; end + 1024];
        for chip in [Chip::Gfx1103, Chip::Gfx1151] {
            for (damage, band) in [
                (0..1, 0..21),
                (420..462, 420..462),
                (1050..1071, 1050..1071),
            ] {
                all.fill(CANARY);
                let mut words = [0; WORDS];
                let frame = layout.encode_rows(chip, &grid, damage, &mut words).unwrap();
                all[..frame.upload.len()].copy_from_slice(frame.upload);
                for (dst, src) in all[input..input + grid.len() / 4]
                    .iter_mut()
                    .zip(sys::input_words(&grid))
                {
                    *dst = src;
                }
                let mut expected = storage::snapshot(&all);
                for (i, pixel) in expected[output..end].iter_mut().enumerate() {
                    if band.contains(&(i / 1920)) && i % 1920 < 1910 {
                        *pixel = render::expected(i, false);
                    }
                }
                let ib = word(frame.ib, FETCH);
                let last = word(frame.ib + u64::from(frame.ib_bytes) - 4, FETCH);
                let packets = storage::snapshot(&all[ib..=last]);
                assert_eq!(execute_mapped(&mut all, &packets, word), 1910 * band.len());
                assert_eq!(all.iter().zip(expected).position(|(a, b)| *a != b), None);
            }
        }
        let mut words = [CANARY; WORDS];
        let start = 42;
        for invalid in [0..0, start..21, 0..1072, 1050..usize::MAX] {
            assert!(layout
                .encode_rows(Chip::Gfx1103, &grid, invalid, &mut words)
                .is_err());
        }
        assert!(layout
            .encode_rows(Chip::Gfx1103, &grid[4..], 0..1, &mut words)
            .is_err());
        assert_eq!(words, [CANARY; WORDS]);
    }

    #[test]
    fn snapshot_checks_the_entire_read_before_encoding() {
        let plan = |w, h, pitch, len, start| {
            render::ImportPlan::linear(
                Chip::Gfx1103,
                w,
                h,
                pitch,
                len,
                start,
                (u32::from(w) * 4).next_multiple_of(256),
            )
        };
        assert!(plan(33, 3, 160, PAGE, 4096 - 452).is_ok());
        for (w, h, pitch, len, start) in [
            (0, 3, 160, PAGE, 0),
            (33, 0, 160, PAGE, 0),
            (33, 3, 128, PAGE, 0),
            (33, 3, 161, PAGE, 0),
            (33, 3, 160, PAGE, 1),
            (33, 3, 160, PAGE, 4096 - 448),
            (33, 3, 160, PAGE, u32::MAX),
            (33, 3, 160, PAGE - 1, 0),
            (33, 3, 160, Layout::MAX_BYTES + PAGE, 0),
            (8193, 1, 32772, 9 * PAGE, 0),
            (1, 8193, 4, 9 * PAGE, 0),
            (1023, 8192, 4092, Layout::MAX_BYTES, 8 * PAGE as u32 + 4),
            (1025, 8000, 4100, Layout::MAX_BYTES, 0),
        ] {
            assert!(plan(w, h, pitch, len, start).is_err());
        }
    }

    #[test]
    fn snapshot_preserves_alpha_across_independent_pitches_and_plane_offset() {
        for chip in [Chip::Gfx1103, Chip::Gfx1151] {
            for (pitch, offset) in [(132, 0), (256, 0), (256, 268)] {
                let plan = render::ImportPlan::placed(
                    chip,
                    LinearPlane {
                        width: 33,
                        height: 3,
                        pitch: 160,
                        bytes: PAGE,
                        offset: 12,
                    },
                    Placement {
                        pitch,
                        offset,
                        bytes: PAGE,
                    },
                )
                .unwrap();
                let dst = plan.destination;
                assert_eq!(dst.pitch, pitch);
                let word = |va: u64, access: u32| {
                    assert!(va.is_multiple_of(4));
                    let index = ((va - BASE) / 4) as usize;
                    match access {
                        FETCH => assert!(index < 1024),
                        READ => {
                            let i = index - (2048 + 3);
                            assert!(i / 40 < 3 && i % 40 < 33);
                        }
                        WRITE => assert!((dst.base..dst.base + dst.bytes).contains(&va)),
                        _ => panic!(),
                    }
                    index
                };
                let output = word(dst.base, WRITE);
                let mut memory = vec![CANARY; output + 1024];
                memory[..1024].copy_from_slice(&plan.code);
                for i in 0..99 {
                    memory[2051 + i / 33 * 40 + i % 33] = ((i * 31) as u32) << 24 | 0x123456;
                }
                let mut expected = storage::snapshot(&memory);
                for y in 0..3 {
                    let row = output + offset as usize / 4 + y * (pitch as usize / 4);
                    let start = 2051 + y * 40;
                    expected[row..row + 33].copy_from_slice(&memory[start..start + 33]);
                }
                let ib = word(render::ImportPlan::IB, FETCH);
                let packets = &plan.code[ib..ib + SLOT as usize / 4];
                assert_eq!(execute_mapped(&mut memory, packets, word), 99);
                assert_eq!(memory.iter().zip(expected).position(|(a, b)| *a != b), None);
            }
        }
    }
    fn imported_pixels(chip: Chip, image: &[u32], inverted: bool) {
        let plan = render::ImportPlan::new(chip).unwrap();
        let src = plan.source;
        let dst = plan.destination;
        assert_eq!(src.base, BASE + 2 * PAGE);
        assert_eq!(src.bytes, image.len() as u64 * 4);
        assert_eq!(dst.base, src.base + src.bytes + PAGE);
        assert_eq!(dst.bytes, src.bytes);
        let word = |va: u64, access| {
            assert!(va.is_multiple_of(4));
            for (base, size, allowed) in [
                (BASE, PAGE, READ | FETCH),
                (src.base, src.bytes, READ),
                (dst.base, dst.bytes, WRITE),
            ] {
                if (base..base + size).contains(&va) {
                    assert_eq!(access & allowed, access);
                    return ((va - BASE) / 4) as usize;
                }
            }
            panic!("unmapped import address {va:#x}");
        };
        let source = word(src.base, READ);
        let destination = word(dst.base, WRITE);
        let mut all = vec![CANARY; destination + image.len()];
        all[..plan.code.len()].copy_from_slice(&plan.code);
        all[source..source + image.len()].copy_from_slice(image);
        let ib = word(render::ImportPlan::IB, FETCH);
        let packets = &plan.code[ib..ib + SLOT as usize / 4];
        assert_eq!(execute_mapped(&mut all, packets, word), 1919 * 1079);
        assert_eq!(&all[..plan.code.len()], &plan.code);
        assert_eq!(&all[source..source + image.len()], image);
        for (i, pixel) in all[destination..].iter().enumerate() {
            let padding = i % 1920 == 1919 || i >= 1920 * 1079;
            assert_eq!(*pixel, if padding { CANARY } else { image[i] });
            assert_eq!(*pixel, plan.expected(i, inverted));
        }
    }

    #[test]
    fn terminal_renders_a_complete_private_image_without_touching_padding() {
        let font = font::pinned().unwrap();
        let palette = Palette::pinned();
        let mut terminal = Terminal::new(2, 7).unwrap();
        terminal.feed(b"A\x1b[7mB\x1b[0mC\r\n\x1b[1;4mDC");
        let (w, h) = vt_render::cell_size(&font, None);
        for chip in [Chip::Gfx1103, Chip::Gfx1151] {
            for (right, bottom, ib_len) in
                [(0, 0, 256), (1, 0, 512), (0, 1, 512), (w - 1, h - 1, 768)]
            {
                let (width, height) = (7 * w + right, 2 * h + bottom);
                let view = Snapshot::new(&terminal, right == 0, false);
                let mut pixels = vec![0; width * height * 4];
                vt_render::render(&view, &palette, &font, &mut pixels, width, height).unwrap();
                let mut data = vec![0; vt_render::glyph_grid_bytes(&view).unwrap()];
                let grid =
                    vt_render::glyph_grid(&view, &palette, &font, None, &mut data, (width, height))
                        .unwrap();
                let mut storage = [CANARY; WORDS];
                let layout = Layout::new(width as u16, height as u16, grid.cell).unwrap();
                let word = |va, access| client_word(layout, va, access);
                let pitch = layout.output().pitch as usize / 4;
                let start = word(layout.output().base, WRITE);
                let mut all = vec![CANARY; start + layout.output().bytes as usize / 4];
                let frame = layout.encode(chip, grid.bytes, &mut storage).unwrap();
                assert_eq!(frame.ib_bytes, ib_len);
                assert_eq!(frame.ib, BASE + 512);
                all[..frame.upload.len()].copy_from_slice(frame.upload);
                for (dst, src) in all[word(Layout::INPUT, READ)..]
                    .iter_mut()
                    .zip(grid.bytes.as_chunks::<4>().0)
                {
                    *dst = u32::from_le_bytes(*src);
                }
                let mut expected = storage::snapshot(&all);
                for (y, row) in pixels.chunks_exact(width * 4).enumerate() {
                    for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                        expected[start + y * pitch + x] = u32::from_le_bytes(*pixel);
                    }
                }
                let ib = word(frame.ib, FETCH);
                assert_eq!(ib + frame.ib_bytes as usize / 4, frame.upload.len());
                let packets = storage::snapshot(&all[ib..frame.upload.len()]);
                assert_eq!(execute_mapped(&mut all, &packets, word), width * height);
                assert_eq!(all.iter().zip(expected).position(|(a, b)| *a != b), None);
            }
        }
    }

    #[test]
    fn client_ranges_are_checked_before_writing_commands() {
        let data = vec![0; 256 * 1024 + 1024 + 8];
        let dst = Target {
            base: BASE + 10 * PAGE,
            bytes: 31 * 52,
            pitch: 52,
            width: 13,
            height: 31,
        };
        let src = BASE + 20 * PAGE;
        let mut storage = [CANARY; WORDS];
        let mut check = |input, cell, bytes: &[u8], output| {
            glyph_frame(
                Chip::Gfx1103,
                BASE,
                input,
                cell,
                bytes,
                output,
                &mut storage,
            )
            .map(|_| ())
        };
        use td_gpu::Error::*;
        let cell = (6, 16);
        for invalid in [(0, 16), (6, 0), (33, 16), (6, 32), (14, 16)] {
            assert_eq!(check(src, invalid, &data, dst), Err(Geometry));
        }
        assert_eq!(check(src, cell, &data[1..], dst), Err(Length));
        assert_eq!(
            check(src, cell, &data, Target { width: 6, ..dst }),
            Err(Length)
        );
        assert_eq!(
            check(
                src,
                cell,
                &data,
                Target {
                    bytes: dst.bytes - 1,
                    ..dst
                }
            ),
            Err(Length)
        );
        assert_eq!(
            check(src, cell, &data, Target { pitch: 48, ..dst }),
            Err(Geometry)
        );
        assert_eq!(check(src + 1, cell, &data, dst), Err(Address));
        assert_eq!(check(BASE + 512, cell, &data, dst), Err(Overlap));
        assert_eq!(
            check(dst.base + dst.bytes - 4, cell, &data, dst),
            Err(Overlap)
        );
        assert_eq!(
            check(
                src,
                cell,
                &data,
                Target {
                    base: BASE + 1276,
                    ..dst
                }
            ),
            Err(Overlap)
        );
        assert_eq!(
            check(
                src,
                cell,
                &data,
                Target {
                    base: src + data.len() as u64 - 4,
                    ..dst
                }
            ),
            Err(Overlap)
        );
        assert!(storage.iter().all(|word| *word == CANARY));
    }
}
