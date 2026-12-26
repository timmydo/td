#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use td_alloc::Alloc;
use td_webp::{vp8_header, Error, Header, Rgba8, Vp8Decoder};

static UNLIMITED: Alloc = Alloc::UNLIMITED;

// FNV-1a of each displayed frame from the independent YUV oracle.
// See fixtures/README.md for source and conversion.
const DISPLAYED: &[u64] = &[
    0x6f69063b0ab4118f,
    0x005aa98d5bb60a72,
    0xee6b70e394e85b96,
    0xed1abd562678cbfa,
    0x44f7fc27b5e82de2,
    0x1b30374debf93f54,
    0xec6fb3ab71899a6a,
    0x4ccd416dc941ca2d,
    0x061ca987a1d8f6d2,
    0xa825e81335dad2e3,
    0x766e813a3f39464a,
    0x1c8d97b715387d57,
    0xc37aa1e79c699fa8,
    0x28eaf61cb32503af,
    0x7db84d67a6ba58d9,
    0xb60a22e6d3f5c1cc,
    0x2e6cb3704a7b54fa,
    0x7dbe28de6092e695,
    0x87ca9089f90c97fa,
    0x2d9c2c21bbcb99e7,
    0xc4ea54ab5105aac3,
    0x62ba91c2550ad309,
    0xe71d1a4599090cd1,
    0xa0fdb84060abff60,
    0x639ed0853093c5f7,
    0x2099017f899f0cb7,
    0x645154df013b9f1a,
    0xa2227ae34fbe6432,
    0x7ce741f2e8895a85,
    0xebe056f5095b5b10,
    0x3265ba7d1d290b61,
    0xb4200ddf35cf7bd7,
    0x10b9b718a7bc5957,
    0xf593c76d1b151eda,
    0x6169adfcb9eafffb,
    0x6168f8254b078942,
];

fn packets() -> impl Iterator<Item = &'static [u8]> {
    let mut bytes = &include_bytes!("fixtures/slide.ivf")[32..];
    core::iter::from_fn(move || {
        if bytes.is_empty() {
            return None;
        }
        let len = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let packet = &bytes[12..12 + len];
        bytes = &bytes[12 + len..];
        Some(packet)
    })
}
fn checksum(frame: &Rgba8) -> u64 {
    assert_eq!(
        (frame.width, frame.height, frame.data.len()),
        (64, 48, 64 * 48 * 4)
    );
    frame.data.iter().fold(0xcbf29ce484222325, |sum, &byte| {
        (sum ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

#[test]
fn moving_square_matches_ffmpeg_with_invisible_references() {
    let mut decoder = Vp8Decoder::default();
    for _ in 0..2 {
        let mut shown = 0;
        let mut hidden = Vec::new();
        for (i, packet) in packets().enumerate() {
            if i == 0 {
                assert_eq!(
                    vp8_header(packet),
                    Ok(Header {
                        width: 64,
                        height: 48
                    })
                );
            } else {
                assert!(vp8_header(packet).is_err());
            }
            match decoder.decode(&UNLIMITED, packet).unwrap() {
                Some(image) => {
                    assert_eq!(checksum(&image), DISPLAYED[shown], "packet {i}");
                    shown += 1;
                }
                None => hidden.push(i),
            }
        }
        assert_eq!(shown, DISPLAYED.len());
        assert_eq!(hidden, [1, 14]);
    }
}

#[test]
fn admission_failures_and_truncation_allow_retry() {
    let mut decoder = Vp8Decoder::default();
    let mut packets = packets();
    let key = packets.next().unwrap();
    let invisible = packets.next().unwrap();
    let visible = packets.next().unwrap();
    assert_eq!(decoder.decode(&UNLIMITED, visible), Err(Error::Bitstream));
    for packet in [key, invisible, visible] {
        for n in 0..packet.len() / 2 {
            assert!(decoder.decode(&UNLIMITED, &packet[..n]).is_err());
        }
        let mut attempts = 0;
        let image = loop {
            match decoder.decode(&Alloc::new(attempts), packet) {
                Err(Error::Allocation) if attempts < 16 => attempts += 1,
                result => break result.unwrap(),
            }
        };
        assert!(attempts > 0);
        if packet == invisible {
            assert!(image.is_none());
        } else {
            let index = usize::from(packet == visible);
            assert_eq!(checksum(&image.unwrap()), DISPLAYED[index]);
        }
    }
    let mut reserved = visible.to_vec();
    reserved[0] |= 8;
    assert_eq!(
        decoder.decode(&UNLIMITED, &reserved),
        Err(Error::Unsupported)
    );
    let smaller = &include_bytes!("fixtures/single-lossy.webp")[20..];
    let image = decoder.decode(&UNLIMITED, smaller).unwrap().unwrap();
    assert_eq!((image.width, image.height), (1, 1));
}

#[test]
fn mutated_interframes_stay_bounded() {
    let mut packets = packets();
    let key = packets.next().unwrap();
    let inter = packets.next().unwrap();
    let mut decoder = Vp8Decoder::default();
    for offset in 1..inter.len() {
        decoder.decode(&UNLIMITED, key).unwrap();
        let mut mutated = inter.to_vec();
        mutated[offset] ^= 0x55;
        if let Ok(image) = decoder.decode(&UNLIMITED, &mutated) {
            assert!(image.is_none());
        }
    }
}

#[test]
fn retained_display_survives_decoding_ahead_and_dimension_changes() {
    let mut decoder = Vp8Decoder::default();
    let mut packets = packets();
    assert!(decoder.retained_yuv_row(0).is_none());
    assert!(decoder
        .advance(&UNLIMITED, packets.next().unwrap())
        .unwrap());
    let (y, u, v) = decoder.yuv_row(47).unwrap();
    let saved = (y.to_vec(), u.to_vec(), v.to_vec());
    let address = y.as_ptr();
    decoder.retain_display();
    let smaller = &include_bytes!("fixtures/single-lossy.webp")[20..];
    for packet in packets.chain([smaller]) {
        decoder.advance(&UNLIMITED, packet).unwrap();
        let row = decoder.retained_yuv_row(47).unwrap();
        assert_eq!(row.0.as_ptr(), address);
        assert_eq!(
            row,
            (saved.0.as_slice(), saved.1.as_slice(), saved.2.as_slice())
        );
        assert!(decoder.retained_yuv_row(48).is_none());
    }
    decoder.retain_display();
    assert_eq!(decoder.retained_yuv_row(0).unwrap().0.len(), 1);
    assert!(decoder.retained_yuv_row(1).is_none());
    assert!(decoder.advance(&UNLIMITED, &[]).is_err());
    assert!(decoder.yuv_row(0).is_none());
    assert!(decoder.retained_yuv_row(0).is_some());
    decoder.retain_display();
    assert!(decoder.retained_yuv_row(0).is_none());
}

#[test]
fn planar_display_lifetime_padding_and_reference_updates() {
    let mut planar = Vp8Decoder::default();
    let mut rgb = Vp8Decoder::default();
    assert!(planar.yuv_row(0).is_none());
    for packet in packets().chain([&include_bytes!("fixtures/single-lossy.webp")[20..]]) {
        let image = rgb.decode(&UNLIMITED, packet).unwrap();
        assert_eq!(planar.advance(&UNLIMITED, packet), Ok(image.is_some()));
        let Some(image) = image else {
            assert!(planar.yuv_row(0).is_none());
            continue;
        };
        for row in 0..image.height {
            let (y, u, v) = planar.yuv_row(row).unwrap();
            assert_eq!(
                (y.len(), u.len(), v.len()),
                (
                    image.width,
                    image.width.div_ceil(2),
                    image.width.div_ceil(2)
                )
            );
            for (x, &level) in y.iter().enumerate() {
                let l = 298 * (i32::from(level) - 16) + 128;
                let (u, v) = (i32::from(u[x / 2]) - 128, i32::from(v[x / 2]) - 128);
                let at = 4 * (row * image.width + x);
                let byte = |value: i32| (value >> 8).clamp(0, 255) as u8;
                assert_eq!(
                    &image.data[at..at + 4],
                    &[
                        byte(l + 409 * v),
                        byte(l - 100 * u - 208 * v),
                        byte(l + 516 * u),
                        255
                    ]
                );
            }
        }
        assert!(planar.yuv_row(image.height).is_none());
    }
    assert!(planar.advance(&UNLIMITED, &[]).is_err());
    assert!(planar.yuv_row(0).is_none());
}
