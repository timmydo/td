#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;
use std::cell::{Cell, RefCell};

#[derive(PartialEq, Eq)]
enum Fault {
    None,
    Busy,
    Reset,
    Corrupt,
    FailedWait,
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
        if self.fault == Fault::Reset && self.submits.get() > 0 {
            Err(Error::Reset(5))
        } else {
            Ok(())
        }
    }
    fn submit(&self, pass: Pass) -> Result<u64> {
        assert_eq!(self.submits.get(), pass as usize);
        self.submits.set(self.submits.get() + 1);
        model::run(&mut self.image.borrow_mut(), pass);
        Ok(self.submits.get() as u64)
    }
    fn done(&self, seq: u64) -> Result<bool> {
        assert_eq!(seq, self.submits.get() as u64);
        if self.fault == Fault::FailedWait {
            return Err(Error::Fence);
        }
        Ok(self.fault != Fault::Busy)
    }
    fn read(&self, image: &mut Image) -> Result<()> {
        self.reads.set(self.reads.get() + 1);
        *image = *self.image.borrow();
        if self.fault == Fault::Corrupt {
            image[3][65] = 0;
        }
        Ok(())
    }
    fn release(self) -> Result<()> {
        self.released.set(true);
        Ok(())
    }
}

#[test]
fn execution_requires_fence_and_clean_context_before_read_or_reuse() {
    for (fault, expected, reads) in [
        (Fault::None, Ok(()), 3),
        (Fault::Busy, Err(Error::Timeout), 0),
        (Fault::Reset, Err(Error::Reset(5)), 0),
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
        assert_eq!(execute(&fake, image, budget), expected);
        assert_eq!(fake.reads.get(), reads);
        assert_eq!(fake.submits.get(), if expected.is_ok() { 3 } else { 1 });
        assert_eq!(fake.released.get(), expected.is_ok());
    }
}

#[test]
fn command_processor_and_shader_fetches_require_executable_pages() {
    let access = |va: u64| sys::ACCESS[((va - BASE) / PAGE) as usize];
    for chip in [Chip::Gfx1103, Chip::Gfx1151] {
        let mut image = [[0; 1024]; 4];
        prepare(chip, &mut image).unwrap();
        for &pass in PASSES {
            let [flags, ib, size_and_engine, target] = sys::ib_descriptor(pass);
            assert_eq!(flags, 1 << 38);
            assert_eq!(target, 0);
            assert_eq!(ib, IB + pass.offset());
            assert_eq!(size_and_engine, (1 << 32) | SLOT);
            // The command processor fetches the IB before shader launch.
            assert_eq!(access(ib), 2 | 8, "IB fetch at {ib:#x}");
            assert_eq!(access(ib + SLOT - 1), 2 | 8);
            let lo = pass.offset() as usize / 4 + COMPUTE_PREAMBLE.len() + 2;
            let program = (u64::from(image[1][lo + 1]) << 40) | (u64::from(image[1][lo]) << 8);
            assert_eq!(program, BASE + pass.offset());
            assert_eq!(image[1][lo + 1], ((BASE + pass.offset()) >> 40) as u32);
            assert_eq!(access(program), 2 | 8);
            assert_eq!(access(program + SLOT - 1), 2 | 8);
        }
        assert_eq!(access(SOURCE), 2);
        assert_eq!(access(OUTPUT), 2 | 4);
    }
}

#[test]
fn scene_slots_are_padded_and_independent() {
    for chip in [Chip::Gfx1103, Chip::Gfx1151] {
        let mut image = [[0; 1024]; 4];
        prepare(chip, &mut image).unwrap();
        assert_ne!(image[2][..512], image[2][512..]);
        for &pass in PASSES {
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
            let len = match pass {
                Pass::Fill => 11,
                Pass::Copy => 18,
                Pass::Over => 61,
            };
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
            "wave32.rs",
            "scene.rs",
            "frames.rs",
            "batch.rs",
            "tests.rs",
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
            (include_str!("main.rs"), "#![deny(unsafe_code)]"),
            (include_str!("lib.rs"), "#![forbid(unsafe_code)]"),
            (include_str!("wave32.rs"), ""),
            (include_str!("scene.rs"), ""),
            (include_str!("frames.rs"), ""),
            (include_str!("batch.rs"), ""),
            (include_str!("sys.rs"), ""),
        ] {
            let code = compact(file);
            assert!(code.contains(policy));
            let allowed = if file == include_str!("sys.rs") {
                4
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
            ("unsafe{", 2),
            ("asm!", 1),
            ("syscall(", 5),
            ("constSYS_", 4),
            ("read_volatile(", 1),
            ("write_volatile(", 1),
            ("ioctl(", 11),
        ] {
            assert_eq!(code.matches(pattern).count(), count, "{pattern}");
        }
        for required in [
            "syscall(SYS_IOCTL,[card.as_raw_fd()asusize,opasusize,words.as_mut_ptr()asusize,0,0,0,]",
            "syscall(SYS_PRCTL,[1,9,0,0,0,0])",
            "syscall(SYS_MMAP,[0,BYTES,prot,1,self.card.as_raw_fd()asusize,self.offset,]",
            "syscall(SYS_MUNMAP,[addressasusize,BYTES,0,0,0,0])",
            "Request::Context,[1,0]",
            "Request::Context,[4,u64::from(self.ctx)]",
            "Request::Context,[2,u64::from(self.ctx)]",
            "Request::Create,[BYTESasu64,PAGE,2,1]",
            "Request::Info,[info.as_mut_ptr()asu64,pair(40,2),u64::from(COMPUTE),0]",
            "letop=ifmap{pair(1,flags)}else{pair(2,0)}",
            "Request::Va,[u64::from(self.handle),op,BASE+offset,offset,PAGE,0,0,0,]",
            "Request::Wait,[seq,0,u64::from(COMPUTE),pair(0,self.ctx)]",
            "letib=ib_descriptor(pass);",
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
            "const SYS_PRCTL: usize = 157;",
        ] {
            assert!(sys.contains(line));
        }
        assert_eq!(sys::ACCESS, &[10, 10, 2, 6]);
        assert_eq!(size_of::<Image>(), 16384);
        for (request, count) in [
            ("Request::Version", 3),
            ("Request::Close", 1),
            ("Request::Context", 4),
            ("Request::Create", 1),
            ("Request::Offset", 1),
            ("Request::Submit", 1),
            ("Request::Info", 2),
            ("Request::Va", 1),
            ("Request::Wait", 2),
        ] {
            assert_eq!(sys.matches(request).count(), count);
        }
    }
}
