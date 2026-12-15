#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! The colour and development contract: the camera matrix construction,
//! the transfer table, the superpixel demosaic, the resampler, the fit
//! rule, orientation, and a complete development of synthetic frames to
//! expected 8-bit values.

use td_photo::camera;
use td_photo::color::{
    self, apply, camera_color, invert, multiply, srgb_encode, Transfer, MIDDLE_GREY,
};
use td_photo::develop::{
    self, bilinear, export_band, export_geometry, extent, fit, fit_zoom, frame_base, level2,
    level3, orient, resample, resample_u16, superpixel, viewport, viewport_framed, zoom_level2,
    zoom_level2_full, ClarityBase, ClarityMap, Export, Level1, Level2, LightingBase, LightingMap,
    Params, Region, Source, Viewport, Zoom, CENTRE_UNIT, HALF_ZOOM, LIGHTING_ANCHOR, ZOOM_STEPS,
};
use td_photo::image::Rgb8;
use td_photo::image::IMAGE_RESERVATIONS;
use td_photo::look::Look;
use td_photo::nef::{Cfa, Crop, Decoded};

/// A zoom request, for the viewport tests.
fn zoom(percent: u32, centre: (u32, u32), box_w: usize, box_h: usize) -> Zoom {
    Zoom {
        percent,
        centre,
        box_w,
        box_h,
    }
}

fn close(a: f32, b: f32, tolerance: f32) -> bool {
    (a - b).abs() <= tolerance
}

fn z8() -> &'static camera::Camera {
    camera::find("NIKON CORPORATION", "NIKON Z 8").unwrap()
}

// ------------------------------------------------------------------ colour

#[test]
fn the_camera_table_matches_on_trimmed_strings() {
    assert!(camera::find("NIKON CORPORATION", "NIKON Z 8").is_some());
    assert!(camera::find("NIKON CORPORATION\0", " NIKON Z 8 \0").is_some());
    assert!(camera::find("NIKON CORPORATION", "NIKON Z 9").is_none());
    assert!(camera::find("Canon", "NIKON Z 8").is_none());
    let c = z8();
    assert_eq!((c.black, c.white), (1008, 15892));
    assert_eq!(c.xyz_to_cam[0], [11423, -4564, -1123]);
    assert_eq!(c.xyz_to_cam[1], [-4816, 12895, 2119]);
    assert_eq!(c.xyz_to_cam[2], [-210, 1061, 7282]);
}

#[test]
fn the_z8_colour_maps_balanced_white_to_display_white() {
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let white = apply(&color.rgb_cam, [1.0, 1.0, 1.0]);
    for channel in white {
        assert!(close(channel, 1.0, 1e-4), "{white:?}");
    }
    assert!(close(color.daylight[1], 1.0, 1e-6));
    // Nikon sensors need red and blue raised under daylight.
    assert!(
        color.daylight[0] > 1.5 && color.daylight[0] < 2.6,
        "{:?}",
        color.daylight
    );
    assert!(
        color.daylight[2] > 1.1 && color.daylight[2] < 1.9,
        "{:?}",
        color.daylight
    );
    // Each row of rgb_cam sums to one, the normalization's other face.
    for row in color.rgb_cam {
        assert!(close(row.iter().sum::<f32>(), 1.0, 1e-4), "{row:?}");
    }
}

#[test]
fn matrix_inversion_recovers_the_identity_and_refuses_singular() {
    let m = [[2.0, 0.5, 0.1], [0.3, 1.5, 0.2], [0.1, 0.2, 0.9]];
    let inv = invert(&m).unwrap();
    let id = multiply(&m, &inv);
    for (i, row) in id.iter().enumerate() {
        for (j, cell) in row.iter().enumerate() {
            let expected = if i == j { 1.0 } else { 0.0 };
            assert!(close(*cell, expected, 1e-5), "{id:?}");
        }
    }
    assert!(invert(&[[1.0, 2.0, 3.0], [2.0, 4.0, 6.0], [0.0, 1.0, 1.0]]).is_none());
    assert_eq!(
        camera_color(&[[0; 3]; 3]).unwrap_err(),
        color::Error::Singular
    );
}

#[test]
fn the_srgb_transfer_is_monotone_with_pinned_endpoints() {
    let t = Transfer::srgb();
    assert_eq!(t.encode(0.0), 0);
    assert_eq!(t.encode(1.0), 255);
    assert_eq!(t.encode(-1.0), 0);
    assert_eq!(t.encode(7.0), 255);
    assert_eq!(t.encode(f32::NAN), 0);
    assert!(close(srgb_encode(0.003_130_8), 0.040_45, 1e-4));
    assert!(close(srgb_encode(0.5), 0.735_36, 1e-4));
    assert_eq!(t.encode(MIDDLE_GREY), 119);
    let mut last = 0u8;
    for i in 0..=65535u32 {
        let x = i as f32 / 65535.0;
        let v = t.encode(x);
        let reference = if x <= 0.003_130_8 {
            12.92 * x
        } else {
            1.055 * x.powf(1.0 / 2.4) - 0.055
        };
        assert_eq!(v, (reference * 255.0 + 0.5) as u8, "transfer at {i}");
        assert!(v >= last, "not monotone at {i}");
        last = v;
    }
    assert_eq!(Transfer::default().encode(0.5), t.encode(0.5));
}

// --------------------------------------------------------------- demosaic

fn frame(width: usize, height: usize, samples: Vec<u16>) -> Decoded {
    Decoded {
        width,
        height,
        samples,
        corrupt: 0,
    }
}

#[test]
fn superpixel_scales_reds_and_blues_and_averages_the_greens() {
    // One RGGB quad: R 600, G 350 / 850, B 1100 over black 100, white 1100.
    let decoded = frame(2, 2, vec![600, 350, 850, 1100]);
    let level1 = superpixel(
        &decoded,
        Cfa::RGGB,
        Crop {
            left: 0,
            top: 0,
            width: 2,
            height: 2,
        },
        100,
        1100,
        4,
    )
    .unwrap();
    assert_eq!((level1.width, level1.height), (1, 1));
    assert_eq!(level1.rgb, vec![32767, 32767, 65535]);
}

#[test]
fn superpixel_clamps_below_black_and_above_white() {
    let decoded = frame(2, 2, vec![50, 5000, 5000, 100]);
    let level1 = superpixel(
        &decoded,
        Cfa::RGGB,
        Crop {
            left: 0,
            top: 0,
            width: 2,
            height: 2,
        },
        100,
        1100,
        1,
    )
    .unwrap();
    assert_eq!(level1.rgb, vec![0, 65535, 0]);
}

#[test]
fn superpixel_follows_the_pattern_and_an_odd_crop_origin() {
    // A 4x4 BGGR frame; the crop starts at (1, 1), so its top-left sample
    // is the pattern's bottom-right: red.
    let mut samples = vec![0u16; 16];
    let cfa = Cfa::from_codes(&[2, 1, 1, 0]).unwrap();
    for y in 0..4 {
        for x in 0..4 {
            samples[y * 4 + x] = match cfa.at(x, y) {
                td_photo::nef::Channel::Red => 300,
                td_photo::nef::Channel::Green => 200,
                td_photo::nef::Channel::Blue => 100,
            };
        }
    }
    let decoded = frame(4, 4, samples);
    let crop = Crop {
        left: 1,
        top: 1,
        width: 2,
        height: 2,
    };
    let level1 = superpixel(&decoded, cfa, crop, 0, 400, 2).unwrap();
    let scale = |v: u32| (v * 65535 / 400) as u16;
    assert_eq!(level1.rgb, vec![scale(300), scale(200), scale(100)]);
    // The same frame from (0, 0) gives the same colour: the pattern is read
    // from sensor coordinates, not from the crop's.
    let full = superpixel(
        &decoded,
        cfa,
        Crop {
            left: 0,
            top: 0,
            width: 4,
            height: 4,
        },
        0,
        400,
        16,
    )
    .unwrap();
    assert_eq!((full.width, full.height), (2, 2));
    for px in full.rgb.as_chunks::<3>().0 {
        assert_eq!(*px, [scale(300), scale(200), scale(100)]);
    }
}

#[test]
fn superpixel_refuses_bad_crops_levels_and_buffers() {
    let decoded = frame(4, 4, vec![0; 16]);
    let full = Crop {
        left: 0,
        top: 0,
        width: 4,
        height: 4,
    };
    assert_eq!(
        superpixel(
            &decoded,
            Cfa::RGGB,
            Crop {
                left: 2,
                top: 0,
                width: 4,
                height: 4
            },
            0,
            100,
            1
        )
        .unwrap_err(),
        develop::Error::Crop
    );
    assert_eq!(
        superpixel(&decoded, Cfa::RGGB, full, 100, 100, 1).unwrap_err(),
        develop::Error::Levels
    );
    let short = frame(4, 4, vec![0; 15]);
    assert_eq!(
        superpixel(&short, Cfa::RGGB, full, 0, 100, 1).unwrap_err(),
        develop::Error::Size
    );
    // Odd crop axes drop the last sample row and column.
    let odd = superpixel(
        &frame(5, 5, vec![0; 25]),
        Cfa::RGGB,
        Crop {
            left: 0,
            top: 0,
            width: 5,
            height: 5,
        },
        0,
        100,
        3,
    )
    .unwrap();
    assert_eq!((odd.width, odd.height), (2, 2));
}

// --------------------------------------------------------------- resample

fn grey(values: &[f32]) -> Vec<f32> {
    values.iter().flat_map(|v| [*v, *v, *v]).collect()
}

#[test]
fn resample_keeps_a_constant_image_constant() {
    let src = vec![0.25f32; 7 * 5 * 3];
    for (dw, dh) in [(3, 2), (7, 5), (10, 9), (1, 1)] {
        let out = resample(&src, 7, 5, dw, dh, 4).unwrap();
        assert_eq!(out.len(), dw * dh * 3);
        for v in out {
            assert!(close(v, 0.25, 1e-5), "{dw}x{dh}: {v}");
        }
    }
}

#[test]
fn resample_reduces_by_area_and_enlarges_bilinearly() {
    let step = grey(&[0.0, 0.0, 1.0, 1.0]);
    let halved = resample(&step, 4, 1, 2, 1, 1).unwrap();
    assert_eq!(halved, grey(&[0.0, 1.0]));
    let uneven = resample(&grey(&[0.0, 0.0, 1.0]), 3, 1, 2, 1, 2).unwrap();
    assert!(close(uneven[0], 0.0, 1e-6));
    assert!(close(uneven[3], 2.0 / 3.0, 1e-6));
    let enlarged = resample(&grey(&[0.0, 1.0]), 2, 1, 4, 1, 1).unwrap();
    for (got, want) in enlarged
        .as_chunks::<3>()
        .0
        .iter()
        .zip([0.0, 0.25, 0.75, 1.0])
    {
        assert!(close(got[0], want, 1e-6), "{enlarged:?}");
    }
    // The vertical pass does the same.
    let column = grey(&[0.0, 0.0, 1.0, 1.0]);
    let halved = resample(&column, 1, 4, 1, 2, 3).unwrap();
    assert_eq!(halved, grey(&[0.0, 1.0]));
    assert_eq!(
        resample(&column, 1, 4, 0, 2, 1).unwrap_err(),
        develop::Error::Size
    );
    assert_eq!(
        resample(&column, 2, 4, 1, 2, 1).unwrap_err(),
        develop::Error::Size
    );
}

#[test]
fn fit_keeps_aspect_and_never_enlarges() {
    assert_eq!(fit(4140, 2760, 1600), (1600, 1067));
    assert_eq!(fit(2760, 4140, 1600), (1067, 1600));
    assert_eq!(fit(400, 300, 1600), (400, 300));
    assert_eq!(fit(4140, 2760, 0), (1, 1));
    assert_eq!(fit(1000, 10, 100), (100, 1));
}

// ------------------------------------------------------------ orientation

#[test]
fn orientation_turns_the_image() {
    let image = Rgb8 {
        width: 2,
        height: 1,
        data: vec![1, 1, 1, 2, 2, 2],
    };
    let cw = orient(image.clone(), 6);
    assert_eq!((cw.width, cw.height), (1, 2));
    assert_eq!(cw.data, vec![1, 1, 1, 2, 2, 2]);
    let ccw = orient(image.clone(), 8);
    assert_eq!((ccw.width, ccw.height), (1, 2));
    assert_eq!(ccw.data, vec![2, 2, 2, 1, 1, 1]);
    let half = orient(image.clone(), 3);
    assert_eq!((half.width, half.height), (2, 1));
    assert_eq!(half.data, vec![2, 2, 2, 1, 1, 1]);
    assert_eq!(orient(image.clone(), 1), image);
    assert_eq!(orient(image.clone(), 7), image);
    // A 2x3 quarter turn, pixel by pixel.
    let tall = Rgb8 {
        width: 2,
        height: 3,
        data: (0..18).map(|i| (i / 3) as u8).collect(),
    };
    let turned = orient(tall.clone(), 6);
    assert_eq!((turned.width, turned.height), (3, 2));
    for oy in 0..2 {
        for ox in 0..3 {
            assert_eq!(turned.pixel(ox, oy), tall.pixel(oy, 2 - ox));
        }
    }
}

// ------------------------------------------------------------- pipeline

fn level1_of(pixels: &[[f32; 3]], width: usize, height: usize) -> Level1 {
    Level1 {
        width,
        height,
        rgb: pixels
            .iter()
            .flat_map(|p| p.map(|v| (v * 65535.0 + 0.5) as u16))
            .collect(),
    }
}

#[test]
fn render_develops_neutral_patches_to_expected_values() {
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    // Camera-native greys need the daylight multipliers undone to be
    // neutral in camera space, so build the patches as balanced greys
    // divided by the multipliers.
    let wb = color.daylight;
    let grey = |v: f32| [v / wb[0], v / wb[1], v / wb[2]];
    let level1 = level1_of(&[grey(0.0), grey(MIDDLE_GREY), grey(1.0), grey(0.5)], 2, 2);
    let image = develop::render(
        &level1,
        None,
        2,
        1,
        wb,
        &color,
        &transfer,
        &Params {
            exposure: 0.0,
            contrast: None,
            threads: 2,
            look: None,
            look_intensity: 1.0,
            clarity: 0.0,
            clarity_base: None,
            lighting: 0.0,
            lighting_base: None,
        },
    )
    .unwrap();
    assert_eq!((image.width, image.height), (2, 2));
    let black = image.pixel(0, 0).unwrap();
    let mid = image.pixel(1, 0).unwrap();
    let white = image.pixel(0, 1).unwrap();
    let half = image.pixel(1, 1).unwrap();
    assert_eq!(black, [0, 0, 0]);
    assert_eq!(white, [255, 255, 255]);
    for channel in mid {
        assert!((116..=120).contains(&channel), "{mid:?}");
    }
    for channel in half {
        assert!((186..=189).contains(&channel), "{half:?}");
    }
    // One stop up doubles the light: middle grey lands near 163.
    let brighter = develop::render(
        &level1,
        None,
        2,
        1,
        wb,
        &color,
        &transfer,
        &Params {
            exposure: 1.0,
            contrast: None,
            threads: 1,
            look: None,
            look_intensity: 1.0,
            clarity: 0.0,
            clarity_base: None,
            lighting: 0.0,
            lighting_base: None,
        },
    )
    .unwrap();
    for channel in brighter.pixel(1, 0).unwrap() {
        assert!((160..=166).contains(&channel), "{:?}", brighter.pixel(1, 0));
    }
    // Clipped camera channels stay neutral: a patch past the white level in
    // red alone is still white after the clip.
    let hot = level1_of(&[[1.0, 1.0, 1.0]], 1, 1);
    let out = develop::render(
        &hot,
        None,
        1,
        1,
        [2.0, 1.0, 1.5],
        &color,
        &transfer,
        &Params {
            exposure: 0.0,
            contrast: None,
            threads: 1,
            look: None,
            look_intensity: 1.0,
            clarity: 0.0,
            clarity_base: None,
            lighting: 0.0,
            lighting_base: None,
        },
    )
    .unwrap();
    assert_eq!(out.pixel(0, 0), Some([255, 255, 255]));
}

#[test]
fn resample_u16_matches_the_converted_f32_path() {
    // Reading the u16 level as f32/65535 during the resample gives the same
    // values, in the same order, as converting the whole level first, so
    // the window's direct path and the old whole-frame path agree exactly.
    let src: Vec<u16> = (0..7 * 5 * 3).map(|i| (i * 811 % 65536) as u16).collect();
    let converted: Vec<f32> = src.iter().map(|v| f32::from(*v) / 65535.0).collect();
    for (dw, dh) in [(3, 2), (7, 5), (11, 9), (1, 1)] {
        let direct = resample_u16(&src, 7, 5, dw, dh, 4).unwrap();
        let via_f32 = resample(&converted, 7, 5, dw, dh, 4).unwrap();
        assert_eq!(direct, via_f32, "{dw}x{dh}");
    }
    assert_eq!(
        resample_u16(&[0u16; 5], 7, 5, 3, 2, 1).unwrap_err(),
        develop::Error::Size
    );
}

#[test]
fn the_levels_split_composes_to_render() {
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let wb = color.daylight;
    let grey = |v: f32| [v / wb[0], v / wb[1], v / wb[2]];
    // A non-square frame: level 2 fits the long edge, then a quarter turn
    // swaps the axes to what render ends on.
    let mut pixels = Vec::new();
    for y in 0..4 {
        for x in 0..6 {
            pixels.push(grey(
                if x < 3 { 0.25 } else { 0.75 } * (1.0 - y as f32 * 0.1),
            ));
        }
    }
    let level1 = level1_of(&pixels, 6, 4);
    let flat = level2(&level1, None, 3, 1, 3).unwrap();
    assert_eq!((flat.width, flat.height), (3, 2));
    let turned: Level2 = level2(&level1, None, 3, 6, 3).unwrap();
    assert_eq!((turned.width, turned.height), (2, 3));
    // The new ordering (orient in level 2, then the per-pixel tail) equals
    // the old ordering (the tail on a held unturned level 2, then orient the
    // u8 output) for every orientation, exposure and look. The two sides run
    // different orient instantiations, f32 and u8, so this is no tautology,
    // and it holds render against a level 3 rerun off one held level 2 (the
    // memoization an exposure or look edit relies on).
    let look = Look::parse(b"td-photo look 1\nsaturation 1.5\n").unwrap();
    let held = level2(&level1, None, 3, 1, 3).unwrap();
    for look_opt in [None, Some(&look)] {
        for orientation in [1u16, 3, 6, 8] {
            for exposure in [-1.0, 0.0, 0.4] {
                let params = Params {
                    exposure,
                    contrast: None,
                    threads: 3,
                    look: look_opt,
                    look_intensity: 1.0,
                    clarity: 0.0,
                    clarity_base: None,
                    lighting: 0.0,
                    lighting_base: None,
                };
                let new = develop::render(
                    &level1,
                    None,
                    3,
                    orientation,
                    wb,
                    &color,
                    &transfer,
                    &params,
                )
                .unwrap();
                let old = orient(
                    level3(&held, wb, &color, &transfer, &params).unwrap(),
                    orientation,
                );
                assert_eq!(
                    new,
                    old,
                    "orientation {orientation} exposure {exposure} look {}",
                    look_opt.is_some()
                );
            }
        }
    }
    // Level 2 and level 3 refuse a buffer that is not its axes.
    assert_eq!(
        level2(
            &Level1 {
                width: 6,
                height: 4,
                rgb: vec![0; 5],
            },
            None,
            3,
            1,
            1
        )
        .unwrap_err(),
        develop::Error::Size
    );
    let params = Params {
        exposure: 0.0,
        contrast: None,
        threads: 1,
        look: None,
        look_intensity: 1.0,
        clarity: 0.0,
        clarity_base: None,
        lighting: 0.0,
        lighting_base: None,
    };
    assert_eq!(
        level3(
            &Level2 {
                width: 3,
                height: 2,
                rgb: vec![0.0; 5],
            },
            wb,
            &color,
            &transfer,
            &params
        )
        .unwrap_err(),
        develop::Error::Size
    );
}

#[test]
fn a_crop_selects_the_oriented_region_for_every_orientation() {
    // The crop is fractions of the *oriented* image; level 2 maps them back
    // through the inverse of the orientation to the un-oriented level 1. With
    // a long edge past the frame nothing resamples, so developing the crop
    // must equal the same rectangle cut from a develop of the whole frame:
    // this pins source_rect's per-orientation arithmetic against the orient
    // it inverts. The frame varies on both axes, so a wrong arm shows.
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let wb = color.daylight;
    let grey = |v: f32| [v / wb[0], v / wb[1], v / wb[2]];
    let (w, h) = (8usize, 6usize);
    let mut pixels = Vec::new();
    for y in 0..h {
        for x in 0..w {
            pixels.push(grey(0.1 + 0.02 * x as f32 + 0.13 * y as f32));
        }
    }
    let level1 = level1_of(&pixels, w, h);
    let params = Params {
        exposure: 0.0,
        contrast: None,
        threads: 3,
        look: None,
        look_intensity: 1.0,
        clarity: 0.0,
        clarity_base: None,
        lighting: 0.0,
        lighting_base: None,
    };
    // A long edge past the frame, so fit never shrinks and the compare is
    // exact; the same fractions land on pixel boundaries at either orientation.
    let long_edge = 100;
    let fractions = [0.25f32, 0.5, 0.5, 0.5];
    for orientation in [1u16, 3, 6, 8] {
        // The oriented axes: swapped from level 1 for a quarter turn.
        let (ow, oh) = if matches!(orientation, 6 | 8) {
            (h, w)
        } else {
            (w, h)
        };
        let px = |f: f32, dim: usize| (f * dim as f32).round() as usize;
        let (ox, oy) = (px(fractions[0], ow), px(fractions[1], oh));
        let (ocw, och) = (px(fractions[2], ow), px(fractions[3], oh));
        let full = develop::render(
            &level1,
            None,
            long_edge,
            orientation,
            wb,
            &color,
            &transfer,
            &params,
        )
        .unwrap();
        assert_eq!((full.width, full.height), (ow, oh));
        let cropped = develop::render(
            &level1,
            Some(fractions),
            long_edge,
            orientation,
            wb,
            &color,
            &transfer,
            &params,
        )
        .unwrap();
        assert_eq!(
            (cropped.width, cropped.height),
            (ocw, och),
            "orientation {orientation} crop size"
        );
        // The same rectangle cut out of the whole-frame develop.
        let mut want = Vec::with_capacity(ocw * och * 3);
        for row in oy..oy + och {
            let start = (row * ow + ox) * 3;
            want.extend_from_slice(&full.data[start..start + ocw * 3]);
        }
        assert_eq!(cropped.data, want, "orientation {orientation} crop pixels");
    }
}

#[test]
fn a_degenerate_or_edge_crop_is_refused_not_panicked() {
    // A crop whose origin sits at the far edge, or whose extent rounds to
    // nothing, or a fraction past the unit square, is no crop: Error::Crop on
    // either axis and at every orientation, never a panic. (A boundary the
    // sidecar's own grammar can reach on a small oriented axis, and any input
    // through the public develop API.)
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let wb = color.daylight;
    let level1 = level1_of(&[[0.5, 0.5, 0.5]; 24], 6, 4);
    let params = Params {
        exposure: 0.0,
        contrast: None,
        threads: 1,
        look: None,
        look_intensity: 1.0,
        clarity: 0.0,
        clarity_base: None,
        lighting: 0.0,
        lighting_base: None,
    };
    let refused = |crop: [f32; 4], orientation: u16| {
        develop::render(
            &level1,
            Some(crop),
            100,
            orientation,
            wb,
            &color,
            &transfer,
            &params,
        )
        .unwrap_err()
    };
    for orientation in [1u16, 3, 6, 8] {
        for crop in [
            [1.0, 0.0, 0.5, 0.5], // origin at the far edge in x
            [0.0, 1.0, 0.5, 0.5], // origin at the far edge in y
            [0.0, 0.0, 0.0, 0.5], // a zero-width request
            [0.0, 0.0, 0.5, 0.0], // a zero-height request
            [2.0, 0.0, 0.5, 0.5], // a fraction past the unit square
        ] {
            assert_eq!(
                refused(crop, orientation),
                develop::Error::Crop,
                "orientation {orientation} crop {crop:?}"
            );
        }
    }
}

#[test]
fn orient_leaves_a_zero_axis_or_odd_orientation_alone() {
    // A zero axis, or an orientation that is not 3, 6 or 8, is returned as
    // it came, never a panic: the generic orient core guards a zero axis for
    // any caller, above what its two callers already reject.
    for orientation in [0u16, 1, 2, 3, 6, 8, 9] {
        let empty = Rgb8 {
            width: 0,
            height: 0,
            data: Vec::new(),
        };
        assert_eq!(
            orient(empty, orientation),
            Rgb8 {
                width: 0,
                height: 0,
                data: Vec::new(),
            }
        );
    }
    let img = Rgb8 {
        width: 2,
        height: 1,
        data: vec![1, 2, 3, 4, 5, 6],
    };
    let same = Rgb8 {
        width: 2,
        height: 1,
        data: vec![1, 2, 3, 4, 5, 6],
    };
    assert_eq!(orient(img, 1), same);
}

#[test]
fn render_reduces_orients_and_refuses_bad_buffers() {
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let mut pixels = Vec::new();
    for y in 0..4 {
        for x in 0..6 {
            let v = if x < 3 { 0.0 } else { 1.0 } * (1.0 - y as f32 * 0.1);
            pixels.push([v / color.daylight[0], v, v / color.daylight[2]]);
        }
    }
    let level1 = level1_of(&pixels, 6, 4);
    let params = Params {
        exposure: 0.0,
        contrast: None,
        threads: 3,
        look: None,
        look_intensity: 1.0,
        clarity: 0.0,
        clarity_base: None,
        lighting: 0.0,
        lighting_base: None,
    };
    let small = develop::render(
        &level1,
        None,
        3,
        1,
        color.daylight,
        &color,
        &transfer,
        &params,
    )
    .unwrap();
    assert_eq!((small.width, small.height), (3, 2));
    let turned = develop::render(
        &level1,
        None,
        3,
        6,
        color.daylight,
        &color,
        &transfer,
        &params,
    )
    .unwrap();
    assert_eq!((turned.width, turned.height), (2, 3));
    let bad = Level1 {
        width: 6,
        height: 4,
        rgb: vec![0; 5],
    };
    assert_eq!(
        develop::render(&bad, None, 3, 1, color.daylight, &color, &transfer, &params).unwrap_err(),
        develop::Error::Size
    );
}

#[test]
fn ppm_writer_emits_the_binary_header() {
    let image = Rgb8 {
        width: 2,
        height: 1,
        data: vec![255, 0, 0, 0, 0, 255],
    };
    let mut out = Vec::new();
    td_photo::image::write_ppm(&image, &mut out).unwrap();
    assert_eq!(&out[..11], b"P6\n2 1\n255\n");
    assert_eq!(&out[11..], &[255, 0, 0, 0, 0, 255]);
    let broken = Rgb8 {
        width: 2,
        height: 2,
        data: vec![0; 3],
    };
    assert!(td_photo::image::write_ppm(&broken, &mut Vec::new()).is_err());
    assert!(Rgb8::new(&IMAGE_RESERVATIONS, usize::MAX, 2).is_none());
    assert_eq!(Rgb8::new(&IMAGE_RESERVATIONS, 2, 2).unwrap().data.len(), 12);
}

#[test]
fn image_buffers_are_bounded_and_checked() {
    use td_photo::image::MAX_AXIS;
    assert!(Rgb8::new(&IMAGE_RESERVATIONS, 0, 1).is_none());
    assert!(Rgb8::new(&IMAGE_RESERVATIONS, 1, 0).is_none());
    assert!(Rgb8::new(&IMAGE_RESERVATIONS, MAX_AXIS + 1, 1).is_none());
    assert!(Rgb8::new(&IMAGE_RESERVATIONS, 1, MAX_AXIS + 1).is_none());
    // Within the axis ceiling but past the pixel budget.
    assert!(Rgb8::new(&IMAGE_RESERVATIONS, MAX_AXIS, MAX_AXIS).is_none());
    assert!(Rgb8::new(&IMAGE_RESERVATIONS, MAX_AXIS, 4097).is_none());
    assert!(!Rgb8 {
        width: MAX_AXIS,
        height: 4097,
        data: vec![],
    }
    .is_consistent());
    let edge = Rgb8::new(&IMAGE_RESERVATIONS, MAX_AXIS, 1).unwrap();
    assert!(edge.is_consistent());
    assert_eq!(edge.data.len(), MAX_AXIS * 3);
    assert_eq!(edge.pixel(MAX_AXIS - 1, 0), Some([0, 0, 0]));
    assert_eq!(edge.pixel(MAX_AXIS, 0), None);
    assert_eq!(edge.pixel(0, 1), None);
    let image = Rgb8 {
        width: 2,
        height: 2,
        data: (0..12).collect(),
    };
    assert_eq!(image.pixel(1, 1), Some([9, 10, 11]));
    assert_eq!(image.pixel(2, 0), None);
    for broken in [
        Rgb8 {
            width: 0,
            height: 2,
            data: vec![],
        },
        Rgb8 {
            width: MAX_AXIS + 1,
            height: 1,
            data: vec![],
        },
        Rgb8 {
            width: 2,
            height: 2,
            data: vec![0; 11],
        },
        Rgb8 {
            width: usize::MAX,
            height: usize::MAX,
            data: vec![],
        },
    ] {
        assert!(!broken.is_consistent());
        assert_eq!(broken.pixel(1, 1), None);
        assert!(td_photo::image::write_ppm(&broken, &mut Vec::new()).is_err());
        assert_eq!(orient(broken.clone(), 6), broken);
    }
}

#[test]
fn resampler_and_demosaic_refuse_oversize_and_overflowing_axes() {
    let src = [0.5f32; 12];
    for (sw, sh, dw, dh) in [
        (usize::MAX, 2, 1, 1),
        (2, usize::MAX, 1, 1),
        (2, 2, 0, 1),
        (2, 2, 1, 0),
        (2, 2, 16385, 1),
        (2, 2, 1, 16385),
        (16385, 1, 1, 1),
        (3, 2, 1, 1),
    ] {
        assert_eq!(
            resample(&src, sw, sh, dw, dh, 1).unwrap_err(),
            develop::Error::Size,
            "{sw}x{sh} -> {dw}x{dh}"
        );
    }
    assert_eq!(resample(&src, 2, 2, 1, 1, 1).unwrap(), vec![0.5; 3]);
    // Within the axis ceiling but past the pixel budget, for the
    // destination and for the middle buffer (destination width by source
    // height): refused before anything that size is allocated.
    assert_eq!(
        resample(&[0.0; 3], 1, 1, 16384, 16384, 1).unwrap_err(),
        develop::Error::Size
    );
    assert_eq!(
        resample(&[0.0; 3], 1, 1, 16384, 4097, 1).unwrap_err(),
        develop::Error::Size
    );
    let tall = vec![0.0f32; 3 * 8192];
    assert_eq!(
        resample(&tall, 1, 8192, 16384, 1, 1).unwrap_err(),
        develop::Error::Size
    );
    // A hand-built frame past the raw axis ceiling is refused even when its
    // buffer is consistent (the sample-count ceiling would need a 128 Mi
    // buffer to drive and is not exercised here).
    let wide = frame(32770, 2, vec![0; 65540]);
    let full = Crop {
        left: 0,
        top: 0,
        width: 32770,
        height: 2,
    };
    assert_eq!(
        superpixel(&wide, Cfa::RGGB, full, 0, 65535, 1).unwrap_err(),
        develop::Error::Size
    );
    let crop = Crop {
        left: 0,
        top: 0,
        width: 2,
        height: 2,
    };
    let overflowing = frame(usize::MAX, 2, vec![]);
    assert_eq!(
        superpixel(&overflowing, Cfa::RGGB, crop, 0, 65535, 1).unwrap_err(),
        develop::Error::Size
    );
    let short = frame(4, 2, vec![0; 7]);
    assert_eq!(
        superpixel(&short, Cfa::RGGB, crop, 0, 65535, 1).unwrap_err(),
        develop::Error::Size
    );
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let params = Params {
        exposure: 0.0,
        contrast: None,
        threads: 1,
        look: None,
        look_intensity: 1.0,
        clarity: 0.0,
        clarity_base: None,
        lighting: 0.0,
        lighting_base: None,
    };
    for (width, height) in [(usize::MAX, 1), (1, usize::MAX), (16385, 1), (0, 4)] {
        let bad = Level1 {
            width,
            height,
            rgb: vec![],
        };
        assert_eq!(
            develop::render(&bad, None, 3, 1, color.daylight, &color, &transfer, &params)
                .unwrap_err(),
            develop::Error::Size
        );
    }
}

#[test]
fn work_is_the_same_on_one_thread_and_many() {
    let (w, h) = (70, 46);
    let mut seed = 99u64;
    let samples: Vec<u16> = (0..w * h)
        .map(|_| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 40) & 0x3fff) as u16
        })
        .collect();
    let decoded = frame(w, h, samples);
    let crop = Crop {
        left: 3,
        top: 2,
        width: 62,
        height: 41,
    };
    let one = superpixel(&decoded, Cfa::RGGB, crop, 1008, 15892, 1).unwrap();
    assert_eq!((one.width, one.height), (31, 20));
    for threads in [0, 2, 7, 16, 99] {
        let many = superpixel(&decoded, Cfa::RGGB, crop, 1008, 15892, threads).unwrap();
        assert_eq!(many, one, "{threads} threads");
    }
    let linear: Vec<f32> = one.rgb.iter().map(|v| f32::from(*v) / 65535.0).collect();
    let small = resample(&linear, 31, 20, 13, 7, 1).unwrap();
    let large = resample(&linear, 31, 20, 47, 29, 1).unwrap();
    for threads in [0, 3, 16, 99] {
        assert_eq!(resample(&linear, 31, 20, 13, 7, threads).unwrap(), small);
        assert_eq!(resample(&linear, 31, 20, 47, 29, threads).unwrap(), large);
    }
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let wb = [1.99, 1.0, 1.55];
    let render = |threads: usize| {
        let params = Params {
            exposure: 0.7,
            contrast: None,
            threads,
            look: None,
            look_intensity: 1.0,
            clarity: 0.0,
            clarity_base: None,
            lighting: 0.0,
            lighting_base: None,
        };
        develop::render(&one, None, 17, 8, wb, &color, &transfer, &params).unwrap()
    };
    let single = render(1);
    assert_eq!((single.width, single.height), (11, 17));
    for threads in [0, 4, 16, 99] {
        assert_eq!(render(threads), single, "{threads} threads");
    }
}

#[test]
fn fit_clamps_hostile_axes_before_multiplying() {
    use td_photo::image::MAX_AXIS;
    assert_eq!(
        fit(usize::MAX, usize::MAX, usize::MAX),
        (MAX_AXIS, MAX_AXIS)
    );
    assert_eq!(fit(usize::MAX, 1, usize::MAX), (MAX_AXIS, 1));
    assert_eq!(fit(usize::MAX, usize::MAX, 2), (2, 2));
    assert_eq!(fit(1, usize::MAX, 3), (1, 3));
    assert_eq!(fit(0, 0, 100), (1, 1));
    assert_eq!(fit(3000, 2000, 1500), (1500, 1000));
}

// ------------------------------------------------------------------ export

fn full(w: usize, h: usize) -> Crop {
    Crop {
        left: 0,
        top: 0,
        width: w,
        height: h,
    }
}

fn region(left: usize, top: usize, width: usize, height: usize) -> Region {
    Region {
        left,
        top,
        width,
        height,
    }
}

/// A frame whose photosites hold a value by channel, so every demosaiced
/// pixel is the same triple wherever it is.
fn by_channel(w: usize, h: usize, cfa: Cfa, values: [u16; 3]) -> Decoded {
    let mut samples = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            samples.push(values[cfa.at(x, y) as usize]);
        }
    }
    frame(w, h, samples)
}

#[test]
fn bilinear_keeps_the_sample_and_averages_each_other_channel() {
    // Constant per channel: every pixel, edges included, is the triple.
    let decoded = by_channel(6, 4, Cfa::RGGB, [100, 200, 300]);
    let source = Source {
        decoded: &decoded,
        cfa: Cfa::RGGB,
        crop: full(6, 4),
        black: 0,
        white: 1000,
    };
    let level = bilinear(&source, region(0, 0, 6, 4), 3).unwrap();
    assert_eq!((level.width, level.height), (6, 4));
    let scaled = |v: u32| (v * 65535 / 1000) as u16;
    for px in level.rgb.as_chunks::<3>().0 {
        assert_eq!(*px, [scaled(100), scaled(200), scaled(300)]);
    }
    // One bright green site at (1, 0) over zeros: its neighbours take it
    // in their green with the rounded mean over the neighbours they have,
    // the edge pixels fewer of them.
    let mut samples = vec![0u16; 16];
    samples[1] = 1000;
    let decoded = frame(4, 4, samples);
    let source = Source {
        decoded: &decoded,
        crop: full(4, 4),
        ..source
    };
    let level = bilinear(&source, region(0, 0, 4, 4), 1).unwrap();
    let at = |x: usize, y: usize| -> [u16; 3] {
        let i = (y * 4 + x) * 3;
        [level.rgb[i], level.rgb[i + 1], level.rgb[i + 2]]
    };
    // (0,0) is red: greens at (1,0) and (0,1), so (1000 + 0 + 1) / 2.
    assert_eq!(at(0, 0), [0, scaled(500), 0]);
    // (2,0) is red: greens at (1,0), (3,0) and (2,1), so (1000 + 1) / 3.
    assert_eq!(at(2, 0), [0, scaled(333), 0]);
    // (1,0) itself keeps its green; its reds (0,0), (2,0) and blue (1,1)
    // are zero.
    assert_eq!(at(1, 0), [0, scaled(1000), 0]);
    // (1,1) is blue: greens at (0,1), (2,1), (1,0), (1,2): 1000 / 4.
    assert_eq!(at(1, 1), [0, scaled(250), 0]);
    // (0,1) is green: its reds are (0,0), (0,2), its blues (1,1): none of
    // them the bright site, and its own green is zero.
    assert_eq!(at(0, 1), [0, 0, 0]);
    // Two rows down nothing sees it.
    assert_eq!(at(1, 2), [0, 0, 0]);
    assert_eq!(at(3, 3), [0, 0, 0]);
}

#[test]
fn bilinear_of_a_region_is_that_window_of_the_whole_and_reads_the_crop_origin() {
    // A varying frame under an offset crop, so the region's window and the
    // absolute CFA phase both show.
    let (w, h) = (12usize, 10usize);
    let samples: Vec<u16> = (0..w * h)
        .map(|i| ((i as u32 * 7919 + 13) % 2000) as u16)
        .collect();
    let decoded = frame(w, h, samples);
    let crop = Crop {
        left: 1,
        top: 1,
        width: 10,
        height: 8,
    };
    let source = Source {
        decoded: &decoded,
        cfa: Cfa::RGGB,
        crop,
        black: 10,
        white: 2010,
    };
    let whole = bilinear(&source, region(0, 0, 10, 8), 4).unwrap();
    let window = bilinear(&source, region(2, 3, 5, 4), 1).unwrap();
    assert_eq!((window.width, window.height), (5, 4));
    for y in 0..4 {
        let from = ((y + 3) * 10 + 2) * 3;
        assert_eq!(
            &window.rgb[y * 15..(y + 1) * 15],
            &whole.rgb[from..from + 15],
            "row {y}"
        );
    }
    // The crop's own origin is a blue site of the RGGB grid (1, 1), so the
    // whole's first pixel keeps its sample as blue, not red: the phase is
    // the sensor's, not the crop's.
    let b = u32::from(decoded.samples[w + 1]) - 10;
    assert_eq!(whole.rgb[2], (b * 65535 / 2000) as u16);
    // The whole on one thread and on many is the same.
    let one = bilinear(&source, region(0, 0, 10, 8), 1).unwrap();
    assert_eq!(one, whole);
}

#[test]
fn bilinear_refuses_bad_regions_levels_and_buffers() {
    let decoded = by_channel(8, 8, Cfa::RGGB, [1, 2, 3]);
    let source = Source {
        decoded: &decoded,
        cfa: Cfa::RGGB,
        crop: full(8, 8),
        black: 0,
        white: 100,
    };
    for (bad, why) in [
        (region(0, 0, 9, 8), "past the right"),
        (region(0, 1, 8, 8), "past the bottom"),
        (region(0, 0, 0, 8), "no width"),
        (region(0, 0, 8, 0), "no height"),
        (region(usize::MAX, 0, 1, 1), "overflowing left"),
    ] {
        assert_eq!(
            bilinear(&source, bad, 1).unwrap_err(),
            develop::Error::Crop,
            "{why}"
        );
    }
    let levels = Source {
        black: 100,
        ..source
    };
    assert_eq!(
        bilinear(&levels, region(0, 0, 8, 8), 1).unwrap_err(),
        develop::Error::Levels
    );
    let short = frame(8, 8, vec![0; 63]);
    let short = Source {
        decoded: &short,
        ..source
    };
    assert_eq!(
        bilinear(&short, region(0, 0, 8, 8), 1).unwrap_err(),
        develop::Error::Size
    );
    let crop = Source {
        crop: full(9, 8),
        ..source
    };
    assert_eq!(
        bilinear(&crop, region(0, 0, 8, 8), 1).unwrap_err(),
        develop::Error::Crop
    );
}

#[test]
fn export_geometry_maps_the_crop_through_the_orientation() {
    let decoded = by_channel(8, 6, Cfa::RGGB, [1, 2, 3]);
    let source = Source {
        decoded: &decoded,
        cfa: Cfa::RGGB,
        crop: full(8, 6),
        black: 0,
        white: 100,
    };
    assert_eq!(
        export_geometry(&source, None, 1).unwrap(),
        Export {
            region: region(0, 0, 8, 6),
            width: 8,
            height: 6,
            orientation: 1,
        }
    );
    assert_eq!(
        export_geometry(&source, None, 6).unwrap(),
        Export {
            region: region(0, 0, 8, 6),
            width: 6,
            height: 8,
            orientation: 6,
        }
    );
    let fractions = [0.25f32, 0.5, 0.5, 0.5];
    // Upright: x 2, y 3, 4 by 3.
    assert_eq!(
        export_geometry(&source, Some(fractions), 1).unwrap(),
        Export {
            region: region(2, 3, 4, 3),
            width: 4,
            height: 3,
            orientation: 1,
        }
    );
    // A quarter turn clockwise: the oriented axes are 6 by 8, so the crop
    // is x 2, y 4, 3 by 4 there, and lands at (4, 1), 4 by 3 in the sensor,
    // as level 2 maps it; the output is the crop's oriented 3 by 4.
    assert_eq!(
        export_geometry(&source, Some(fractions), 6).unwrap(),
        Export {
            region: region(4, 1, 4, 3),
            width: 3,
            height: 4,
            orientation: 6,
        }
    );
    // Half way round: the crop's far corner from the sensor's, 4 by 3 at
    // (2, 0).
    assert_eq!(
        export_geometry(&source, Some(fractions), 3).unwrap(),
        Export {
            region: region(2, 0, 4, 3),
            width: 4,
            height: 3,
            orientation: 3,
        }
    );
    // A quarter turn anticlockwise: the oriented crop x 2, y 4, 3 by 4
    // lands at (0, 2), 4 by 3.
    assert_eq!(
        export_geometry(&source, Some(fractions), 8).unwrap(),
        Export {
            region: region(0, 2, 4, 3),
            width: 3,
            height: 4,
            orientation: 8,
        }
    );
    assert_eq!(
        export_geometry(&source, Some([1.0, 0.0, 0.5, 0.5]), 1).unwrap_err(),
        develop::Error::Crop
    );
}

#[test]
fn export_bands_concatenate_to_the_whole_at_every_orientation() {
    // A frame varying on both axes, so a band taken from the wrong place or
    // turned the wrong way shows; the whole in one band is the oracle for
    // every band size, and the upright export turned by `orient` is the
    // oracle for each orientation, since the per-pixel pipeline commutes
    // with the turn.
    let (w, h) = (14usize, 10usize);
    let samples: Vec<u16> = (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            1100 + 40 * x as u16 + 60 * y as u16 + ((i * 31) % 17) as u16
        })
        .collect();
    let decoded = frame(w, h, samples);
    let source = Source {
        decoded: &decoded,
        cfa: Cfa::RGGB,
        crop: Crop {
            left: 1,
            top: 1,
            width: 12,
            height: 8,
        },
        black: 1008,
        white: 15892,
    };
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let params = Params {
        exposure: 2.5,
        contrast: None,
        threads: 3,
        look: None,
        look_intensity: 1.0,
        clarity: 0.0,
        clarity_base: None,
        lighting: 0.0,
        lighting_base: None,
    };
    let whole = |crop: Option<[f32; 4]>, orientation: u16| -> Rgb8 {
        let export = export_geometry(&source, crop, orientation).unwrap();
        export_band(
            &source,
            &export,
            0,
            export.height,
            color.daylight,
            &color,
            &transfer,
            &params,
        )
        .unwrap()
    };
    for crop in [None, Some([0.25f32, 0.125, 0.5, 0.75])] {
        let upright = whole(crop, 1);
        for orientation in [1u16, 3, 6, 8] {
            let export = export_geometry(&source, crop, orientation).unwrap();
            let expected = whole(crop, orientation);
            assert_eq!(
                (expected.width, expected.height),
                (export.width, export.height)
            );
            // Against the turned upright export, when the crop is turned
            // with it: the same region of the sensor either way only for
            // no crop, since a crop is fractions of the oriented image.
            if crop.is_none() {
                assert_eq!(
                    orient(upright.clone(), orientation),
                    expected,
                    "{orientation}"
                );
            }
            for rows in [1usize, 3, 8, 64] {
                let mut joined =
                    Rgb8::new(&IMAGE_RESERVATIONS, export.width, export.height).unwrap();
                joined.data.clear();
                let mut first = 0;
                while first < export.height {
                    let band = export_band(
                        &source,
                        &export,
                        first,
                        rows,
                        color.daylight,
                        &color,
                        &transfer,
                        &params,
                    )
                    .unwrap();
                    assert_eq!(band.width, export.width);
                    assert_eq!(band.height, rows.min(export.height - first));
                    joined.data.extend_from_slice(&band.data);
                    first += band.height;
                }
                assert_eq!(joined, expected, "orientation {orientation} rows {rows}");
            }
            // Past the end, and no rows, are refused.
            assert_eq!(
                export_band(
                    &source,
                    &export,
                    export.height,
                    1,
                    color.daylight,
                    &color,
                    &transfer,
                    &params
                )
                .unwrap_err(),
                develop::Error::Size
            );
            assert_eq!(
                export_band(
                    &source,
                    &export,
                    0,
                    0,
                    color.daylight,
                    &color,
                    &transfer,
                    &params
                )
                .unwrap_err(),
                develop::Error::Size
            );
        }
    }
    // An export whose axes disagree with its region, or whose region
    // leaves the crop, is refused before a band is selected: the fields
    // are public.
    let good = export_geometry(&source, None, 6).unwrap();
    let band = |export: &Export| {
        export_band(
            &source,
            export,
            0,
            2,
            color.daylight,
            &color,
            &transfer,
            &params,
        )
    };
    assert!(band(&good).is_ok());
    let mut lying = good;
    lying.height += 1;
    assert_eq!(band(&lying).unwrap_err(), develop::Error::Size);
    let mut swapped = good;
    swapped.orientation = 1;
    assert_eq!(band(&swapped).unwrap_err(), develop::Error::Size);
    let mut outside = good;
    outside.region.left = 9;
    assert_eq!(band(&outside).unwrap_err(), develop::Error::Crop);
    // The export is not flat: the ramp shows across it.
    let upright = whole(None, 1);
    assert!(upright.data.iter().any(|&v| v > 0));
    assert_ne!(upright.pixel(0, 0), upright.pixel(11, 7));
}

#[test]
fn the_extent_and_the_fit_zoom_follow_the_crop_and_the_orientation() {
    // The extent is the oriented crop at full resolution: two photosites a
    // level-1 pixel; the fit zoom is the lesser axis ratio, floored, and
    // half at most, since the fit never enlarges the half-resolution level
    // 1 however large the box.
    assert_eq!(extent(8, 6, None, 1), Some((16, 12)));
    assert_eq!(extent(8, 6, None, 3), Some((16, 12)));
    assert_eq!(extent(8, 6, None, 6), Some((12, 16)));
    assert_eq!(extent(8, 6, Some([0.25, 0.5, 0.5, 0.5]), 1), Some((8, 6)));
    assert_eq!(extent(8, 6, Some([0.25, 0.5, 0.5, 0.5]), 8), Some((6, 8)));
    assert_eq!(extent(8, 6, Some([1.0, 0.0, 0.5, 0.5]), 1), None);
    assert_eq!(extent(0, 6, None, 1), None);
    assert_eq!(fit_zoom((16, 12), 8, 6), 50);
    assert_eq!(fit_zoom((16, 12), 16, 12), 50);
    assert_eq!(fit_zoom((16, 12), 32, 12), 50);
    assert_eq!(fit_zoom((16, 12), 4, 4), 25);
    assert_eq!(fit_zoom((16, 12), 5, 6), 31);
    assert_eq!(fit_zoom((1000, 1000), 1, 1), 1);
    assert_eq!(fit_zoom((0, 0), 1, 1), 50);
    assert_eq!(ZOOM_STEPS, [25, HALF_ZOOM, 100]);
}

#[test]
fn a_viewport_holds_the_box_at_the_zoom_centred_and_clamped_to_the_crop() {
    let view =
        |percent, centre, bw, bh| viewport(8, 6, None, 1, zoom(percent, centre, bw, bh)).unwrap();
    // At half zoom level 1 is shown as it is: a 4x2 box is a 4x2 window
    // centred on the middle of the level, targeted at its own size.
    let middle = (CENTRE_UNIT / 2, CENTRE_UNIT / 2);
    assert_eq!(
        view(HALF_ZOOM, middle, 4, 2),
        Viewport {
            x0: 2,
            y0: 2,
            width: 4,
            height: 2,
            target: (4, 2),
            zoom: HALF_ZOOM,
        }
    );
    // At 100 the box holds half as many level-1 pixels, shown at twice
    // their size; at 25 twice as many, at half. The window is rounded up
    // and cut to the level, so a box wider than the level at the zoom
    // shows the whole axis; the target is never more than the box, so an
    // odd box at 100 has its odd size, not the rounded-up window's.
    assert_eq!(
        view(100, middle, 4, 2),
        Viewport {
            x0: 3,
            y0: 3,
            width: 2,
            height: 1,
            target: (4, 2),
            zoom: 100,
        }
    );
    assert_eq!(
        view(25, middle, 4, 2),
        Viewport {
            x0: 0,
            y0: 1,
            width: 8,
            height: 4,
            target: (4, 2),
            zoom: 25,
        }
    );
    assert_eq!(view(100, middle, 5, 3).target, (5, 3));
    // At 25 the level's whole width (8, at half) is under the 5 box.
    assert_eq!(view(25, middle, 5, 3).target, (4, 3));
    assert_eq!(view(25, middle, 3, 3).target, (3, 3));
    assert_eq!(view(25, middle, 40, 30), view(25, middle, 16, 12));
    // Turned, the target follows the window's axes, cut by the box's.
    let turned = viewport(8, 6, None, 6, zoom(100, middle, 3, 5)).unwrap();
    assert_eq!((turned.width, turned.height), (3, 2));
    assert_eq!(turned.target, (5, 3));
    // The centre is moved inside the level, and past the unit clamped.
    assert_eq!(
        (
            view(HALF_ZOOM, (0, 0), 4, 2).x0,
            view(HALF_ZOOM, (0, 0), 4, 2).y0
        ),
        (0, 0)
    );
    let far = view(HALF_ZOOM, (CENTRE_UNIT, CENTRE_UNIT), 4, 2);
    assert_eq!((far.x0, far.y0), (4, 4));
    assert_eq!(
        view(HALF_ZOOM, (CENTRE_UNIT * 3, CENTRE_UNIT * 3), 4, 2),
        far
    );
    assert_eq!(view(HALF_ZOOM, (CENTRE_UNIT / 4, 0), 4, 2).x0, 0);
    assert_eq!(view(HALF_ZOOM, (CENTRE_UNIT * 3 / 8, 0), 4, 2).x0, 1);
    // A crop bounds the window as the level does, from the crop's origin.
    let cropped = viewport(
        8,
        6,
        Some([0.25, 0.5, 0.5, 0.5]),
        1,
        zoom(HALF_ZOOM, (0, 0), 40, 40),
    );
    assert_eq!(
        cropped.unwrap(),
        Viewport {
            x0: 2,
            y0: 3,
            width: 4,
            height: 3,
            target: (4, 3),
            zoom: HALF_ZOOM,
        }
    );
    // Refused: a zoom of zero or past the ladder, an empty box, a
    // degenerate crop or a bad level.
    for bad in [
        viewport(8, 6, None, 1, zoom(0, middle, 4, 2)),
        viewport(8, 6, None, 1, zoom(101, middle, 4, 2)),
        viewport(8, 6, None, 1, zoom(HALF_ZOOM, middle, 0, 2)),
        viewport(8, 6, None, 1, zoom(HALF_ZOOM, middle, 4, 0)),
        viewport(0, 6, None, 1, zoom(HALF_ZOOM, middle, 4, 2)),
    ] {
        assert_eq!(bad.unwrap_err(), develop::Error::Size);
    }
    assert_eq!(
        viewport(
            8,
            6,
            Some([1.0, 0.0, 0.5, 0.5]),
            1,
            zoom(HALF_ZOOM, middle, 4, 2)
        )
        .unwrap_err(),
        develop::Error::Crop
    );
}

#[test]
fn a_zoomed_level2_is_that_window_of_the_whole_at_every_orientation() {
    // At half zoom the window is level 1 as it is, so the zoomed level 2
    // must equal the same rectangle cut from the whole frame's level 2 at
    // a long edge past it (nothing resampled), after the orientation:
    // this pins the viewport's inverse mapping against the orient it
    // inverts, for the whole level and for a crop, and the window in the
    // oriented image is where the centre says.
    let (w, h) = (8usize, 6usize);
    let mut pixels = Vec::new();
    for y in 0..h {
        for x in 0..w {
            pixels.push([
                0.1 + 0.02 * x as f32 + 0.13 * y as f32,
                0.5 - 0.01 * x as f32,
                0.03 * y as f32,
            ]);
        }
    }
    let level1 = level1_of(&pixels, w, h);
    for crop in [None, Some([0.25f32, 0.5, 0.5, 0.5])] {
        for orientation in [1u16, 3, 6, 8] {
            let whole = level2(&level1, crop, 100, orientation, 2).unwrap();
            // A box of 3x2 at the far corner: the window ends at the
            // oriented crop's far edges, where every arm's arithmetic shows.
            let (bw, bh) = (3usize, 2usize);
            let far = (CENTRE_UNIT, CENTRE_UNIT);
            let view = viewport(w, h, crop, orientation, zoom(HALF_ZOOM, far, bw, bh)).unwrap();
            let zoomed = zoom_level2(&level1, view, orientation, 3).unwrap();
            let (vw, vh) = (bw.min(whole.width), bh.min(whole.height));
            assert_eq!(
                (zoomed.width, zoomed.height),
                (vw, vh),
                "{crop:?} {orientation}"
            );
            let (ox, oy) = (whole.width - vw, whole.height - vh);
            let mut want = Vec::with_capacity(vw * vh * 3);
            for row in oy..oy + vh {
                let start = (row * whole.width + ox) * 3;
                want.extend_from_slice(&whole.rgb[start..start + vw * 3]);
            }
            assert_eq!(zoomed.rgb, want, "{crop:?} orientation {orientation}");
        }
    }
    // A level whose buffer is not its size, or a window past it, is refused.
    let short = Level1 {
        width: 8,
        height: 6,
        rgb: vec![0; 10],
    };
    let view = viewport(8, 6, None, 1, zoom(HALF_ZOOM, (0, 0), 4, 2)).unwrap();
    assert_eq!(
        zoom_level2(&short, view, 1, 1).unwrap_err(),
        develop::Error::Size
    );
    let past = Viewport { x0: 6, ..view };
    assert_eq!(
        zoom_level2(&level1, past, 1, 1).unwrap_err(),
        develop::Error::Crop
    );
}

#[test]
fn a_zoom_past_half_reads_the_photosites_through_the_bilinear_demosaic() {
    // At 100 the window is doubled onto the sensor crop and demosaiced
    // bilinearly: the level 2 is that region's bilinear level 1 as f32,
    // oriented, since the target is the region's own size. The frame
    // varies so the region's place shows.
    let (w, h) = (12usize, 10usize);
    let samples: Vec<u16> = (0..w * h)
        .map(|i| ((i as u32 * 7919 + 13) % 2000) as u16)
        .collect();
    let decoded = frame(w, h, samples);
    let source = Source {
        decoded: &decoded,
        cfa: Cfa::RGGB,
        crop: full(w, h),
        black: 10,
        white: 2010,
    };
    // Level 1 is 6x5; a 4x2 box at 100 is a 2x1 window of it, centred.
    let view = viewport(
        6,
        5,
        None,
        1,
        zoom(100, (CENTRE_UNIT / 2, CENTRE_UNIT / 2), 4, 2),
    )
    .unwrap();
    assert_eq!((view.x0, view.y0, view.width, view.height), (2, 2, 2, 1));
    assert_eq!(view.target, (4, 2));
    let direct = bilinear(&source, region(4, 4, 4, 2), 1).unwrap();
    let want: Vec<f32> = direct.rgb.iter().map(|v| f32::from(*v) / 65535.0).collect();
    for orientation in [1u16, 6] {
        let zoomed = zoom_level2_full(&source, view, orientation, 2).unwrap();
        let expect = orient_f32(&want, 4, 2, orientation);
        assert_eq!(
            (zoomed.width, zoomed.height),
            (expect.1, expect.2),
            "{orientation}"
        );
        assert_eq!(zoomed.rgb, expect.0, "orientation {orientation}");
    }
    // An odd box at 100 is that many photosites exactly, not the doubled
    // window's even count: the region is cut to the target.
    let odd = viewport(
        6,
        5,
        None,
        1,
        zoom(100, (CENTRE_UNIT / 2, CENTRE_UNIT / 2), 5, 3),
    )
    .unwrap();
    assert_eq!((odd.width, odd.height, odd.target), (3, 2, (5, 3)));
    let direct = bilinear(&source, region(odd.x0 * 2, odd.y0 * 2, 5, 3), 1).unwrap();
    let want: Vec<f32> = direct.rgb.iter().map(|v| f32::from(*v) / 65535.0).collect();
    let zoomed = zoom_level2_full(&source, odd, 1, 2).unwrap();
    assert_eq!((zoomed.width, zoomed.height), (5, 3));
    assert_eq!(zoomed.rgb, want);
    // A window past the crop is refused by the demosaic.
    let past = Viewport { x0: 5, ..view };
    assert_eq!(
        zoom_level2_full(&source, past, 1, 1).unwrap_err(),
        develop::Error::Crop
    );
}

/// An interleaved f32 image turned by `orientation`, through the public
/// `orient` on an 8-bit stand-in of its indices.
fn orient_f32(rgb: &[f32], w: usize, h: usize, orientation: u16) -> (Vec<f32>, usize, usize) {
    // Each pixel's index rides in the red byte; the turned image says
    // where each source pixel went.
    let index = Rgb8 {
        width: w,
        height: h,
        data: (0..w * h).flat_map(|i| [i as u8, 0, 0]).collect(),
    };
    let turned = orient(index, orientation);
    let mut out = Vec::with_capacity(rgb.len());
    for i in 0..turned.width * turned.height {
        let from = usize::from(turned.data[i * 3]);
        out.extend_from_slice(&rgb[from * 3..from * 3 + 3]);
    }
    (out, turned.width, turned.height)
}

// ----------------------------------------------------------------- clarity

/// A frame of midtones with a fine texture over a broad ramp, neutral
/// under the daylight balance: what clarity raises or smooths.
fn textured(w: usize, h: usize, wb: [f32; 3]) -> Level1 {
    let mut pixels = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let texture = if (x / 2 + y / 2) % 2 == 0 { 1.25 } else { 0.8 };
            let v = 0.12 * texture * (1.0 + x as f32 / w as f32);
            pixels.push([v / wb[0], v / wb[1], v / wb[2]]);
        }
    }
    level1_of(&pixels, w, h)
}

fn clarity_params(clarity: f32) -> Params<'static> {
    Params {
        exposure: 0.0,
        contrast: None,
        threads: 3,
        look: None,
        look_intensity: 1.0,
        clarity,
        clarity_base: None,
        lighting: 0.0,
        lighting_base: None,
    }
}

/// The mean and the mean absolute step between horizontal neighbours of
/// an 8-bit image's green: its level and its local contrast.
fn level_and_texture(image: &Rgb8) -> (f32, f32) {
    let green: Vec<f32> = image.data.chunks(3).map(|p| f32::from(p[1])).collect();
    let mean = green.iter().sum::<f32>() / green.len() as f32;
    let mut steps = 0.0;
    let mut count = 0;
    for row in green.chunks(image.width) {
        for pair in row.windows(2) {
            steps += (pair[1] - pair[0]).abs();
            count += 1;
        }
    }
    (mean, steps / count as f32)
}

#[test]
fn clarity_raises_and_smooths_local_contrast_about_the_blurred_frame() {
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let wb = color.daylight;
    let level1 = textured(64, 48, wb);
    let whole = level2(&level1, None, 64, 1, 3).unwrap();
    let render = |clarity: f32| level3(&whole, wb, &color, &transfer, &clarity_params(clarity));
    let plain = render(0.0).unwrap();
    // None, or NaN, is the plain frame.
    assert_eq!(render(f32::NAN).unwrap(), plain);
    let (level, texture) = level_and_texture(&plain);
    let (up_level, up) = level_and_texture(&render(1.0).unwrap());
    let (down_level, down) = level_and_texture(&render(-1.0).unwrap());
    assert!(up > texture * 1.2, "{up} {texture}");
    assert!(down < texture * 0.8, "{down} {texture}");
    // About the blur: the frame's level is held.
    assert!(close(up_level, level, 3.0), "{up_level} {level}");
    assert!(close(down_level, level, 3.0), "{down_level} {level}");
    // Amounts past one are held to it.
    assert_eq!(render(3.0).unwrap(), render(1.0).unwrap());
    // A map that is not finite leaves every pixel as it was.
    for bad in [f32::NAN, f32::INFINITY] {
        let map = ClarityMap {
            width: 2,
            height: 2,
            p: vec![bad; 4],
        };
        let based = Params {
            clarity_base: Some(ClarityBase {
                map: &map,
                frame: [0.0, 0.0, 1.0, 1.0],
            }),
            ..clarity_params(1.0)
        };
        assert_eq!(
            level3(&whole, wb, &color, &transfer, &based).unwrap(),
            plain
        );
    }
    // A flat frame has no local contrast to move.
    let flat = level1_of(
        &vec![[0.2 / wb[0], 0.2 / wb[1], 0.2 / wb[2]]; 40 * 30],
        40,
        30,
    );
    let flat = level2(&flat, None, 40, 1, 3).unwrap();
    let flat_plain = level3(&flat, wb, &color, &transfer, &clarity_params(0.0)).unwrap();
    for clarity in [-1.0, 1.0] {
        let moved = level3(&flat, wb, &color, &transfer, &clarity_params(clarity)).unwrap();
        assert!(moved
            .data
            .iter()
            .zip(&flat_plain.data)
            .all(|(a, b)| a.abs_diff(*b) <= 1));
    }
}

#[test]
fn a_zoom_and_an_export_band_read_the_whole_frames_clarity() {
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let wb = color.daylight;
    let (w, h) = (48usize, 36usize);
    let level1 = textured(w, h, wb);
    // At half zoom the window is level 1 as it is, so with the whole
    // frame's map it must develop to that window of the whole frame
    // developed at its own size, which makes its own map from the same
    // pixels (both under `CLARITY_EDGE`).
    let params = clarity_params(0.8);
    for (crop, orientation) in [1u16, 3, 6, 8]
        .into_iter()
        .flat_map(|o| [(None, o), (Some([0.25f32, 0.125, 0.5, 0.75]), o)])
    {
        let whole = level2(&level1, crop, 100, orientation, 2).unwrap();
        let fit = level3(&whole, wb, &color, &transfer, &params).unwrap();
        let map = frame_base(&level1, crop, orientation, wb, &color, &params)
            .unwrap()
            .clarity
            .unwrap();
        let (bw, bh) = (10usize, 8usize);
        let centre = (CENTRE_UNIT / 3, CENTRE_UNIT * 2 / 3);
        let (view, frame) =
            viewport_framed(w, h, crop, orientation, zoom(HALF_ZOOM, centre, bw, bh)).unwrap();
        assert_eq!(
            viewport(w, h, crop, orientation, zoom(HALF_ZOOM, centre, bw, bh)).unwrap(),
            view
        );
        let zoomed = zoom_level2(&level1, view, orientation, 2).unwrap();
        let based = Params {
            clarity_base: Some(ClarityBase { map: &map, frame }),
            ..params
        };
        let shown = level3(&zoomed, wb, &color, &transfer, &based).unwrap();
        let ox = (frame[0] * whole.width as f32).round() as usize;
        let oy = (frame[1] * whole.height as f32).round() as usize;
        assert_eq!((shown.width, shown.height), (bw, bh));
        for y in 0..bh {
            for x in 0..bw {
                let (a, b) = (
                    shown.pixel(x, y).unwrap(),
                    fit.pixel(ox + x, oy + y).unwrap(),
                );
                assert!(
                    a.iter().zip(&b).all(|(a, b)| a.abs_diff(*b) <= 1),
                    "{crop:?} {orientation} {x} {y} {a:?} {b:?}"
                );
            }
        }
        // Without the base the zoom would blur its own window instead.
        let alone = level3(&zoomed, wb, &color, &transfer, &params).unwrap();
        assert_ne!(alone, shown);
    }

    // An export band reads the map at its rows: the bands concatenate to
    // the whole in one band. A map that differs down the frame shows a
    // band reading the wrong rows.
    let (sw, sh) = (14usize, 10usize);
    let samples: Vec<u16> = (0..sw * sh)
        .map(|i| 1100 + 300 * ((i % sw / 2 + i / sw / 2) % 2) as u16)
        .collect();
    let decoded = frame(sw, sh, samples);
    let source = Source {
        decoded: &decoded,
        cfa: Cfa::RGGB,
        crop: Crop {
            left: 1,
            top: 1,
            width: 12,
            height: 8,
        },
        black: 1008,
        white: 15892,
    };
    let export = export_geometry(&source, None, 1).unwrap();
    let ramp = ClarityMap {
        width: 4,
        height: 4,
        p: (0..16).map(|i| 0.1 * (i / 4) as f32).collect(),
    };
    let params = Params {
        exposure: 2.5,
        ..clarity_params(1.0)
    };
    let band = |first: usize, rows: usize, params: &Params<'_>| {
        export_band(
            &source,
            &export,
            first,
            rows,
            color.daylight,
            &color,
            &transfer,
            params,
        )
    };
    // Clarity on part of the frame needs the whole frame's map.
    assert_eq!(
        band(0, export.height, &params).unwrap_err(),
        develop::Error::Clarity
    );
    assert!(band(0, export.height, &clarity_params(0.0)).is_ok());
    let based = Params {
        clarity_base: Some(ClarityBase {
            map: &ramp,
            frame: [0.0, 0.0, 1.0, 1.0],
        }),
        ..params
    };
    let one = band(0, export.height, &based).unwrap();
    for size in [1usize, 2, 3] {
        let mut data = Vec::new();
        let mut first = 0;
        while first < export.height {
            let rows = size.min(export.height - first);
            data.extend(band(first, rows, &based).unwrap().data);
            first += rows;
        }
        assert_eq!(data, one.data, "{size}");
    }
    let plain = band(0, export.height, &clarity_params(0.0)).unwrap();
    assert_ne!(one.data, plain.data);
}

// ---------------------------------------------------------------- lighting

fn lighting_params(lighting: f32) -> Params<'static> {
    Params {
        lighting,
        ..clarity_params(0.0)
    }
}

/// A backlit frame: a dark left part (a face against the light, with a
/// fine texture) beside a bright right part (the sky), split at column
/// `w / 2`, neutral under the daylight balance.
fn backlit(w: usize, h: usize, wb: [f32; 3]) -> Level1 {
    let mut pixels = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let v = if x < w / 2 {
                0.02 * if (x / 2 + y / 2) % 2 == 0 { 1.2 } else { 0.85 }
            } else {
                0.45
            };
            pixels.push([v / wb[0], v / wb[1], v / wb[2]]);
        }
    }
    level1_of(&pixels, w, h)
}

/// The mean green of an 8-bit image's columns `from..to`.
fn columns_green(image: &Rgb8, from: usize, to: usize) -> f32 {
    let mut sum = 0.0;
    let mut count = 0.0;
    for y in 0..image.height {
        for x in from..to {
            sum += f32::from(image.pixel(x, y).unwrap()[1]);
            count += 1.0;
        }
    }
    sum / count
}

#[test]
fn lighting_lifts_the_dark_part_to_its_edge_and_holds_the_bright() {
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let wb = color.daylight;
    let (w, h) = (96usize, 64usize);
    let whole = level2(&backlit(w, h, wb), None, w, 1, 3).unwrap();
    let render = |params: &Params<'_>| level3(&whole, wb, &color, &transfer, params).unwrap();
    let plain = render(&lighting_params(0.0));
    let lit = render(&lighting_params(1.0));
    // None, or NaN, is the plain frame; past one is held to it.
    assert_eq!(render(&lighting_params(f32::NAN)), plain);
    assert_eq!(render(&lighting_params(4.0)), lit);
    // The dark part is lifted well, near its edge as far from it: the
    // light follows the edge rather than mixing the sky in.
    let (dark, near_dark) = (columns_green(&plain, 4, 36), columns_green(&plain, 44, 48));
    let (lifted, near_lifted) = (columns_green(&lit, 4, 36), columns_green(&lit, 44, 48));
    assert!(lifted > dark + 25.0, "{lifted} {dark}");
    assert!(
        near_lifted - near_dark > 0.75 * (lifted - dark),
        "{near_lifted} {near_dark} {lifted} {dark}"
    );
    // The sky, near the edge as far from it, is held: no halo.
    for (from, to) in [(48, 52), (60, 92)] {
        let (sky, lit_sky) = (
            columns_green(&plain, from, to),
            columns_green(&lit, from, to),
        );
        assert!(close(lit_sky, sky, 3.0), "{from} {lit_sky} {sky}");
    }
    // The face's texture is lifted with it, not flattened: its local
    // contrast in the 8-bit image grows with its level.
    let texture = |image: &Rgb8| {
        let row: Vec<f32> = (4..36)
            .map(|x| f32::from(image.pixel(x, 20).unwrap()[1]))
            .collect();
        row.windows(2).map(|p| (p[1] - p[0]).abs()).sum::<f32>()
    };
    assert!(
        texture(&lit) > texture(&plain),
        "{} {}",
        texture(&lit),
        texture(&plain)
    );
    // Below zero the dark part is deepened.
    let deep = render(&lighting_params(-1.0));
    assert!(columns_green(&deep, 4, 36) < dark - 5.0);
    // Two stops over, the sky the exposure blew is held back under
    // white.
    let over = |lighting| Params {
        exposure: 2.0,
        ..lighting_params(lighting)
    };
    let (sky, held) = (
        columns_green(&render(&over(0.0)), 60, 92),
        columns_green(&render(&over(1.0)), 60, 92),
    );
    assert_eq!(sky, 255.0);
    assert!(held < 245.0 && held > 150.0, "{held}");
    // A map that is not finite leaves every pixel as it was.
    for bad in [f32::NAN, f32::INFINITY] {
        let map = LightingMap {
            width: 2,
            height: 2,
            a: vec![bad; 4],
            b: vec![0.0; 4],
        };
        let based = Params {
            lighting_base: Some(LightingBase {
                map: &map,
                frame: [0.0, 0.0, 1.0, 1.0],
            }),
            ..lighting_params(1.0)
        };
        assert_eq!(render(&based), plain);
    }
}

/// The ends: white stays white, at no exposure and at the camera's
/// white past it, black stays black, a highlight in a dark
/// neighbourhood (a catchlight) is lifted short of white rather than
/// blown, and the lift's anchor is middle grey.
#[test]
fn lighting_keeps_white_black_and_a_small_highlight() {
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let wb = color.daylight;
    assert!((LIGHTING_ANCHOR - td_photo::color::MIDDLE_GREY.log2()).abs() < 1e-3);
    let (w, h) = (64usize, 48usize);
    // A dark field with a 1-pixel highlight, a white block and a black
    // block.
    let mut pixels = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let v = match (x, y) {
                (20, 20) => 0.5,
                (x, _) if x >= 48 => 1.0,
                (x, y) if x < 8 && y < 8 => 0.0,
                _ => 0.01,
            };
            pixels.push([v / wb[0], v / wb[1], v / wb[2]]);
        }
    }
    let whole = level2(&level1_of(&pixels, w, h), None, w, 1, 3).unwrap();
    for exposure in [0.0f32, 2.0] {
        let params = |lighting| Params {
            exposure,
            ..lighting_params(lighting)
        };
        let plain = level3(&whole, wb, &color, &transfer, &params(0.0)).unwrap();
        let lit = level3(&whole, wb, &color, &transfer, &params(1.0)).unwrap();
        let green = |image: &Rgb8, x, y| image.pixel(x, y).unwrap()[1];
        assert_eq!(green(&lit, 56, 24), 255, "{exposure}");
        assert_eq!(green(&lit, 2, 2), 0, "{exposure}");
        assert!(green(&lit, 30, 30) > green(&plain, 30, 30), "{exposure}");
        if exposure == 0.0 {
            let (spot, was) = (green(&lit, 20, 20), green(&plain, 20, 20));
            assert!(spot > was && spot < 250, "{spot} {was}");
        }
    }
}

#[test]
fn a_zoom_and_an_export_band_read_the_whole_frames_lighting() {
    let color = camera_color(&z8().xyz_to_cam).unwrap();
    let transfer = Transfer::srgb();
    let wb = color.daylight;
    let (w, h) = (48usize, 36usize);
    let level1 = backlit(w, h, wb);
    // With clarity too, whose map the lighting lights first: the half
    // zoom given both whole-frame maps is that window of the fit.
    let params = Params {
        clarity: 0.5,
        ..lighting_params(0.8)
    };
    for (crop, orientation) in [1u16, 3, 6, 8]
        .into_iter()
        .flat_map(|o| [(None, o), (Some([0.25f32, 0.125, 0.5, 0.75]), o)])
    {
        let whole = level2(&level1, crop, 100, orientation, 2).unwrap();
        let fit = level3(&whole, wb, &color, &transfer, &params).unwrap();
        let maps = frame_base(&level1, crop, orientation, wb, &color, &params).unwrap();
        let (clarity, lighting) = (maps.clarity.unwrap(), maps.lighting.unwrap());
        let (bw, bh) = (10usize, 8usize);
        let centre = (CENTRE_UNIT / 2, CENTRE_UNIT / 2);
        let (view, frame) =
            viewport_framed(w, h, crop, orientation, zoom(HALF_ZOOM, centre, bw, bh)).unwrap();
        let zoomed = zoom_level2(&level1, view, orientation, 2).unwrap();
        let based = Params {
            clarity_base: Some(ClarityBase {
                map: &clarity,
                frame,
            }),
            lighting_base: Some(LightingBase {
                map: &lighting,
                frame,
            }),
            ..params
        };
        let shown = level3(&zoomed, wb, &color, &transfer, &based).unwrap();
        let ox = (frame[0] * whole.width as f32).round() as usize;
        let oy = (frame[1] * whole.height as f32).round() as usize;
        for y in 0..bh {
            for x in 0..bw {
                let (a, b) = (
                    shown.pixel(x, y).unwrap(),
                    fit.pixel(ox + x, oy + y).unwrap(),
                );
                assert!(
                    a.iter().zip(&b).all(|(a, b)| a.abs_diff(*b) <= 1),
                    "{crop:?} {orientation} {x} {y} {a:?} {b:?}"
                );
            }
        }
        // Without the lighting's base the zoom lights its own window.
        let alone = Params {
            lighting_base: None,
            ..based
        };
        assert_ne!(
            level3(&zoomed, wb, &color, &transfer, &alone).unwrap(),
            shown
        );
    }

    // An export band reads the lighting map at its rows.
    let (sw, sh) = (14usize, 10usize);
    let decoded = frame(sw, sh, vec![1400; sw * sh]);
    let source = Source {
        decoded: &decoded,
        cfa: Cfa::RGGB,
        crop: Crop {
            left: 1,
            top: 1,
            width: 12,
            height: 8,
        },
        black: 1008,
        white: 15892,
    };
    let export = export_geometry(&source, None, 1).unwrap();
    // A light that darkens down the frame, so each band's lift differs.
    let ramp = LightingMap {
        width: 4,
        height: 4,
        a: vec![0.0; 16],
        b: (0..16).map(|i| -2.0 - (i / 4) as f32).collect(),
    };
    let band = |first: usize, rows: usize, params: &Params<'_>| {
        export_band(
            &source,
            &export,
            first,
            rows,
            color.daylight,
            &color,
            &transfer,
            params,
        )
    };
    assert_eq!(
        band(0, export.height, &lighting_params(1.0)).unwrap_err(),
        develop::Error::Lighting
    );
    let based = Params {
        lighting_base: Some(LightingBase {
            map: &ramp,
            frame: [0.0, 0.0, 1.0, 1.0],
        }),
        ..lighting_params(1.0)
    };
    let one = band(0, export.height, &based).unwrap();
    for size in [1usize, 2, 3] {
        let mut data = Vec::new();
        let mut first = 0;
        while first < export.height {
            let rows = size.min(export.height - first);
            data.extend(band(first, rows, &based).unwrap().data);
            first += rows;
        }
        assert_eq!(data, one.data, "{size}");
    }
    let plain = band(0, export.height, &lighting_params(0.0)).unwrap();
    assert_ne!(one.data, plain.data);
}
