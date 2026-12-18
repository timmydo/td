//! Closed classic BPF computation policy. Dispatches retain the syscall
//! number until a match. Every argument check ends in a return.

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Instruction {
    code: u16,
    yes: u8,
    no: u8,
    k: u32,
}

const fn op(code: u16, yes: u8, no: u8, k: u32) -> Instruction {
    Instruction { code, yes, no, k }
}

const KILL: Instruction = op(6, 0, 0, 0x8000_0000);
const DENY: Instruction = op(6, 0, 0, 0x0005_0000 | 38); // ENOSYS
const ALLOW: Instruction = op(6, 0, 0, 0x7fff_0000);
const THREAD: u32 = 0x003d_0f00;

const fn load(offset: u32) -> Instruction {
    op(0x20, 0, 0, offset)
}

const fn dispatch(number: u32, skip: u8) -> Instruction {
    op(0x15, 0, skip, number)
}

const fn require(word: u32) -> Instruction {
    op(0x15, 1, 0, word)
}

pub(crate) fn program<R>(pid: u32, consume: impl FnOnce(&[Instruction]) -> R) -> R {
    #[rustfmt::skip]
    let instructions = [
        load(4), require(0xc000_003e), KILL,
        load(0), dispatch(u32::MAX, 1), DENY,
        op(0x45, 0, 1, 0x4000_0000), KILL, // x32
        dispatch(0, 4), load(16), require(0), DENY, ALLOW, // read
        dispatch(1, 4), load(16), require(1), DENY, ALLOW, // write
        dispatch(9, 14), // mmap, private anonymous only
            load(36), require(0), DENY,
            load(44), require(0), DENY,
            load(32), op(0x45, 0, 1, 4), DENY,
            load(40), op(0x54, 0, 0, 0x2f), require(0x22), DENY, ALLOW,
        dispatch(10, 7), load(36), require(0), DENY,
            load(32), op(0x45, 0, 1, 4), DENY, ALLOW, // mprotect
        dispatch(56, 7), // clone, exact thread flags including the high word
            load(20), require(0), DENY, load(16), require(THREAD), DENY, ALLOW,
        dispatch(234, 4), load(16), require(pid), DENY, ALLOW, // tgkill
        dispatch(228, 4), load(16), op(0x45, 0, 1, !1), DENY, ALLOW, // clock_gettime
        dispatch(230, 4), load(16), op(0x45, 0, 1, !1), DENY, ALLOW, // clock_nanosleep
        dispatch(11, 1), ALLOW,  // munmap
        dispatch(12, 1), ALLOW,  // brk
        dispatch(13, 1), ALLOW,  // rt_sigaction
        dispatch(14, 1), ALLOW,  // rt_sigprocmask
        dispatch(15, 1), ALLOW,  // rt_sigreturn
        dispatch(28, 1), ALLOW,  // madvise
        dispatch(35, 1), ALLOW,  // nanosleep
        dispatch(60, 1), ALLOW,  // exit
        dispatch(131, 1), ALLOW, // sigaltstack
        dispatch(202, 1), ALLOW, // futex
        dispatch(231, 1), ALLOW, // exit_group
        dispatch(273, 1), ALLOW, // set_robust_list
        dispatch(318, 1), ALLOW, // getrandom
        dispatch(334, 1), ALLOW, // rseq
        DENY,
    ];
    consume(&instructions)
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;

    const NATIVE: u32 = 0xc000_003e;
    const REFUSE: u32 = 0x0005_0026;
    const OK: u32 = 0x7fff_0000;

    fn verdict(arch: u32, number: u32, arg0: u64, protection: u64, flags: u64) -> u32 {
        program(1234, |code| {
            let mut a = 0;
            let mut pc = 0;
            while let Some(&ins) = code.get(pc) {
                pc += 1;
                let k = ins.k;
                match ins.code {
                    6 => return k,
                    0x20 => {
                        a = match k {
                            0 => number,
                            4 => arch,
                            16 => arg0 as u32,
                            20 => (arg0 >> 32) as u32,
                            32 => protection as u32,
                            36 => (protection >> 32) as u32,
                            40 => flags as u32,
                            44 => (flags >> 32) as u32,
                            _ => panic!("unexpected load {k}"),
                        }
                    }
                    0x54 => a &= k,
                    0x15 | 0x45 => {
                        let jump = if ins.code == 0x15 { a == k } else { a & k != 0 };
                        pc += usize::from(if jump { ins.yes } else { ins.no });
                    }
                    _ => panic!("unexpected instruction"),
                }
            }
            panic!("fell off program")
        })
    }

    #[test]
    fn closed_allowlist() {
        assert_eq!(verdict(0x4000_0003, 0, 0, 0, 0), 0x8000_0000);
        assert_eq!(verdict(NATIVE, 0x4000_0001, 1, 0, 0), 0x8000_0000);
        assert_eq!(verdict(NATIVE, u32::MAX, 0, 0, 0), REFUSE);
        for nr in 0..1024 {
            let first = match nr {
                1 => 1,
                56 => 0x003d0f00,
                234 => 1234,
                _ => 0,
            };
            let expected = match nr {
                0
                | 1
                | 9..=15
                | 28
                | 35
                | 56
                | 60
                | 131
                | 202
                | 228
                | 230
                | 231
                | 234
                | 273
                | 318
                | 334 => OK,
                _ => REFUSE,
            };
            assert_eq!(
                verdict(NATIVE, nr, first, 3, 0x22),
                expected,
                "syscall {nr}"
            );
        }
    }

    #[test]
    fn site_workers_cannot_open_receive_map_or_control_render_files() {
        for nr in [2, 16, 47, 257, 299, 438, 437] {
            assert_eq!(verdict(NATIVE, nr, 3, 0, 0), REFUSE);
        }
        assert_eq!(verdict(NATIVE, 9, 0, 3, 1), REFUSE);
    }

    #[test]
    fn closed_arguments() {
        for nr in [0, 1, 228, 230, 234] {
            for first in [0, 1, 2, 1234, 1235, u32::MAX] {
                let accept = match nr {
                    0 => first == 0,
                    1 => first == 1,
                    234 => first == 1234,
                    _ => first <= 1,
                };
                assert_eq!(verdict(NATIVE, nr, u64::from(first), 0, 0) == OK, accept);
            }
        }
        for bit in 0..64 {
            assert_eq!(verdict(NATIVE, 56, 0x003d0f00 ^ (1 << bit), 0, 0), REFUSE);
        }
        for nr in [9, 10] {
            assert_eq!(verdict(NATIVE, nr, 0, 1 << 32, 0x22), REFUSE);
        }
        assert_eq!(verdict(NATIVE, 9, 0, 3, 0x1_0000_0022), REFUSE);
        for prot in 0..8 {
            assert_eq!(verdict(NATIVE, 10, 0, prot, 0) == OK, prot & 4 == 0);
            for flags in [0, 1, 2, 32, 33, 34, 35, 0x2a, 0x20022, 0x4000_0000] {
                assert_eq!(
                    verdict(NATIVE, 9, 0, prot, flags) == OK,
                    prot & 4 == 0 && flags & 0x2f == 0x22
                );
            }
        }
    }
}
