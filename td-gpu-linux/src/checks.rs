#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;
use std::cell::{Cell, RefCell};
use td_gpu::COMPUTE_PREAMBLE;

#[test]
fn released_input_reuses_unchanged_masks_palette_and_index_blocks() {
    let masks = td_gpu::GlyphGrid::MASK_BYTES as usize;
    let mut replay = [13u8; std::mem::size_of::<render::Grid>()];
    assert_eq!(sys::changed_words(&replay, &replay).count(), 0);
    let mut new = replay;
    let last = new.len() - 1;
    new[15 * 1024 + 11] = 79;
    new[masks + 1024 + 5] = 15;
    new[last] = 99;
    let old = replay;
    let mut written = 0;
    for (i, word) in sys::changed_words(&new, &old) {
        replay[4 * i..4 * i + 4].copy_from_slice(&word.to_le_bytes());
        written += 4;
    }
    assert_eq!(written, 2 * 1024 + new.len() % 1024);
    assert!(replay == new);
    replay[masks] = 23;
    assert_eq!(sys::changed_words(&replay, &new).count(), 256);
    replay.fill(0);
    assert_eq!(sys::changed_words(&new, &replay).count() * 4, new.len());
}

#[test]
fn discovery_uses_only_canonical_render_paths() {
    for minor in 0..=255 {
        let path = sys::render_path(minor);
        assert_eq!(path.is_some(), (128..192).contains(&minor));
        if let Some(bytes) = path {
            assert_eq!(
                render::minor(std::str::from_utf8(&bytes).unwrap()),
                Some(minor)
            );
        }
    }
    assert!(RenderNode::reopen(0).is_none());
    assert!(RenderNode::reopen((227 << 8) | 128).is_none());
}

#[derive(PartialEq, Eq)]
enum Fault {
    None,
    Busy,
    Reset,
    Corrupt,
    FailedWait,
    ReadMismatch,
    ResetAfterRead,
    ResetDuringRun,
    BadLastRead,
    BadMoveRead,
    BadPacket,
    Release,
}
struct Fake {
    image: RefCell<Image>,
    fault: Fault,
    submits: Cell<usize>,
    reads: Cell<usize>,
    released: Cell<bool>,
}

impl Device for &Fake {
    fn upload(&self, image: &Image) -> Result<()> {
        *self.image.borrow_mut() = *image;
        Ok(())
    }
    fn state(&self) -> Result<()> {
        if (self.fault == Fault::Reset && self.submits.get() > 0)
            || (self.fault == Fault::ResetDuringRun && self.submits.get() == 70)
            || (self.fault == Fault::ResetAfterRead && self.reads.get() > 0)
        {
            Err(Error::Reset(5))
        } else {
            Ok(())
        }
    }
    fn submit(&self, pass: Pass) -> Result<u64> {
        let n = self.submits.get();
        if n < 5 {
            assert_eq!(n, pass as usize);
            if n < 3 {
                model::run(&mut self.image.borrow_mut(), pass);
            }
        } else if n >= 246 {
            assert_eq!(pass, Pass::Glyphs);
        } else {
            assert_eq!(
                pass,
                if n % 2 == 1 {
                    Pass::Desktop
                } else {
                    Pass::Move
                }
            );
        }
        self.submits.set(n + 1);
        Ok(self.submits.get() as u64)
    }
    fn done(&self, seq: u64) -> Result<bool> {
        assert_eq!(seq, self.submits.get() as u64);
        if self.fault == Fault::FailedWait {
            return Err(Error::Fence);
        }
        Ok(self.fault != Fault::Busy)
    }
    fn read(&self, image: &mut Image, pass: Pass) -> Result<()> {
        self.reads.set(self.reads.get() + 1);
        assert_eq!(
            (self.submits.get(), pass),
            match self.reads.get() {
                1 => (1, Pass::Fill),
                2 => (2, Pass::Copy),
                3 => (3, Pass::Over),
                4 => (4, Pass::Desktop),
                5 => (5, Pass::Move),
                6 => (245, Pass::Move),
                7 => (246, Pass::Desktop),
                8 => (247, Pass::Glyphs),
                9 => (367, Pass::Glyphs),
                _ => return Err(Error::Fence),
            }
        );
        if matches!(self.fault, Fault::ReadMismatch | Fault::ResetAfterRead)
            || (self.fault == Fault::BadMoveRead && self.reads.get() == 6)
            || (self.fault == Fault::BadLastRead && self.reads.get() == 9)
        {
            return Err(Error::Mismatch {
                word: 4096,
                expected: 5,
                actual: 7,
            });
        }
        *image = *self.image.borrow();
        if self.fault == Fault::BadPacket && self.reads.get() == 9 {
            image[1][0] ^= 1;
        }
        if self.fault == Fault::Corrupt {
            image[3][65] = 0;
        }
        Ok(())
    }
    fn release(self) -> Result<()> {
        if self.fault == Fault::Release {
            return Err(Error::Mapping);
        }
        self.released.set(true);
        Ok(())
    }
}

#[test]
fn client_requires_one_canonical_render_node() {
    for (name, minor) in [
        ("/dev/dri/renderD128", Some(128)),
        ("/dev/dri/renderD191", Some(191)),
        ("/dev/dri/renderD127", None),
        ("/dev/dri/renderD192", None),
        ("/dev/dri/renderD0128", None),
        ("/dev/dri/renderD128/", None),
        ("/dev/dri/renderD128/../card0", None),
        ("/dev/dri/card0", None),
        ("renderD128", None),
        ("/proc/self/fd/0", None),
    ] {
        assert_eq!(render::minor(name), minor, "{name}");
    }
}

#[test]
fn client_requires_both_readbacks_and_every_fence() {
    for (bad_submit, bad_read) in [(0, 0), (1, 0), (73, 0), (121, 0), (0, 1), (0, 2)] {
        let mut samples = [Duration::ZERO; SAMPLES];
        let submits = Cell::new(0);
        let mut reads = 0;
        let result = render::measure(
            &mut samples,
            || {
                let seq = submits.get() + 1;
                submits.set(seq);
                if seq == bad_submit {
                    return Err(Error::Fence);
                }
                Ok((seq, Duration::from_micros(seq)))
            },
            || {
                reads += 1;
                assert_eq!(submits.get(), if reads == 1 { 1 } else { 121 });
                if reads == bad_read {
                    return Err(Error::Mapping);
                }
                Ok(())
            },
        );
        if bad_submit != 0 {
            assert_eq!(result, Err(Error::Fence));
            assert_eq!(submits.get(), bad_submit);
            assert_eq!(reads, usize::from(bad_submit > 1));
        } else if bad_read != 0 {
            assert_eq!(result, Err(Error::Mapping));
            assert_eq!(reads, bad_read);
            assert_eq!(submits.get(), if bad_read == 1 { 1 } else { 121 });
        } else {
            assert_eq!(result, Ok(()));
            assert_eq!(reads, 2);
            assert_eq!(
                samples,
                std::array::from_fn(|i| Duration::from_micros(i as u64 + 2))
            );
        }
    }
}

#[test]
fn client_repaints_only_after_successful_fences_and_readbacks() {
    for (bad_draw, bad_read) in [(0, 0), (1, 0), (60, 0), (120, 0), (0, 1), (0, 2)] {
        let mut grid = [0; std::mem::size_of::<render::Grid>()];
        render::prepare(&mut grid);
        let mut samples = [Duration::ZERO; SAMPLES];
        let draws = Cell::new(0);
        let mut reads = 0;
        let result = render::repaint(
            &mut grid,
            &mut samples,
            |data| {
                let n = draws.get() + 1;
                draws.set(n);
                let index = td_gpu::GlyphGrid::MASK_BYTES as usize / 4;
                let mask = if n % 2 == 1 { 0xffffff } else { 0 };
                assert_eq!(
                    sys::input_words(data).nth(index),
                    Some(desktop::initial(index) ^ mask)
                );
                if n == bad_draw {
                    return Err(Error::Fence);
                }
                Ok(Duration::from_micros(n as u64))
            },
            |_, inverted| {
                reads += 1;
                assert_eq!(inverted, reads == 1);
                assert_eq!(draws.get(), if inverted { 1 } else { SAMPLES });
                if reads == bad_read {
                    return Err(Error::Mapping);
                }
                Ok(())
            },
        );
        if bad_draw != 0 {
            assert_eq!(result, Err(Error::Fence));
            assert_eq!(draws.get(), bad_draw);
            assert_eq!(reads, usize::from(bad_draw > 1));
        } else if bad_read != 0 {
            assert_eq!(result, Err(Error::Mapping));
            assert_eq!(draws.get(), if bad_read == 1 { 1 } else { SAMPLES });
        } else {
            assert_eq!(result, Ok(()));
            assert_eq!(reads, 2);
            assert_eq!(
                samples,
                std::array::from_fn(|i| Duration::from_micros(i as u64 + 1))
            );
        }
    }
}

#[test]
fn packet_records_cover_exactly_the_submitted_words() {
    for chip in [Chip::Gfx1103, Chip::Gfx1151] {
        let mut image = [[0; 1024]; 4];
        prepare(chip, &mut image).unwrap();
        let mut storage = [0; RECORD_BYTES];
        let mut next = 0;
        for pass in passes() {
            let [_, address, size_and_engine, _] = sys::ib_descriptor(pass);
            let count = (size_and_engine as u32 / 4) as usize;
            assert_eq!(address, IB + 4 * next as u64);
            let line = packet_record(chip, pass, &image[1], &mut storage).unwrap();
            eprint!("{line}");
            assert!(line.len() <= 4096);
            let prefix = match chip {
                Chip::Gfx1103 => "TD-GPU-PM4 Gfx1103 ",
                Chip::Gfx1151 => "TD-GPU-PM4 Gfx1151 ",
            };
            let name = match pass {
                Pass::Fill => "Fill ",
                Pass::Copy => "Copy ",
                Pass::Over => "Over ",
                Pass::Desktop => "Desktop ",
                Pass::Move => "Move ",
                Pass::Glyphs => "Glyphs ",
            };
            let hex = line
                .strip_prefix(prefix)
                .unwrap()
                .strip_prefix(name)
                .unwrap()
                .strip_suffix('\n')
                .unwrap();
            assert!(hex
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
            assert_eq!(hex.len(), count * 8);
            for (i, word) in image[1][next..next + count].iter().enumerate() {
                assert_eq!(u32::from_str_radix(&hex[i * 8..][..8], 16).unwrap(), *word);
            }
            next += count;
            let short = line.len() - 1;
            assert_eq!(
                packet_record(chip, pass, &image[1], &mut storage[..short]),
                Err(Error::Encoding)
            );
        }
        assert_eq!(next, 640);
    }
}

#[test]
fn execution_requires_fence_and_clean_context_before_read_or_reuse() {
    for (fault, expected, reads) in [
        (Fault::None, Ok(()), 9),
        (Fault::Release, Err(Error::Mapping), 9),
        (
            Fault::BadPacket,
            Err(Error::Mismatch {
                word: 1024,
                expected: COMPUTE_PREAMBLE[0],
                actual: COMPUTE_PREAMBLE[0] ^ 1,
            }),
            9,
        ),
        (Fault::ResetDuringRun, Err(Error::Reset(5)), 5),
        (
            Fault::BadLastRead,
            Err(Error::Mismatch {
                word: 4096,
                expected: 5,
                actual: 7,
            }),
            9,
        ),
        (
            Fault::BadMoveRead,
            Err(Error::Mismatch {
                word: 4096,
                expected: 5,
                actual: 7,
            }),
            6,
        ),
        (Fault::Busy, Err(Error::Timeout), 0),
        (Fault::Reset, Err(Error::Reset(5)), 0),
        (Fault::ResetAfterRead, Err(Error::Reset(5)), 1),
        (
            Fault::ReadMismatch,
            Err(Error::Mismatch {
                word: 4096,
                expected: 5,
                actual: 7,
            }),
            1,
        ),
        (Fault::FailedWait, Err(Error::Fence), 0),
        (
            Fault::Corrupt,
            Err(Error::Mismatch {
                word: 3072 + 65,
                expected: CANARY,
                actual: 0,
            }),
            1,
        ),
    ] {
        let mut image = [[0; 1024]; 4];
        prepare(Chip::Gfx1103, &mut image).unwrap();
        // With no time left, a completed poll or an error still wins.
        let budget = Duration::ZERO;
        let fake = Fake {
            image: RefCell::new([[0; 1024]; 4]),
            fault,
            submits: Cell::new(0),
            reads: Cell::new(0),
            released: Cell::new(false),
        };
        let mut remaining = passes();
        let mut emitted = 0;
        let result = execute(&fake, Chip::Gfx1103, image, budget, |line| {
            assert!(fake.released.get());
            assert_eq!(fake.reads.get(), 9);
            let pass = remaining.next().unwrap();
            let mut storage = [0; RECORD_BYTES];
            assert_eq!(
                line,
                packet_record(Chip::Gfx1103, pass, &image[1], &mut storage).unwrap()
            );
            emitted += 1;
            Ok(())
        });
        assert_eq!(result, expected);
        assert_eq!(emitted, if expected.is_ok() { 6 } else { 0 });
        assert_eq!(fake.reads.get(), reads);
        assert_eq!(
            fake.submits.get(),
            match fake.fault {
                Fault::None | Fault::BadLastRead | Fault::BadPacket | Fault::Release => 367,
                Fault::BadMoveRead => 245,
                Fault::ResetDuringRun => 70,
                _ => 1,
            }
        );
        assert_eq!(fake.released.get(), expected.is_ok());
    }
}

#[test]
fn nearest_rank_latency_counts_only_samples_past_one_refresh() {
    let mut times = std::array::from_fn(|i| Duration::from_micros((120 - i) as u64));
    times[0] = Duration::from_nanos(16_666_666);
    times[1] = Duration::from_nanos(16_666_667);
    times[2] = Duration::from_micros(20_000);
    assert_eq!(
        latency(&mut times).unwrap(),
        Latency {
            p50_us: 60,
            p95_us: 114,
            p99_us: 16666,
            max_us: 20_000,
            over_60hz: 2
        }
    );
}

#[test]
fn command_processor_and_shader_fetches_require_executable_pages() {
    let access = |va: u64| {
        let mut end = BASE;
        sys::ACCESS[sys::LENGTHS
            .iter()
            .position(|len| {
                end += len;
                va < end
            })
            .unwrap()]
    };
    for chip in [Chip::Gfx1103, Chip::Gfx1151] {
        let mut image = [[0; 1024]; 4];
        prepare(chip, &mut image).unwrap();
        for pass in passes() {
            let [flags, ib, size_and_engine, target] = sys::ib_descriptor(pass);
            assert_eq!(flags, 1 << 38);
            assert_eq!(target, 0);
            assert_eq!(ib, IB + pass.offset());
            assert_eq!(size_and_engine, (1 << 32) | pass.bytes());
            // The command processor fetches the IB before shader launch.
            assert_eq!(access(ib), 2 | 8, "IB fetch at {ib:#x}");
            assert_eq!(access(ib + pass.bytes() - 1), 2 | 8);
            if matches!(pass, Pass::Desktop | Pass::Move) {
                assert_eq!(ib, IB + if pass == Pass::Desktop { 768 } else { 1536 });
                assert_eq!(pass.bytes(), 768);
                assert!(image[1][640..].iter().all(|&w| w == 0));
                assert!(image[0][192..576]
                    .iter()
                    .chain(&image[0][640..])
                    .all(|&w| w == 0xbf9f0000));
                continue;
            }
            let lo = pass.offset() as usize / 4 + COMPUTE_PREAMBLE.len() + 2;
            let program = (u64::from(image[1][lo + 1]) << 40) | (u64::from(image[1][lo]) << 8);
            assert_eq!(program, BASE + pass.offset());
            assert_eq!(image[1][lo + 1], ((BASE + pass.offset()) >> 40) as u32);
            assert_eq!(access(program), 2 | 8);
            assert_eq!(access(program + SLOT - 1), 2 | 8);
        }
        assert_eq!(access(SOURCE), 2);
        assert_eq!(access(OUTPUT), 2 | 4);
        let start = OUTPUT + PAGE;
        let screen = start + 4915200;
        assert_eq!((access(start), access(screen - 4)), (2, 2));
        assert_eq!((access(screen), access(screen + 8294400 - 4)), (6, 6));
        for &pass in SINGLE {
            for i in [
                0,
                desktop::INPUT_WORDS - 1,
                desktop::INPUT_WORDS,
                desktop::WORDS - 1,
            ] {
                assert_eq!(desktop::expected(i, pass), desktop::initial(i));
            }
        }
    }
}

#[test]
fn scene_slots_are_padded_and_independent() {
    for chip in [Chip::Gfx1103, Chip::Gfx1151] {
        let mut image = [[0; 1024]; 4];
        prepare(chip, &mut image).unwrap();
        assert_ne!(image[2][..512], image[2][512..]);
        for (&pass, len) in SINGLE.iter().zip([11, 18, 61]) {
            let i = pass.offset() as usize / 4;
            let [code, ib, _, _] = &image;
            assert_eq!(
                &ib[i..i + 21],
                &[
                    0xc0067602, 0x215, 0, !0, !0, 0, !0, !0, 0xc0057602, 0x22b, !0, !0, !0, !0, 64,
                    0xc0047602, 0x224, 0, 0, 0, 0,
                ]
            );
            assert_eq!(ib[i + 21 + 2], ((BASE + pass.offset()) >> 8) as u32);
            let n = 21 + if pass == Pass::Fill { 28 } else { 30 };
            assert_eq!(ib[i + n], 0xc0001000 | ((62 - n as u32) << 16));
            assert!(ib[i + n + 1..i + 64].iter().all(|w| *w == 0));
            assert_eq!(code[i + len - 1], 0xbfb00000);
            assert!(code[i + len..i + 64].iter().all(|w| *w == 0xbf9f0000));
            reference(pass, &mut image);
            // Pixel zero sees a transparent foreground over opaque blue.
            assert_eq!(
                image[3][0],
                if pass == Pass::Fill {
                    0x6723e1
                } else {
                    0x0000ff
                }
            );
            for (i, &word) in image[3].iter().enumerate() {
                assert_eq!(word == CANARY, i % STRIDE >= 65 || i / STRIDE >= 4);
            }
        }
    }
    assert_eq!(over(0x006633aa, 0), 0x006633aa);
    assert_eq!(over(0x006633aa, 0xff102030), 0x00102030);
    assert_eq!(over(0x00808080, 0x80fe1001), 0x00ff4f40);
}

#[cfg(test)]
mod confinement {
    use super::*;
    #[test]
    fn syscall_and_mapping_boundary_is_closed() {
        let names = [
            "lib.rs",
            "main.rs",
            "sys.rs",
            "render.rs",
            "desktop.rs",
            "mixed.rs",
            "checks.rs",
            "model.rs",
        ];
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let files = std::fs::read_dir(directory).unwrap();
        for file in files {
            let file = file.unwrap();
            assert!(file.file_type().unwrap().is_file());
            assert!(names.contains(&file.file_name().to_str().unwrap()));
        }
        let compact = |file: &str| -> String {
            file.lines()
                .map(|s| s.split_once("//").map_or(s, |(code, _)| code))
                .flat_map(str::chars)
                .filter(|c| !c.is_whitespace())
                .collect()
        };
        for (file, policy) in [
            (include_str!("main.rs"), "#![forbid(unsafe_code)]"),
            (include_str!("lib.rs"), "#![deny(unsafe_code)]"),
            (include_str!("render.rs"), ""),
            (include_str!("desktop.rs"), ""),
            (include_str!("mixed.rs"), ""),
            (include_str!("sys.rs"), ""),
        ] {
            let code = compact(file);
            assert!(code.contains(policy));
            let allowed = if file == include_str!("sys.rs") {
                6
            } else {
                usize::from(!policy.is_empty())
            };
            assert_eq!(code.matches("unsafe").count(), allowed);
            for forbidden in ["include!", "#[path", "/*", "cfg_attr"] {
                assert!(!code.contains(forbidden), "{forbidden}");
            }
        }
        let sys = include_str!("sys.rs");
        let code = compact(sys);
        for (pattern, count) in [
            ("#[allow(unsafe_code)]fnsyscall(", 1),
            ("#[allow(unsafe_code)]fntransfer(", 1),
            ("#[allow(unsafe_code)]fnexport_image(", 1),
            ("unsafe{", 3),
            ("from_raw_fd(", 1),
            ("export_image(", 2),
            ("prime(", 4),
            ("bind_handle(", 6),
            ("Request::Import", 4),
            ("Request::Export", 2),
            ("asm!", 1),
            ("syscall(", 7),
            ("fnmap(&self,card:BorrowedFd<'_>,prot:usize)", 1),
            ("self.map(card,prot)?", 1),
            (".map(card,", 2),
            (".unmap(address)?", 1),
            ("syscall(SYS_IOCTL,[card.as_raw_fd()asusize,opasusize,words.as_mut_ptr()asusize,0,0,0,]", 2),
            ("constSYS_", 5),
            ("read_volatile(", 1),
            ("write_volatile(", 1),
            ("ioctl(", 11),
        ] {
            assert_eq!(code.matches(pattern).count(), count, "{pattern}");
        }
        for required in [
            "letmutoffset=0;for(&flags,&length)inACCESS.iter().zip(LENGTHS)",
            "letcount=self.bytes/4;",
            "letwrite=|i,word|{ifi>=count{returnErr(Error::Encoding);}data.wrapping_add(i).write_volatile(word);Ok(())};",
            "Transfer::Upload(words)=>(0..count).try_for_each(|i|{letword=words.next().ok_or(Error::Encoding)?;write(i,word)",
            "Transfer::Patch(grid,old)=>{changed_words(grid,old).try_for_each(|(i,word)|write(i,word))}",
            "ifletSome(old)=previous.filter(|old|old.len()==grid.len()){self.input.transfer(card,Transfer::Patch(grid,old))?;}else{self.input.upload(card,input_words(grid))?;}",
            "Transfer::Read(check)=>(0..count).try_for_each(|i|{letactual=data.wrapping_add(i).read_volatile();",
            "syscall(SYS_PRCTL,[1,9,0,0,0,0])",
            "syscall(SYS_MMAP,[0,self.bytes,prot,1,card.as_raw_fd()asusize,self.offset,]",
            "syscall(SYS_MUNMAP,[address,self.bytes,0,0,0,0])",
            "Request::Context,[1,0]",
            "Request::Context,[4,u64::from(self.ctx)]",
            "Request::Context,[2,u64::from(self.ctx)]",
            "Request::Create,[bytesasu64,PAGE,2,1]",
            "Request::Info,[info.as_mut_ptr()asu64,pair(40,2),u64::from(COMPUTE),0]",
            "letop=ifflags==0{pair(2,0)}else{pair(1,flags)}",
            "Request::Va,[u64::from(handle),op,address,offset,length,0,0,0",
            "bind_handle(card,self.handle,address,offset,length,flags)",
            "self.buffer.bind(self.queue.card,BASE+offset,offset,length,ifmap{flags}else{0},)?;",
            "code.bind(card,Layout::EXECUTABLE,0,Layout::PAGE,2|8)?;",
            "input.bind(card,Layout::INPUT,0,input.bytesasu64,2)?;",
            "output.bind(card,layout.output().base,0,output.bytesasu64,2|4)?;",
            "output.upload(card,std::iter::repeat(0))?;",
            "letentries=handles.map(u64::from);super::timed(budget,||self.state(),||{on_dispatch();self.dispatch(&entries,ib)},|seq|self.done(seq),)",
            "self.queue.submit_image([self.code.handle,self.input.handle,self.output.handle],ib,self.budget,||{},)",
            "letlist=[0,pair(entries.len()asu32,8),entries.as_ptr()asu64];",
            "render::measure(samples,||client.submit(ib),||client.verify(grid,false))?;",
            "render::repaint(grid,redraws,|data|client.draw(data,None,None),|data,inverted|client.verify(data,inverted),)?;letmutsurface=client.export()?;",
            "letreader=Reader::create(open_node(path)?,&surface)?;reader.copy()?;reader.verify(false)?;",
            "letmutinverted=*grid;render::invert(&mutinverted);surface=surface.try_redraw(&inverted,None,Some(grid))?;surface.client.verify(&inverted,true)?;reader.copy()?;reader.verify(true)?;",
            "surface=surface.try_redraw(grid,None,Some(&inverted))?;surface.client.verify(grid,false)?;letSurface{client,image}=surface;client.release()?;",
            "render::measure(copies,||reader.copy(),||reader.verify(false))?;reader.release()?;",
            "letnode=open_node(path).ok()?;(node.chip==Chip::Gfx1103).then_some(node)",
            "letclient=Client::create(self.file,self.chip,layout,FRAME_WAIT).ok()?;client.draw(grid,None,None).ok()?;client.export().ok()",
            "fntry_redraw(self,grid:&[u8],pixels:Option<Range<usize>>,previous:Option<&[u8]>,)->Result<Self>{self.client.draw(grid,pixels,previous)?;Ok(self)}",
            "letib=self.upload(grid,pixels,previous)?;self.submit(ib)?;",
            "export_image(self.queue.card.as_fd(),&self.output)",
            "mutwords:[u32;3])->Result<[u32;3]>{if!matches!(op,Request::Export|Request::Import){returnErr(Error::Encoding);}",
            "let[_,_,raw]=prime(card,Request::Export,[output.handle,0x80000,u32::MAX])?;",
            "ifnode.chip!=surface.client.chip||node.device()!=producer.rdev()",
            "ifshape(surface.layout().output())!=shape(plan.source)",
            "letsource=import_plane(card,surface.image.as_fd(),&plan)?;",
            "let[source,_,_]=prime(card,Request::Import,[0,0,image.as_raw_fd()asu32])?;",
            "bind_handle(card,source,plan.source.base,0,plan.source.bytes,2)?;",
            "bind_handle(card,source,input.base,0,input.bytes,0)?;close_handle(card,source)",
            "retire_plane(card,self.source,&self.plan)?;",
            "let[out,_,_]=prime(card,Request::Import,[0,0,destination.as_raw_fd()asu32],)?;ifout==source||out==self.code.handle{returnErr(Error::Mapping);}",
            "bind_handle(card,out,target.base,0,target.bytes,2|4)?;self.queue.submit_image([self.code.handle,source,out],descriptor(render::ImportPlan::IB,SLOTasu32),Duration::from_millis(750),||failure=SnapshotError::Unretired,)?;failure=SnapshotError::Retry;bind_handle(card,out,target.base,0,target.bytes,0)?;close_handle(card,out)?;retire_plane(card,source,&plan)?;",
            "letsource=import_plane(card,image,&plan)?;self.queue.submit_image([self.code.handle,source,output.buffer.handle],descriptor(render::ImportPlan::IB,SLOTasu32),Duration::from_millis(750),||*failure=SnapshotError::Unretired,)?;*failure=SnapshotError::Retry;retire_plane(card,source,&plan)?;",
            "address:output.map(card,1)?",
            "self.buffer.unmap(std::mem::take(&mutself.address))?;",
            "letbytes=usize::from(plane.width)*4*usize::from(plane.height);",
            "ifbytes>output.buffer.bytes||syscall(SYS_PWRITE64,[destination.as_raw_fd()asusize,output.address,bytes,0,0,0,],)!=bytesasisize",
            "code.bind(card,Layout::EXECUTABLE,0,PAGE,2|8)?;",
            "output.bind(card,target.base,0,target.bytes,2|4)?;",
            "self.queue.submit_image([self.code.handle,self.source,self.output.handle],descriptor(render::ImportPlan::IB,SLOTasu32),Duration::from_secs(1),||{},)",
            "letfd=i32::try_from(raw).map_err(|_|Error::Mapping)?;letfile=unsafe{File::from_raw_fd(fd)};",
            "letminor=render::minor(path).ok_or(Error::Unsupported)?;",
            ".custom_flags(0x20000).open(path)",
            "meta.rdev()!=(226<<8)|u64::from(minor)",
            "if!meta.file_type().is_char_device()||!(128..192).contains(&minor)",
            "ifbytes==0||bytes>Layout::MAX_BYTESasusize||!bytes.is_multiple_of(PAGEasusize)",
            "Transfer::Upload(_)|Transfer::Patch(..)=>3,Transfer::Read(_)=>1,",
            "letchip=client_chip(&file,minor)?;Ok(RenderNode{file,minor,chip})",
            "Request::Wait,[seq,0,u64::from(COMPUTE),pair(0,self.ctx)]",
            ".dispatch(&[u64::from(self.buffer.handle)],ib_descriptor(pass))",
            "letcommands=[pair(1,8),ib.as_ptr()asu64];",
            "letchunks=[handles.as_ptr()asu64,commands.as_ptr()asu64];",
            "Request::Submit,[u64::from(self.ctx),2,chunks.as_ptr()asu64]",
        ] {
            assert!(code.contains(required), "{required}");
        }
        let requests = sys
            .split_once("enum Request {")
            .unwrap()
            .1
            .split_once('}')
            .unwrap()
            .0;
        assert_eq!(
            requests.trim(),
            "Version = 0xc040_6400,
    Close = 0x4008_6409,
    Export = 0xc00c_642d,
    Import = 0xc00c_642e,
    Create = 0xc020_6440,
    Offset = 0xc008_6441,
    Context = 0xc010_6442,
    Submit = 0xc018_6444,
    Info = 0x4020_6445,
    Va = 0x4040_6448,
    Wait = 0xc020_6449,"
        );
        for line in [
            "const SYS_MMAP: usize = 9;",
            "const SYS_MUNMAP: usize = 11;",
            "const SYS_IOCTL: usize = 16;",
            "const SYS_PWRITE64: usize = 18;",
            "const SYS_PRCTL: usize = 157;",
        ] {
            assert!(sys.contains(line));
        }
        assert_eq!(sys::ACCESS, &[10, 10, 2, 6, 2, 6]);
        assert_eq!(sys::LENGTHS, &[4096, 4096, 4096, 4096, 4915200, 8294400]);
        assert_eq!(
            sys::LENGTHS.iter().sum::<u64>() as usize,
            size_of::<Image>() + desktop::WORDS * 4
        );
        assert_eq!(size_of::<Image>(), 16384);
        for (request, count) in [
            ("Request::Version", 3),
            ("Request::Close", 2),
            ("Request::Export", 2),
            ("Request::Context", 5),
            ("Request::Create", 2),
            ("Request::Offset", 2),
            ("Request::Submit", 2),
            ("Request::Info", 2),
            ("Request::Va", 2),
            ("Request::Wait", 3),
        ] {
            assert_eq!(sys.matches(request).count(), count, "{request}");
        }
    }
}
