#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;

#[cfg(test)]
mod confinement {
    #[test]
    fn encoder_remains_closed_and_safe() {
        extern crate std;
        let sources = [
            ("lib.rs", include_str!("lib.rs")),
            ("wave32.rs", include_str!("wave32.rs")),
            ("scene.rs", include_str!("scene.rs")),
            ("frames.rs", include_str!("frames.rs")),
            ("batch.rs", include_str!("batch.rs")),
            ("client.rs", include_str!("client.rs")),
        ];
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for file in std::fs::read_dir(directory).unwrap() {
            let file = file.unwrap();
            assert!(file.file_type().unwrap().is_file());
            let name = file.file_name();
            assert!(name == "tests.rs" || sources.iter().any(|(path, _)| name == *path));
        }
        for (path, file) in sources {
            let code: std::string::String = file
                .lines()
                .map(|s| s.split_once("//").map_or(s, |(code, _)| code))
                .flat_map(str::chars)
                .filter(|c| !c.is_whitespace())
                .collect();
            if path == "lib.rs" {
                assert!(code.contains("#![forbid(unsafe_code)]"));
            }
            assert_eq!(
                code.matches("unsafe").count(),
                usize::from(path == "lib.rs")
            );
            for forbidden in ["include!", "#[path", "/*", "cfg_attr"] {
                assert!(!code.contains(forbidden), "{forbidden}");
            }
        }
    }
}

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

#[test]
fn mixed_text_matches_wave32_assembly() {
    // LLVM 23 AMDGPU assembler for gfx1103 and gfx1151.
    let text: &[u32] = &[
        0x96090408, // s_mul_i32 s9, s8, s4
        0x96080508, // s_mul_i32 s8, s8, s5
        0xd6460000, 0x04010a07, // v_lshl_add_u32 v0, s7, 5, v0
        0x7d980006, // v_cmpx_gt_u32_e32 s6, v0
        0xd6460001, 0x00210500, // v_lshl_add_u32 v1, v0, 2, s8
        0xd6460000, 0x00250500, // v_lshl_add_u32 v0, v0, 2, s9
        0x4a0202ff, 0x00004000, // v_add_nc_u32_e32 v1, 16384, v1
        0xdc520000, 0x01020001, // global_load_b32 v1, v1, s[2:3]
        0xbf8903f7, // s_waitcnt vmcnt(0)
        0x360402ff, 0x00000fff, // v_and_b32_e32 v2, 4095, v1
        0xd6460002, 0x02010502, // v_lshl_add_u32 v2, v2, 2, 0
        0xdc520000, 0x04020002, // global_load_b32 v4, v2, s[2:3]
        0xbf8903f7, // s_waitcnt vmcnt(0)
        0x3206029f, // v_lshrrev_b32_e32 v3, 31, v1
        0x16020303, // v_mul_u32_u24_e32 v1, v3, v1
        0x4c060681, // v_sub_nc_u32_e32 v3, 1, v3
        0x16080903, // v_mul_u32_u24_e32 v4, v3, v4
        0x4a080901, // v_add_nc_u32_e32 v4, v1, v4
        0xdc6a0000, 0x00000400, // global_store_b32 v0, v4, s[0:1]
        0xbc7c0000, // s_waitcnt_vscnt null, 0
        0xbfb00000, // s_endpgm
    ];
    assert_eq!(crate::wave32::TEXT, text);
}

#[test]
fn transfers_match_wave32_assembly_and_separate_pitches() {
    // LLVM 23 assembler on gfx1103 and gfx1151.
    let copy: &[u32] = &[
        0x96090408, // s_mul_i32 s9, s8, s4
        0x96080508, // s_mul_i32 s8, s8, s5
        0xd6460000, 0x04010a07, // v_lshl_add_u32 v0, s7, 5, v0
        0x7d980006, // v_cmpx_gt_u32_e32 s6, v0
        0xd6460001, 0x00210500, // v_lshl_add_u32 v1, v0, 2, s8
        0xd6460000, 0x00250500, // v_lshl_add_u32 v0, v0, 2, s9
        0xdc520000, 0x01020001, // global_load_b32 v1, v1, s[2:3]
        0xbf8903f7, // s_waitcnt vmcnt(0)
        0x360802ff, 0x00ffffff, // v_and_b32_e32 v4, 0x00ffffff, v1
        0xdc6a0000, 0x00000400, // global_store_b32 v0, v4, s[0:1]
        0xbc7c0000, // s_waitcnt_vscnt null, 0
        0xbfb00000, // s_endpgm
    ];
    let over: &[u32] = &[
        0x96090408, // s_mul_i32 s9, s8, s4
        0x96080508, // s_mul_i32 s8, s8, s5
        0xd6460000, 0x04010a07, // v_lshl_add_u32 v0, s7, 5, v0
        0x7d980006, // v_cmpx_gt_u32_e32 s6, v0
        0xd6460001, 0x00210500, // v_lshl_add_u32 v1, v0, 2, s8
        0xd6460000, 0x00250500, // v_lshl_add_u32 v0, v0, 2, s9
        0xdc520000, 0x01020001, // global_load_b32 v1, v1, s[2:3]
        0xdc520000, 0x02000000, // global_load_b32 v2, v0, s[0:1]
        0xbf8903f7, // s_waitcnt vmcnt(0)
        0x32060298, // v_lshrrev_b32_e32 v3, 24, v1
        0x4c0606ff, 0x000000ff, // v_sub_nc_u32_e32 v3, 255, v3
        0x7e080280, // v_mov_b32_e32 v4, 0
        0xd6100005, 0x02212102, // v_bfe_u32 v5, v2, 16, 8
        0x160a0b03, // v_mul_u32_u24_e32 v5, v3, v5
        0x160a0aff, 0x00008081, // v_mul_u32_u24_e32 v5, 0x8081, v5
        0x320a0a97, // v_lshrrev_b32_e32 v5, 23, v5
        0xd6100006, 0x02212101, // v_bfe_u32 v6, v1, 16, 8
        0x4a0a0b06, // v_add_nc_u32_e32 v5, v6, v5
        0x260a0aff, 0x000000ff, // v_min_u32_e32 v5, 255, v5
        0xd6460004, 0x04151104, // v_lshl_add_u32 v4, v4, 8, v5
        0xd6100005, 0x02211102, // v_bfe_u32 v5, v2, 8, 8
        0x160a0b03, // v_mul_u32_u24_e32 v5, v3, v5
        0x160a0aff, 0x00008081, // v_mul_u32_u24_e32 v5, 0x8081, v5
        0x320a0a97, // v_lshrrev_b32_e32 v5, 23, v5
        0xd6100006, 0x02211101, // v_bfe_u32 v6, v1, 8, 8
        0x4a0a0b06, // v_add_nc_u32_e32 v5, v6, v5
        0x260a0aff, 0x000000ff, // v_min_u32_e32 v5, 255, v5
        0xd6460004, 0x04151104, // v_lshl_add_u32 v4, v4, 8, v5
        0xd6100005, 0x02210102, // v_bfe_u32 v5, v2, 0, 8
        0x160a0b03, // v_mul_u32_u24_e32 v5, v3, v5
        0x160a0aff, 0x00008081, // v_mul_u32_u24_e32 v5, 0x8081, v5
        0x320a0a97, // v_lshrrev_b32_e32 v5, 23, v5
        0xd6100006, 0x02210101, // v_bfe_u32 v6, v1, 0, 8
        0x4a0a0b06, // v_add_nc_u32_e32 v5, v6, v5
        0x260a0aff, 0x000000ff, // v_min_u32_e32 v5, 255, v5
        0xd6460004, 0x04151104, // v_lshl_add_u32 v4, v4, 8, v5
        0xdc6a0000, 0x00000400, // global_store_b32 v0, v4, s[0:1]
        0xbc7c0000, // s_waitcnt_vscnt null, 0
        0xbfb00000, // s_endpgm
    ];
    let source = Target {
        base: 0x2233_4455_6678,
        pitch: 268,
        ..SURFACE
    };
    for chip in CHIPS {
        let snapshot = chip.snapshot(PROGRAM, source, SURFACE).unwrap();
        assert_eq!(&snapshot.program[..12], &copy[..12]);
        assert_eq!(snapshot.program[12], 0x7e080301); // v_mov_b32_e32 v4, v1
        assert_eq!(&snapshot.program[13..], &copy[14..]);
        for (mode, expected) in [(Blit::Copy, copy), (Blit::Over, over)] {
            let job = chip.blit(PROGRAM, source, SURFACE, mode).unwrap();
            assert_eq!(snapshot.commands, job.commands);
            assert_eq!(job.program, expected);
            assert!(job.program.len() <= 64);
            assert_eq!(
                job.commands.as_slice(),
                &[
                    0xc0027602, 0x20c, 0x3456789a, 0x12, 0xc0027602, 0x212, 0x60000000, 0x18e,
                    0xc0017602, 0x228, 0, 0xc0037602, 0x207, 32, 1, 1, 0xc0077602, 0x240,
                    0x89abc000, 0x4567, 0x44556678, 0x2233, 320, 268, 65, 0xc0031502, 3, 3, 1,
                    0x8005
                ]
            );
        }
    }
}

#[test]
fn blit_checks_both_rectangles_and_every_pair_of_ranges() {
    for mode in [Blit::Copy, Blit::Over] {
        for base in [SURFACE.base - 900, SURFACE.base + 900] {
            let other = Target { base, ..SURFACE };
            assert!(Chip::Gfx1151.blit(PROGRAM, other, SURFACE, mode).is_ok());
        }
        for (other, error) in [
            (
                Target {
                    width: 64,
                    ..SURFACE
                },
                Error::Geometry,
            ),
            (
                Target {
                    height: 2,
                    ..SURFACE
                },
                Error::Geometry,
            ),
            (
                Target {
                    base: SURFACE.base + 896,
                    ..SURFACE
                },
                Error::Overlap,
            ),
            (
                Target {
                    base: PROGRAM + 252,
                    ..SURFACE
                },
                Error::Overlap,
            ),
            (
                Target {
                    bytes: 899,
                    ..SURFACE
                },
                Error::Length,
            ),
            (
                Target {
                    pitch: u32::MAX - 3,
                    ..SURFACE
                },
                Error::Offset,
            ),
        ] {
            for (src, dst) in [(other, SURFACE), (SURFACE, other)] {
                assert_eq!(
                    Chip::Gfx1151.blit(PROGRAM, src, dst, mode).err(),
                    Some(error)
                );
            }
        }
    }
}

#[test]
fn blend_reciprocal_matches_integer_division() {
    for dst in 0..=255u32 {
        for alpha in 0..=255 {
            let product = dst * (255 - alpha);
            assert_eq!((product * 0x8081) >> 23, product / 255);
        }
    }
}

mod scene_plan {
    use super::*;
    use crate::scene::{Layer, PlanError, Rect, Scene, Step};

    const DAMAGE: Rect = Rect {
        x: 1,
        y: 1,
        width: 64,
        height: 2,
    };
    const SOURCE: Target = Target {
        base: 0x2_0000_0000,
        pitch: 288,
        ..SURFACE
    };
    const LOWER: Layer = Layer {
        source: SOURCE,
        x: -2,
        y: -1,
        mode: Blit::Copy,
    };
    const TOP: Layer = Layer {
        x: 63,
        y: 2,
        mode: Blit::Over,
        ..LOWER
    };
    const SCENE: Scene = Scene {
        chip: Chip::Gfx1103,
        programs: PROGRAM,
        output: SURFACE,
        background: [1, 2, 3],
    };

    #[test]
    fn both_origins_follow_clipping_without_changing_the_stride() {
        for &chip in CHIPS {
            let scene = Scene { chip, ..SCENE };
            let mut storage = [const { Step::Unused }; 3];
            let steps = scene.plan(DAMAGE, &[LOWER, TOP], &mut storage).unwrap();
            assert_eq!(steps.len(), 3);
            assert!(matches!(&steps[0],Step::Fill(job)
                if job.commands[18]==SURFACE.base as u32+324
                && job.commands[20..23]==[0x010203,320,64] && job.commands[25]==2));
            assert!(matches!(&steps[1],Step::Copy(job)
                if job.commands[2]==(PROGRAM>>8)as u32+1
                && job.commands[18..25]==[SURFACE.base as u32+324,0x4567,588,2,320,288,62]
                && job.commands[26..28]==[2,1]));
            assert!(matches!(&steps[2],Step::Over(job)
                if job.commands[2]==(PROGRAM>>8)as u32+2
                && job.commands[18..25]==[SURFACE.base as u32+892,0x4567,0,2,320,288,2]
                && job.commands[26..28]==[1,1]));
        }
    }

    #[test]
    fn opaque_coverage_elides_the_clear_and_hidden_layers_only() {
        let cover = Layer {
            x: 0,
            y: 0,
            ..LOWER
        };
        let lower_cover = Layer {
            x: 1,
            y: 1,
            ..cover
        };
        let mut storage = [const { Step::Unused }; 3];
        SCENE.plan(DAMAGE, &[LOWER, TOP], &mut storage).unwrap();
        let steps = SCENE
            .plan(DAMAGE, &[LOWER, lower_cover, cover, TOP], &mut storage)
            .unwrap();
        assert!(matches!(steps, [Step::Copy(job), Step::Over(_)]
            if job.commands[20..25] == [292, 2, 320, 288, 64]
            && job.commands[26..28] == [2, 2]));
        let translucent = Layer {
            mode: Blit::Over,
            ..cover
        };
        assert_eq!(
            SCENE
                .plan(DAMAGE, &[LOWER, translucent], &mut storage[..2])
                .unwrap_err(),
            PlanError::Capacity
        );
        assert!(matches!(
            SCENE.plan(DAMAGE, &[translucent], &mut storage).unwrap(),
            [Step::Fill(_), Step::Over(_)]
        ));
    }

    #[test]
    fn empty_and_offscreen_regions_do_not_displace_visible_work() {
        assert_eq!(
            SCENE.plan(DAMAGE, &[], &mut []).unwrap_err(),
            PlanError::Capacity
        );
        for damage in [
            Rect { width: 0, ..DAMAGE },
            Rect {
                x: i32::MAX,
                ..DAMAGE
            },
            Rect {
                y: i32::MIN,
                ..DAMAGE
            },
            Rect { x: 65, ..DAMAGE },
        ] {
            assert!(SCENE.plan(damage, &[LOWER], &mut []).unwrap().is_empty());
        }
        let mut storage = [Step::Unused];
        let edge = Rect {
            x: 64,
            y: 2,
            ..DAMAGE
        };
        let cover = Layer {
            x: 0,
            y: 0,
            ..LOWER
        };
        assert!(
            matches!(SCENE.plan(edge,&[cover],&mut storage).unwrap(),[Step::Copy(job)]
            if job.commands[20..25]==[832,2,320,288,1] && job.commands[26..28]==[1,1])
        );
        let layers = [Layer { x: i32::MAX, ..TOP }, Layer { y: i32::MIN, ..TOP }];
        let damage = Rect {
            x: -5,
            y: -4,
            width: 6,
            height: 5,
        };
        assert!(
            matches!(SCENE.plan(damage,&layers,&mut storage).unwrap(),[Step::Fill(job)]
            if job.commands[18]==SURFACE.base as u32 && job.commands[22]==1 && job.commands[25]==1)
        );
    }

    #[test]
    fn planning_rejects_aliases_even_outside_the_clipped_views() {
        for base in [SURFACE.base - 896, PROGRAM + 256, PROGRAM + 764] {
            let bad = Layer {
                source: Target { base, ..SOURCE },
                ..LOWER
            };
            let mut storage = [const { Step::Unused }; 3];
            assert_eq!(
                SCENE.plan(DAMAGE, &[LOWER, bad], &mut storage).unwrap_err(),
                PlanError::Invalid(Error::Overlap)
            );
            assert!(storage.iter().all(|slot| matches!(slot, Step::Unused)));
        }
        let scene = Scene {
            programs: SURFACE.base - 512,
            ..SCENE
        };
        assert_eq!(
            scene.plan(DAMAGE, &[], &mut [Step::Unused]).unwrap_err(),
            PlanError::Invalid(Error::Overlap)
        );
        let scene = Scene {
            programs: (1 << 47) - 512,
            ..SCENE
        };
        assert_eq!(
            scene.plan(DAMAGE, &[], &mut [Step::Unused]).unwrap_err(),
            PlanError::Invalid(Error::Address)
        );
    }
}

#[test]
fn grid_words_match_both_assembly_targets_and_packet_layout() {
    let input = GlyphGrid {
        base: 0x2_fffc_0000,
        bytes: 262144 + 1024 + 4 * 191 * 51,
        cell_width: 10,
        cell_height: 21,
    };
    let output = Target {
        base: 0x4_0000_0000,
        bytes: 1920 * 1080 * 4,
        pitch: 7680,
        width: 1910,
        height: 1071,
    };
    for chip in CHIPS {
        let grid = chip.glyph_grid(PROGRAM, input, output).unwrap();
        // LLVM 23 AMDGPU assembler, wave32, for gfx1103 and gfx1151.
        assert_eq!(
            grid.program,
            &[
                0x960f0a0d, // s_mul_i32 s15, s13, s10
                0x96100b0d, // s_mul_i32 s16, s13, s11
                0x96100810, // s_mul_i32 s16, s16, s8
                0x9611080e, // s_mul_i32 s17, s14, s8
                0x9612090c, // s_mul_i32 s18, s12, s9
                0x7d980009, // v_cmpx_gt_u32_e32 s9, v0
                0x7e02020f, // v_mov_b32_e32 v1, s15
                0xd6460001, 0x0405000c, // v_lshl_add_u32 v1, s12, 0, v1
                0xd6460001, 0x02010501, // v_lshl_add_u32 v1, v1, 2, 0
                0xd6460002, 0x04010012, // v_lshl_add_u32 v2, s18, 0, v0
                0xd6460002, 0x00410502, // v_lshl_add_u32 v2, v2, 2, s16
                0xd6460002, 0x00450102, // v_lshl_add_u32 v2, v2, 0, s17
                0xd6460003, 0x04010a0e, // v_lshl_add_u32 v3, s14, 5, v0
                0x36080083, // v_and_b32_e32 v4, 3, v0
                0xd6460004, 0x02010704, // v_lshl_add_u32 v4, v4, 3, 0
                0x360606c4, // v_and_b32_e32 v3, -4, v3
                0xdc520000, 0x05060001, // global_load_b32 v5, v1, s[6:7]
                0xbf8903f7, // s_waitcnt vmcnt(0)
                0xd6100005, 0x02210105, // v_bfe_u32 v5, v5, 0, 8
                0xd6460003, 0x040d1505, // v_lshl_add_u32 v3, v5, 10, v3
                0xdc520000, 0x05020003, // global_load_b32 v5, v3, s[2:3]
                0xbf8903f7, // s_waitcnt vmcnt(0)
                0xd6100005, 0x02220905, // v_bfe_u32 v5, v5, v4, 8
                0xd6460005, 0x02010505, // v_lshl_add_u32 v5, v5, 2, 0
                0xdc520000, 0x06040005, // global_load_b32 v6, v5, s[4:5]
                0xbf8903f7, // s_waitcnt vmcnt(0)
                0x360c0cff, 0x00ffffff, // v_and_b32_e32 v6, 0x00ffffff, v6
                0xdc6a0000, 0x00000602, // global_store_b32 v2, v6, s[0:1]
                0xbc7c0000, // s_waitcnt_vscnt null, 0
                0xbfb00000, // s_endpgm
            ]
        );
        assert_eq!(
            grid.commands.as_slice(),
            &[
                0xc0027602, 0x20c, 0x3456789a, 0x12, 0xc0027602, 0x212, 0x60000000, 0x398,
                0xc0017602, 0x228, 0, 0xc0037602, 0x207, 32, 1, 1, 0xc00c7602, 0x240, 0, 4,
                0xfffc0000, 2, 0, 3, 1024, 3, 7680, 10, 191, 21, 0xc0031502, 191, 51, 21, 0x8005
            ]
        );
    }
}

#[test]
fn glyph_grid_requires_whole_cells_and_disjoint_backing() {
    let grid = GlyphGrid {
        base: 0x1_0000_0000,
        bytes: 262144 + 1024 + 4 * 13 * 3,
        cell_width: 5,
        cell_height: 1,
    };
    let check = |grid| Chip::Gfx1103.glyph_grid(PROGRAM, grid, SURFACE).map(|_| ());
    assert_eq!(check(grid), Ok(()));
    for (cell_width, cell_height) in [(0, 1), (1, 0), (65, 1), (4, 1), (5, 2), (5, 33)] {
        assert_eq!(
            check(GlyphGrid {
                cell_width,
                cell_height,
                ..grid
            }),
            Err(Error::Geometry)
        );
    }
    assert_eq!(
        check(GlyphGrid {
            bytes: grid.bytes - 1,
            ..grid
        }),
        Err(Error::Length)
    );
    for base in [SURFACE.base - 4, PROGRAM, PROGRAM - 262144] {
        assert_eq!(check(GlyphGrid { base, ..grid }), Err(Error::Overlap));
    }
    for base in [0, 1, (1 << 47) - 262144, u64::MAX - 3] {
        assert_eq!(check(GlyphGrid { base, ..grid }), Err(Error::Address));
    }
}
