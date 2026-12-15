#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;

const PROGRAM: u64 = 0x1234_5678_9a00;
const SURFACE: Target = Target {
    base: 0x4567_89ab_c000,
    bytes: 900,
    pitch: 320,
    width: 65,
    height: 3,
};
const CHIPS: &[Chip] = &[Chip::Gfx1103, Chip::Gfx1151];

#[test]
fn gc_revision_is_not_the_compiler_target_number() {
    assert_eq!(Chip::from_gc(11, 0, 1), Some(Chip::Gfx1103));
    assert_eq!(Chip::from_gc(11, 5, 1), Some(Chip::Gfx1151));
    for (major, minor, revision) in [
        (11, 0, 3),
        (11, 0, 4),
        (11, 5, 0),
        (11, 5, 2),
        (10, 0, 1),
        (12, 5, 1),
    ] {
        assert_eq!(Chip::from_gc(major, minor, revision), None);
    }
}

#[test]
fn fill_words_match_both_assembly_targets_and_packet_layout() {
    for chip in CHIPS {
        let fill = chip.fill(PROGRAM, SURFACE, [0x9a, 0xbc, 0xde]).unwrap();
        // LLVM 23 AMDGPU assembler, wave32, for gfx1103 and gfx1151.
        assert_eq!(
            fill.program,
            &[
                0x96060306, // s_mul_i32 s6, s6, s3
                0xd6460000, 0x04010a05, // v_lshl_add_u32 v0, s5, 5, v0
                0x7d980004, // v_cmpx_gt_u32_e32 s4, v0
                0xd6460000, 0x00190500, // v_lshl_add_u32 v0, v0, 2, s6
                0x7e020202, // v_mov_b32_e32 v1, s2
                0xdc6a0000, 0x00000100, // global_store_b32 v0, v1, s[0:1]
                0xbc7c0000, // s_waitcnt_vscnt null, 0
                0xbfb00000, // s_endpgm
            ]
        );
        // Hand-derived from the PM4 packet and SH register definitions.
        assert_eq!(
            fill.commands.as_slice(),
            &[
                0xc0027602, 0x20c, 0x3456789a, 0x12, // code
                0xc0027602, 0x212, 0x60000000, 0x18a, // resources 1 and 2
                0xc0017602, 0x228, 0, // resource 3
                0xc0037602, 0x207, 32, 1, 1, // threads
                0xc0057602, 0x240, 0x89abc000, 0x4567, 0x009abcde, 320, 65, // user data
                0xc0031502, 3, 3, 1, 0x8005, // dispatch
            ]
        );
    }
}

#[test]
fn highest_program_slot_preserves_both_address_fields() {
    let fill = Chip::Gfx1151
        .fill((1 << 47) - 256, SURFACE, [0; 3])
        .unwrap();
    assert_eq!(fill.commands[2..4], [u32::MAX, 0x7f]);
}

#[test]
fn dispatched_lanes_cover_only_the_pixels_once() {
    for width in [1, 31, 32, 33, 63, 64, 65] {
        let target = Target { width, ..SURFACE };
        let cmd = Chip::Gfx1103
            .fill(PROGRAM, target, [255; 3])
            .unwrap()
            .commands;
        let mut hits = [0u32; 240];
        // Model the shader's active lanes with the emitted user data and grid.
        for y in 0..cmd[25] {
            for group in 0..cmd[24] {
                for lane in 0..cmd[13] {
                    let x = group * 32 + lane;
                    if cmd[22] > x {
                        let offset = y * cmd[21] + 4 * x;
                        hits[offset as usize / 4] += 1;
                    }
                }
            }
        }
        for (i, hit) in hits.into_iter().enumerate() {
            assert_eq!(hit, u32::from(i % 80 < usize::from(width)));
        }
    }
}

#[test]
fn invalid_spans_never_encode() {
    let check = |program, t| Chip::Gfx1151.fill(program, t, [0; 3]).err();
    for t in [
        Target {
            width: 0,
            ..SURFACE
        },
        Target {
            height: 0,
            ..SURFACE
        },
        Target {
            pitch: 256,
            ..SURFACE
        },
        Target {
            pitch: 321,
            ..SURFACE
        },
    ] {
        assert_eq!(check(PROGRAM, t), Some(Error::Geometry));
    }
    assert_eq!(
        check(
            PROGRAM,
            Target {
                bytes: 899,
                ..SURFACE
            }
        ),
        Some(Error::Length)
    );
    for base in [0, 3, (1 << 47) - 896, u64::MAX - 3] {
        assert_eq!(
            check(PROGRAM, Target { base, ..SURFACE }),
            Some(Error::Address)
        );
    }
    for va in [0, PROGRAM + 4, 1 << 47, u64::MAX - 255] {
        assert_eq!(check(va, SURFACE), Some(Error::Address));
    }
    for base in [PROGRAM - 896, PROGRAM, PROGRAM + 252] {
        assert_eq!(
            check(PROGRAM, Target { base, ..SURFACE }),
            Some(Error::Overlap)
        );
    }
    for base in [PROGRAM - 900, PROGRAM + 256, (1 << 47) - 900] {
        assert_eq!(check(PROGRAM, Target { base, ..SURFACE }), None);
    }
}

#[test]
fn last_byte_must_fit_the_vector_offset() {
    let limit = Target {
        width: 1,
        height: 2,
        pitch: u32::MAX - 3,
        bytes: 1 << 32,
        ..SURFACE
    };
    assert!(Chip::Gfx1103.fill(PROGRAM, limit, [0; 3]).is_ok());
    for target in [Target { width: 2, ..limit }, Target { height: 3, ..limit }] {
        assert_eq!(
            Chip::Gfx1103.fill(PROGRAM, target, [0; 3]).err(),
            Some(Error::Offset)
        );
    }
}
