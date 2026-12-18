//! The helper's seccomp allow-list. The helper shares the compositor's
//! account, so this filter is its isolation (applications/hardware-rendering.md,
//! "CPU composition of GPU buffers"): no network, no filesystem, only
//! inherited, pre-opened and received descriptors. Anything else kills the process.

use crate::sys::SockFilter;

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JEQ_K: u16 = 0x15;
const BPF_JGE_K: u16 = 0x35;
const BPF_AND_K: u16 = 0x54;
const BPF_RET_K: u16 = 0x06;

const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// `struct seccomp_data` offsets: the number, the architecture, both words of
/// the first two arguments and the low word of the third.
const NR: u32 = 0;
const ARCH: u32 = 4;
const ARG0_LOW: u32 = 16;
const ARG0_HIGH: u32 = 20;
const ARG1_LOW: u32 = 24;
const ARG1_HIGH: u32 = 28;
const ARG2_LOW: u32 = 32;

pub(crate) const SYS_IOCTL: u32 = 16;
pub(crate) const SYS_MMAP: u32 = 9;
const PROT_EXEC: u32 = 4;

/// The CPU path's only ioctl.
pub(crate) const DMA_BUF_IOCTL_SYNC: u32 = 0x4008_6200;

/// `fcntl`'s one command: std's debug build asks it of a descriptor it
/// closes; it reads the descriptor's own flags and changes nothing.
pub(crate) const SYS_FCNTL: u32 = 72;
const F_GETFD: u32 = 1;

/// What the helper's loop and std's runtime under it issue, beside
/// `ioctl`, `mmap` and `fcntl`, which are checked by argument: the reply,
/// closing what it was handed, measuring with `lseek`, writing the
/// destination, unmapping, the allocator's calls (glibc's `malloc` may
/// grow, move or trim with `brk`, `mremap` and `madvise`), the signal
/// machinery std's `SIGBUS` handler and alternate stack use, and exit.
pub(crate) const ALLOWED: &[u32] = &[
    1,   // write
    3,   // close
    8,   // lseek
    11,  // munmap
    12,  // brk
    13,  // rt_sigaction
    14,  // rt_sigprocmask
    15,  // rt_sigreturn
    18,  // pwrite64
    25,  // mremap
    28,  // madvise
    47,  // recvmsg
    131, // sigaltstack
    231, // exit_group
];

// Fence polling uses Instant and short sleeps in GPU helpers only.
const CLOCKS: &[u32] = &[35, 228, 230];
pub(crate) const MAX_INSTRUCTIONS: usize = 64;

fn statement(code: u16, k: u32) -> SockFilter {
    SockFilter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u16, k: u32, jt: usize, jf: usize) -> Option<SockFilter> {
    Some(SockFilter {
        code,
        jt: u8::try_from(jt).ok()?,
        jf: u8::try_from(jf).ok()?,
        k,
    })
}

/// The program, written into `out`; answers how many instructions it is,
/// or `None` if it would not fit (which a test rules out).
///
/// ```text
///         ld arch;  jeq X86_64 ? next : KILL
///         ld nr;    jge X32 ? KILL : next
///         jeq ioctl ? IOCTL : next;  jeq fcntl ? FCNTL : next
///         jeq mmap ? MMAP : next
///         jeq <allowed> ? ALLOW : next   (each)
///         ret KILL
/// IOCTL:  ld arg1 high; jeq 0 ? next : KILL
///         ld arg1 low;  jeq SYNC ? ALLOW : GPU or KILL
/// GPU:    check exact request and both words of the render fd
/// FCNTL:  ld arg1 low;  jeq F_GETFD ? next : KILL
///         ld arg1 high; jeq 0 ? ALLOW : KILL
/// MMAP:   ld arg2 low;  and PROT_EXEC;  jeq 0 ? ALLOW : KILL
/// ALLOW:  ret ALLOW
/// KILL:   ret KILL_PROCESS
/// ```
pub(crate) fn program(
    out: &mut [SockFilter; MAX_INSTRUCTIONS],
    render: Option<u32>,
) -> Option<usize> {
    // Positions, by index.
    let first_allowed = 7;
    let clocks = if render.is_some() { CLOCKS } else { &[] };
    let requests = if render.is_some() {
        td_gpu_linux::SNAPSHOT_IOCTLS
    } else {
        &[]
    };
    let default_kill = first_allowed + ALLOWED.len() + clocks.len();
    let ioctl = default_kill + 1;
    let gpu = ioctl + 4;
    let check_fd = gpu + requests.len() + 1;
    let fcntl = if render.is_some() { check_fd + 4 } else { gpu };
    let mmap = fcntl + 4;
    let allow = mmap + 3;
    let kill = allow + 1;
    let length = kill + 1;
    // A jump's offsets count from the instruction after it.
    let to = |from: usize, target: usize| target.checked_sub(from + 1);
    let mut program = [statement(BPF_RET_K, SECCOMP_RET_KILL_PROCESS); MAX_INSTRUCTIONS];
    let mut set = |at: usize, instruction: Option<SockFilter>| -> Option<()> {
        *program.get_mut(at)? = instruction?;
        Some(())
    };
    set(0, Some(statement(BPF_LD_W_ABS, ARCH)))?;
    set(1, jump(BPF_JEQ_K, AUDIT_ARCH_X86_64, 0, to(1, kill)?))?;
    set(2, Some(statement(BPF_LD_W_ABS, NR)))?;
    set(3, jump(BPF_JGE_K, X32_SYSCALL_BIT, to(3, kill)?, 0))?;
    set(4, jump(BPF_JEQ_K, SYS_IOCTL, to(4, ioctl)?, 0))?;
    set(5, jump(BPF_JEQ_K, SYS_FCNTL, to(5, fcntl)?, 0))?;
    set(6, jump(BPF_JEQ_K, SYS_MMAP, to(6, mmap)?, 0))?;
    for (index, nr) in ALLOWED.iter().chain(clocks).enumerate() {
        let at = first_allowed + index;
        set(at, jump(BPF_JEQ_K, *nr, to(at, allow)?, 0))?;
    }
    set(
        default_kill,
        Some(statement(BPF_RET_K, SECCOMP_RET_KILL_PROCESS)),
    )?;
    set(ioctl, Some(statement(BPF_LD_W_ABS, ARG1_HIGH)))?;
    set(ioctl + 1, jump(BPF_JEQ_K, 0, 0, to(ioctl + 1, kill)?))?;
    set(ioctl + 2, Some(statement(BPF_LD_W_ABS, ARG1_LOW)))?;
    let miss = if render.is_some() { gpu } else { kill };
    set(
        ioctl + 3,
        jump(
            BPF_JEQ_K,
            DMA_BUF_IOCTL_SYNC,
            to(ioctl + 3, allow)?,
            to(ioctl + 3, miss)?,
        ),
    )?;
    for (i, op) in requests.iter().enumerate() {
        let at = gpu + i;
        set(at, jump(BPF_JEQ_K, *op, to(at, check_fd)?, 0))?;
    }
    // The instruction before check_fd stays KILL for an unknown request.
    let checks = [(fcntl, F_GETFD, ARG1_LOW, ARG1_HIGH)];
    let fd = render.map(|number| (check_fd, number, ARG0_LOW, ARG0_HIGH));
    for (start, value, low, high) in checks.into_iter().chain(fd) {
        set(start, Some(statement(BPF_LD_W_ABS, low)))?;
        set(start + 1, jump(BPF_JEQ_K, value, 0, to(start + 1, kill)?))?;
        set(start + 2, Some(statement(BPF_LD_W_ABS, high)))?;
        set(
            start + 3,
            jump(BPF_JEQ_K, 0, to(start + 3, allow)?, to(start + 3, kill)?),
        )?;
    }
    set(mmap, Some(statement(BPF_LD_W_ABS, ARG2_LOW)))?;
    set(mmap + 1, Some(statement(BPF_AND_K, PROT_EXEC)))?;
    set(
        mmap + 2,
        jump(BPF_JEQ_K, 0, to(mmap + 2, allow)?, to(mmap + 2, kill)?),
    )?;
    set(allow, Some(statement(BPF_RET_K, SECCOMP_RET_ALLOW)))?;
    set(kill, Some(statement(BPF_RET_K, SECCOMP_RET_KILL_PROCESS)))?;
    *out = program;
    (length <= MAX_INSTRUCTIONS).then_some(length)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]
    use super::*;

    /// A small interpreter for the program's own instructions, so the test
    /// asks what it decides rather than how it is spelled.
    fn decide(program: &[SockFilter], data: &[u32; 16]) -> u32 {
        let mut accumulator = 0u32;
        let mut at = 0usize;
        loop {
            let instruction = program[at];
            match instruction.code {
                BPF_LD_W_ABS => accumulator = data[instruction.k as usize / 4],
                BPF_AND_K => accumulator &= instruction.k,
                BPF_RET_K => return instruction.k,
                BPF_JEQ_K | BPF_JGE_K => {
                    let taken = if instruction.code == BPF_JEQ_K {
                        accumulator == instruction.k
                    } else {
                        accumulator >= instruction.k
                    };
                    let offset = if taken {
                        instruction.jt
                    } else {
                        instruction.jf
                    };
                    at += usize::from(offset);
                }
                other => panic!("unexpected opcode {other:#x}"),
            }
            at += 1;
        }
    }

    fn call(nr: u32, args: [u64; 6]) -> [u32; 16] {
        let mut data = [0u32; 16];
        data[0] = nr;
        data[1] = AUDIT_ARCH_X86_64;
        for (index, arg) in args.iter().enumerate() {
            data[4 + 2 * index] = *arg as u32;
            data[5 + 2 * index] = (*arg >> 32) as u32;
        }
        data
    }

    #[test]
    fn gpu_requests_are_scoped_to_the_preopened_render_file() {
        let mut out = [statement(0, 0); MAX_INSTRUCTIONS];
        let allowed = &[
            0x40086409, 0xc00c642e, 0xc0206440, 0xc0086441, 0xc0106442, 0xc0186444, 0x40406448,
            0xc0206449,
        ];
        assert_eq!(td_gpu_linux::SNAPSHOT_IOCTLS, allowed);
        for render in [None, Some(7)] {
            let len = program(&mut out, render).unwrap();
            let code = &out[..len];
            for nr in 0..=500 {
                let ok = ALLOWED.contains(&nr)
                    || nr == SYS_MMAP
                    || (render.is_some() && [35, 228, 230].contains(&nr));
                assert_eq!(
                    decide(code, &call(nr, [0; 6])) == SECCOMP_RET_ALLOW,
                    ok,
                    "{nr}"
                );
            }
            for &op in allowed {
                for fd in [0u64, 6, 7, 8, 7 | 1 << 32] {
                    for request in [
                        u64::from(op),
                        u64::from(op) | 1 << 32,
                        0xc00c642d,
                        0xc0406400,
                        0x40206445,
                    ] {
                        let ok = render.is_some() && fd == 7 && request == u64::from(op);
                        assert_eq!(
                            decide(code, &call(SYS_IOCTL, [fd, request, 0, 0, 0, 0]))
                                == SECCOMP_RET_ALLOW,
                            ok
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_filter_admits_its_roster_and_kills_everything_else() {
        let mut out = [statement(0, 0); MAX_INSTRUCTIONS];
        let length = program(&mut out, None).unwrap();
        let program = &out[..length];
        // Every number, bare: exactly the roster, and mmap without
        // protection bits, are admitted.
        for nr in 0..=500u32 {
            let expected = if ALLOWED.contains(&nr) || nr == SYS_MMAP {
                SECCOMP_RET_ALLOW
            } else {
                SECCOMP_RET_KILL_PROCESS
            };
            assert_eq!(decide(program, &call(nr, [0; 6])), expected, "{nr}");
        }
        assert_eq!(
            decide(program, &call(SYS_FCNTL, [3, 1, 0, 0, 0, 0])),
            SECCOMP_RET_ALLOW
        );
        for command in [2u64, 4, 1 << 32 | 1] {
            assert_eq!(
                decide(program, &call(SYS_FCNTL, [3, command, 0, 0, 0, 0])),
                SECCOMP_RET_KILL_PROCESS,
                "fcntl {command:#x}"
            );
        }
        assert_eq!(
            decide(program, &call(SYS_MMAP, [0, 4096, 4, 1, 3, 0])),
            SECCOMP_RET_KILL_PROCESS
        );
        let sync = u64::from(DMA_BUF_IOCTL_SYNC);
        assert_eq!(
            decide(program, &call(SYS_IOCTL, [3, sync, 0, 0, 0, 0])),
            SECCOMP_RET_ALLOW
        );
        for request in [0x5401u64, sync | 1 << 32, 0x4008_6201] {
            assert_eq!(
                decide(program, &call(SYS_IOCTL, [3, request, 0, 0, 0, 0])),
                SECCOMP_RET_KILL_PROCESS,
                "ioctl {request:#x}"
            );
        }
        assert_eq!(
            decide(program, &call(SYS_MMAP, [0, 4096, 1, 1, 3, 0])),
            SECCOMP_RET_ALLOW
        );
        assert_eq!(
            decide(program, &call(SYS_MMAP, [0, 4096, 5, 1, 3, 0])),
            SECCOMP_RET_KILL_PROCESS
        );
        // Another architecture, and the x32 numbering.
        let mut foreign = call(0, [0; 6]);
        foreign[1] = 0x4000_0003;
        assert_eq!(decide(program, &foreign), SECCOMP_RET_KILL_PROCESS);
        assert_eq!(
            decide(program, &call(X32_SYSCALL_BIT, [0; 6])),
            SECCOMP_RET_KILL_PROCESS
        );
    }
}
