//! Seekable Matroska/WebM and IVF. Index offsets, never packet payloads.
use crate::media::Info;
use std::io::{Read, Seek, SeekFrom};
use td_alloc::{Budget, BudgetVec};

type Result<T> = std::result::Result<T, &'static str>;
const INVALID: &str = "Invalid or unsupported Matroska/WebM or IVF";
const LIMIT: &str = "Video packet or index limit exceeded";
const RATE: &str = "Expected constant-rate video with ordered timestamps";
const CODEC: &str = "Expected VP8 in WebM/IVF or VP8 or MJPEG in Matroska";
const SEGMENT: u64 = 0x18538067;
const CLUSTER: u64 = 0x1f43b675;

#[derive(Clone, Copy)]
pub struct Packet {
    pub offset: u64,
    pub bytes: usize,
    pub key: bool,
    pub show: bool,
    ordinal: u32,
    time: u64,
}

pub struct Index {
    pub packets: BudgetVec<Packet>,
    pub vp8: bool,
    frames: u32,
}

impl Index {
    fn new(budget: &Budget, vp8: bool) -> Result<Self> {
        Ok(Self {
            packets: BudgetVec::new(budget).map_err(|_| LIMIT)?,
            vp8,
            frames: 0,
        })
    }
    fn record(&mut self, offset: u64, bytes: u64, time: u64, tag: u8) -> Result<()> {
        if self.packets.len() >= 500_000 || !(1..=16 << 20).contains(&bytes) {
            return Err(LIMIT);
        }
        let key = !self.vp8 || tag & 1 == 0;
        let show = !self.vp8 || tag & 16 != 0;
        if self.packets.is_empty() && !key {
            return Err("Video does not start with a keyframe");
        }
        self.packets
            .try_push(Packet {
                offset,
                bytes: bytes as usize,
                time,
                key,
                show,
                ordinal: self.frames,
            })
            .map_err(|_| LIMIT)?;
        self.frames += u32::from(show);
        Ok(())
    }
    pub fn locate(&self, frame: u64) -> Result<usize> {
        let i = self
            .packets
            .partition_point(|p| u64::from(p.ordinal) <= frame);
        i.checked_sub(1)
            .filter(|&j| {
                self.packets
                    .get(j)
                    .is_some_and(|p| p.show && u64::from(p.ordinal) == frame)
            })
            .ok_or(INVALID)
    }
    fn finish(self, track: Track, ns: u64, format: &'static str) -> Result<(Info, Self)> {
        if ns == 0 {
            return Err(RATE);
        }
        let mut visible = self.packets.iter().filter(|p| p.show);
        let first = visible.next().ok_or(INVALID)?.time;
        let count = u64::from(self.frames);
        let last = self
            .packets
            .iter()
            .rev()
            .find(|p| p.show)
            .ok_or(INVALID)?
            .time;
        // DefaultDuration is nanoseconds, independent of TimestampScale.
        let interval = match track.duration {
            Some(d) => d,
            None if count == 1 => 1_000_000_000,
            None => {
                last.checked_sub(first)
                    .and_then(|t| t.checked_mul(ns))
                    .ok_or(RATE)?
                    / (count - 1)
            }
        };
        if !(4_166_666..=1_000_000_000).contains(&interval) {
            return Err(RATE);
        }
        let info = Info {
            width: track.width,
            height: track.height,
            frames: count,
            numerator: ((1_000_000_000_000_000 + interval / 2) / interval).min(240_000_000),
            denominator: 1_000_000,
            format,
        }
        .checked()?;
        let mut prev = first;
        for packet in visible {
            let elapsed = packet
                .time
                .checked_sub(first)
                .and_then(|v| v.checked_mul(ns))
                .ok_or(RATE)?;
            let expected = u64::from(packet.ordinal) * interval;
            if packet.time <= prev || elapsed.abs_diff(expected) > ns.max(2_000_000) {
                return Err(RATE);
            }
            prev = packet.time;
        }
        Ok((info, self))
    }
}

fn read<const N: usize>(file: &mut (impl Read + Seek), start: u64, end: u64) -> Result<[u8; N]> {
    if end.saturating_sub(start) < N as u64 {
        return Err(INVALID);
    }
    let mut b = [0; N];
    file.seek(SeekFrom::Start(start))
        .and_then(|_| file.read_exact(&mut b))
        .map_err(|_| INVALID)?;
    Ok(b)
}

pub fn ivf(file: &mut (impl Read + Seek), end: u64, budget: &Budget) -> Result<(Info, Index)> {
    let h = read::<32>(file, 0, end)?;
    if h.get(..12) != Some(b"DKIF\0\0\x20\0VP80") {
        return Err(CODEC);
    }
    let le = |i: usize, n: usize| -> Result<u64> {
        Ok(h.get(i..i + n)
            .ok_or(INVALID)?
            .iter()
            .rev()
            .fold(0, |s, &b| s * 256 + u64::from(b)))
    };
    let (rate, scale) = (le(16, 4)?, le(20, 4)?);
    if rate == 0 || scale == 0 {
        return Err(RATE);
    }
    let mut index = Index::new(budget, true)?;
    let mut pos = 32;
    while pos < end {
        let [a, b, c, d, e, f, g, h, i, j, k, l, tag] = read(file, pos, end)?;
        let size = u64::from(u32::from_le_bytes([a, b, c, d]));
        let time = u64::from_le_bytes([e, f, g, h, i, j, k, l]);
        pos += 12;
        index.record(pos, size, time, tag)?;
        pos = pos.checked_add(size).filter(|&v| v <= end).ok_or(INVALID)?;
    }
    // Some muxers count timestamp ticks rather than packets in the header.
    let track = Track {
        width: le(12, 2)? as usize,
        height: le(14, 2)? as usize,
        ..Default::default()
    };
    let unit = (scale * 1_000_000_000 + rate / 2) / rate;
    index.finish(track, unit, "VP8 IVF")
}

// Element IDs retain their marker bit. Size and track VINTs strip it.
fn vint(bytes: &[u8], id: bool) -> Result<(u64, usize)> {
    let first = *bytes.first().ok_or(INVALID)?;
    let n = first.leading_zeros() as usize + 1;
    if n > 8 || (id && n > 4) {
        return Err(INVALID);
    }
    let mut value = if id { first } else { first ^ (0x80 >> (n - 1)) } as u64;
    for &byte in bytes.get(1..n).ok_or(INVALID)? {
        value = value * 256 + u64::from(byte);
    }
    Ok((value, n))
}

#[derive(Clone, Copy)]
struct Element {
    id: u64,
    start: u64,
    end: u64,
}

struct Reader<'a, F> {
    file: &'a mut F,
    left: usize,
}

impl<F: Read + Seek> Reader<'_, F> {
    fn head(&mut self, e: Element, buf: &mut [u8]) -> Result<usize> {
        let n = (e.end - e.start).min(buf.len() as u64) as usize;
        let out = buf.get_mut(..n).ok_or(INVALID)?;
        self.file
            .seek(SeekFrom::Start(e.start))
            .and_then(|_| self.file.read_exact(out))
            .map_err(|_| INVALID)?;
        Ok(n)
    }
    fn next(&mut self, parent: &mut Element) -> Result<Option<Element>> {
        if parent.start == parent.end {
            return Ok(None);
        }
        self.left = self.left.checked_sub(1).ok_or(LIMIT)?;
        let mut bytes = [0; 12];
        let len = self.head(*parent, &mut bytes)?;
        let header = bytes.get(..len).ok_or(INVALID)?;
        let (id, n) = vint(header, true)?;
        let (size, m) = vint(header.get(n..).ok_or(INVALID)?, false)?;
        let start = parent.start + (n + m) as u64;
        let end = if size == (1u64 << (m * 7)) - 1 {
            if id != SEGMENT || parent.id != 0 {
                return Err(INVALID);
            }
            parent.end
        } else {
            start
                .checked_add(size)
                .filter(|&end| end <= parent.end)
                .ok_or(INVALID)?
        };
        parent.start = end;
        Ok(Some(Element { id, start, end }))
    }
    fn number(&mut self, e: Element) -> Result<u64> {
        if e.end - e.start > 8 {
            return Err(INVALID);
        }
        let mut buf = [0; 8];
        let len = self.head(e, &mut buf)?;
        Ok(buf
            .get(..len)
            .ok_or(INVALID)?
            .iter()
            .fold(0, |a, &b| a * 256 + u64::from(b)))
    }
    fn is(&mut self, e: Element, word: &[u8]) -> Result<bool> {
        if e.end - e.start != word.len() as u64 {
            return Ok(false);
        }
        let mut buf = [0; 16];
        let len = self.head(e, &mut buf)?;
        Ok(buf.get(..len) == Some(word))
    }
    fn track(&mut self, mut entry: Element, webm: bool) -> Result<Option<Track>> {
        let mut track = Track::default();
        let mut video = false;
        let mut supported = false;
        let mut encoded = false;
        while let Some(mut field) = self.next(&mut entry)? {
            match field.id {
                0xd7 => track.number = self.number(field)?,
                0x83 => video = self.number(field)? == 1,
                0x86 => {
                    track.vp8 = self.is(field, b"V_VP8")?;
                    supported = track.vp8 || (!webm && self.is(field, b"V_MJPEG")?);
                }
                0x23e383 => track.duration = Some(self.number(field)?),
                0x6d80 | 0x23314f => encoded = true,
                0xe0 => {
                    while let Some(v) = self.next(&mut field)? {
                        match v.id {
                            0xb0 => track.width = self.number(v)? as usize,
                            0xba => track.height = self.number(v)? as usize,
                            0x9a if self.number(v)? == 1 => encoded = true,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        Ok((video && supported && !encoded && track.number > 0).then_some(track))
    }
    fn sound(&mut self, mut entry: Element, budget: &Budget) -> Result<Option<Sound>> {
        let mut number = 0;
        let mut audio = false;
        let mut pcm = false;
        let mut rate = 8000.;
        let mut channels = 1;
        let mut depth = 0;
        while let Some(mut field) = self.next(&mut entry)? {
            match field.id {
                0xd7 => number = self.number(field)?,
                0x83 => audio = self.number(field)? == 2,
                0x86 => pcm = self.is(field, b"A_PCM/INT/LIT")?,
                0x6d80 | 0x23314f | 0x56aa | 0x537f => return Ok(None),
                0xe1 => {
                    while let Some(v) = self.next(&mut field)? {
                        match v.id {
                            0x9f => channels = self.number(v)?,
                            0x6264 => depth = self.number(v)?,
                            0x78b5 => return Ok(None),
                            0xb5 => {
                                rate = match v.end - v.start {
                                    4 => {
                                        f32::from_be_bytes(read(self.file, v.start, v.end)?) as f64
                                    }
                                    8 => f64::from_be_bytes(read(self.file, v.start, v.end)?),
                                    _ => return Ok(None),
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if !audio
            || !pcm
            || number == 0
            || depth != 16
            || !(1..=2).contains(&channels)
            || !(8000.0..=96000.0).contains(&rate)
            || rate.fract() != 0.0
        {
            return Ok(None);
        }
        Ok(Some(Sound {
            number,
            origin: None,
            pcm: crate::audio::Pcm::new(rate as u32, channels as u16, budget)?,
        }))
    }
    fn cluster(
        &mut self,
        mut cluster: Element,
        track: Track,
        index: &mut Index,
        sound: &mut Option<Sound>,
        scale: u64,
    ) -> Result<()> {
        let mut base = None;
        while let Some(mut block) = self.next(&mut cluster)? {
            match block.id {
                0xe7 => {
                    base = Some(self.number(block)?);
                    continue;
                }
                0xa3 => {}
                0xa0 => {
                    let mut payload = None;
                    while let Some(child) = self.next(&mut block)? {
                        if child.id == 0xa1 {
                            if payload.is_some() {
                                return Err(INVALID);
                            }
                            payload = Some(child);
                        }
                    }
                    block = payload.ok_or(INVALID)?;
                }
                _ => continue,
            }
            let mut head = [0; 12];
            let len = self.head(block, &mut head)?;
            let bytes = head.get(..len).ok_or(INVALID)?;
            let (id, n) = vint(bytes, false)?;
            if id != track.number && sound.as_ref().is_none_or(|s| s.number != id) {
                continue;
            }
            if id != track.number && bytes.len() == n + 3 {
                continue;
            }
            let &[hi, lo, flags, tag] = bytes
                .get(n..)
                .and_then(|s| s.first_chunk::<4>())
                .ok_or(INVALID)?;
            let time = base
                .ok_or(INVALID)?
                .checked_add_signed(i64::from(i16::from_be_bytes([hi, lo])))
                .ok_or(RATE)?;
            let offset = block.start + n as u64 + 3;
            if id == track.number {
                if flags & 6 != 0 {
                    return Err("Laced video packets are unsupported");
                }
                index.record(offset, block.end - offset, time, tag)?;
            } else if let Some(s) = sound {
                // Only contiguous PCM can be timed by the sample clock.
                let start = *s.origin.get_or_insert(time);
                let expected = u128::from(s.pcm.length()) * 1_000_000_000 / 48000;
                let matches = time.checked_sub(start).is_some_and(|ticks| {
                    (u128::from(ticks) * u128::from(scale)).abs_diff(expected) <= 1_050_000
                });
                if flags & 6 != 0 || !matches {
                    *sound = None;
                } else {
                    s.pcm.append_chunk(
                        offset,
                        usize::try_from(block.end - offset).map_err(|_| LIMIT)?,
                    )?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
struct Track {
    number: u64,
    width: usize,
    height: usize,
    vp8: bool,
    duration: Option<u64>,
}

struct Sound {
    number: u64,
    origin: Option<u64>,
    pcm: crate::audio::Pcm,
}

pub fn matroska(
    file: &mut (impl Read + Seek),
    end: u64,
    budget: &Budget,
) -> Result<(Info, Index, Option<crate::audio::Pcm>)> {
    let mut reader = Reader {
        file,
        left: 2_000_000,
    };
    let mut root = Element {
        id: 0,
        start: 0,
        end,
    };
    let mut header = reader
        .next(&mut root)?
        .filter(|e| e.id == 0x1a45dfa3)
        .ok_or(INVALID)?;
    let mut kind = None;
    while let Some(field) = reader.next(&mut header)? {
        if field.id == 0x4282 {
            let webm = reader.is(field, b"webm")?;
            if !webm && !reader.is(field, b"matroska")? {
                return Err(INVALID);
            }
            kind = Some(webm);
        }
    }
    let webm = kind.ok_or(INVALID)?;
    let mut segment = loop {
        let e = reader.next(&mut root)?.ok_or(INVALID)?;
        if e.id == SEGMENT {
            break e;
        }
    };
    let mut scale = 1_000_000;
    let mut track = None;
    let mut sound = None;
    let mut index = None;
    while let Some(mut field) = reader.next(&mut segment)? {
        match field.id {
            0x1549a966 if index.is_none() => {
                while let Some(child) = reader.next(&mut field)? {
                    if child.id == 0x2ad7b1 {
                        scale = reader.number(child)?;
                    }
                }
            }
            0x1654ae6b if index.is_none() => {
                while let Some(child) = reader.next(&mut field)? {
                    if child.id == 0xae && track.is_none() {
                        track = reader.track(child, webm)?;
                    }
                    if child.id == 0xae && !webm && sound.is_none() {
                        sound = reader.sound(child, budget)?;
                    }
                }
            }
            CLUSTER => {
                let track = track.ok_or(CODEC)?;
                if index.is_none() {
                    index = Some(Index::new(budget, track.vp8)?);
                }
                if sound.as_ref().is_some_and(|s| s.number == track.number) {
                    return Err(INVALID);
                }
                reader.cluster(
                    field,
                    track,
                    index.as_mut().ok_or(INVALID)?,
                    &mut sound,
                    scale,
                )?;
            }
            _ => {}
        }
    }
    let track = track.ok_or(CODEC)?;
    let format = if webm {
        "VP8 WebM"
    } else if track.vp8 {
        "VP8 MKV"
    } else {
        "MJPEG MKV"
    };
    let (info, index) = index.ok_or(INVALID)?.finish(track, scale, format)?;
    let first = index.packets.iter().find(|p| p.show).ok_or(INVALID)?.time;
    let audio = sound.filter(|s| s.origin == Some(first)).map(|s| s.pcm);
    Ok((info, index, audio))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use crate::media::{Movie, Target};
    use std::io::Cursor;

    // Solid red 16x16, one keyframe and a predicted repeat.
    const KEY: &[u8] = &[
        240, 2, 0, 157, 1, 42, 16, 0, 16, 0, 0, 71, 8, 133, 133, 136, 133, 132, 136, 2, 2, 2, 117,
        170, 3, 248, 3, 250, 2, 13, 77, 24, 0, 254, 253, 110, 243, 255, 227, 153, 55, 48, 196, 255,
        142, 109, 255, 241, 97, 60, 14, 40, 200, 255, 241, 81, 0,
    ];
    const DELTA: &[u8] = &[177, 1, 0, 5, 16, 172, 0, 24, 0, 24, 88, 47, 244, 0, 8, 0, 0];

    fn element(id: u32, data: &[u8]) -> Vec<u8> {
        let n = id.leading_zeros() as usize / 8;
        let mut out = id.to_be_bytes()[n..].to_vec();
        out.extend((0x4000 | data.len() as u16).to_be_bytes());
        out.extend(data);
        out
    }

    fn webm(flags: u8, stamp: u8) -> Vec<u8> {
        let track = [
            element(0xd7, &[1]),
            element(0x83, &[1]),
            element(0x86, b"V_VP8"),
            element(0xe0, &[0xb0, 0x81, 16, 0xba, 0x81, 16]),
        ]
        .concat();
        let mut hidden = DELTA.to_vec();
        hidden[0] &= !16;
        let block = |t, f, data: &[u8]| element(0xa3, &[&[0x81, 0, t, f][..], data].concat());
        let cluster = [
            element(0xe7, &[]),
            block(0, 128, KEY),
            block(1, 8, &hidden),
            block(40, flags, DELTA),
            block(stamp, 0, DELTA),
        ]
        .concat();
        [
            element(0x1a45dfa3, &element(0x4282, b"webm")),
            element(
                SEGMENT as u32,
                &[
                    element(0x1654ae6b, &element(0xae, &track)),
                    element(CLUSTER as u32, &cluster),
                ]
                .concat(),
            ),
        ]
        .concat()
    }

    #[test]
    fn matroska_pcm_must_be_unlaced_contiguous_and_aligned_to_video() {
        let budget = Budget::new(1 << 20).unwrap();
        let video = [
            element(0xd7, &[1]),
            element(0x83, &[1]),
            element(0x86, b"V_VP8"),
            element(0xe0, &[0xb0, 0x81, 16, 0xba, 0x81, 16]),
        ]
        .concat();
        let format = [
            element(0xb5, &48000f64.to_be_bytes()),
            element(0x9f, &[2]),
            element(0x6264, &[16]),
        ]
        .concat();
        let audio = [
            element(0xd7, &[2]),
            element(0x83, &[2]),
            element(0x86, b"A_PCM/INT/LIT"),
            element(0xe1, &format),
        ]
        .concat();
        let tracks = element(
            0x1654ae6b,
            &[element(0xae, &audio), element(0xae, &video)].concat(),
        );
        let sound =
            |stamp, flags| element(0xa3, &[&[0x82, 0, stamp, flags][..], &[0; 192]].concat());
        for (start, next, flags, expected) in [
            (0, 1, 0, Some(96)),
            (0, 10, 0, None),
            (2, 3, 0, None),
            (0, 1, 2, None),
        ] {
            let cluster = [
                element(0xe7, &[0]),
                element(0xa3, &[0x82, 0, 0, 0]),
                sound(start, flags),
                element(0xa3, &[&[0x81, 0, 0, 128][..], KEY].concat()),
                sound(next, flags),
            ]
            .concat();
            let bytes = [
                element(0x1a45dfa3, &element(0x4282, b"matroska")),
                element(
                    SEGMENT as u32,
                    &[tracks.clone(), element(CLUSTER as u32, &cluster)].concat(),
                ),
            ]
            .concat();
            let movie = Movie::open(&mut Cursor::new(bytes), &budget).unwrap();
            assert_eq!(movie.info.format, "VP8 MKV");
            assert_eq!(movie.audio.map(|pcm| pcm.length()), expected);
        }
    }

    fn ivf_clip() -> Vec<u8> {
        let mut out = b"DKIF\0\0\x20\0VP80\x10\0\x10\0".to_vec();
        for v in [25u32, 1, 3, 0] {
            out.extend(v.to_le_bytes());
        }
        for (i, p) in [KEY, DELTA, DELTA].iter().enumerate() {
            out.extend((p.len() as u32).to_le_bytes());
            out.extend((i as u64).to_le_bytes());
            out.extend(*p);
        }
        out
    }

    #[test]
    fn resizing_a_long_gop_preserves_the_display_across_prefetch() {
        let budget = Budget::new(1 << 20).unwrap();
        for fail in [false, true] {
            let mut bytes = ivf_clip();
            for stamp in 3u64..=514 {
                bytes.extend((DELTA.len() as u32).to_le_bytes());
                bytes.extend(stamp.to_le_bytes());
                let mut packet = DELTA.to_vec();
                if fail && stamp == 514 {
                    packet[0] |= 8;
                }
                bytes.extend(packet);
            }
            let mut file = Cursor::new(bytes);
            let mut movie = Movie::open(&mut file, &budget).unwrap();
            let mut raw = Vec::new();
            let mut out = crate::player::empty();
            let mut render = |movie: &mut Movie, file: &mut Cursor<Vec<u8>>, frame, size| {
                movie.render(
                    file,
                    Target {
                        frame,
                        width: size,
                        height: size,
                    },
                    &mut raw,
                    &mut out,
                    &budget,
                )
            };
            for frame in 0..=513 {
                render(&mut movie, &mut file, frame, 16).unwrap();
            }
            movie.retain_display(513);
            assert_eq!(render(&mut movie, &mut file, 514, 16).is_err(), fail);
            file.get_mut().clear();
            render(&mut movie, &mut file, 513, 8).unwrap();
            movie.retain_display(513);
            render(&mut movie, &mut file, 513, 12).unwrap();
            assert_eq!(out.bgra.len(), 12 * 12 * 4);
            assert!(out.bgra.as_chunks::<4>().0.iter().all(|p| p[2] > 250));
        }
    }

    #[test]
    fn redraw_after_failed_packet_rebuilds_display() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut bytes = ivf_clip();
        bytes[44 + KEY.len() + 12] |= 8;
        let mut file = Cursor::new(bytes);
        let mut movie = Movie::open(&mut file, &budget).unwrap();
        let mut raw = Vec::new();
        let mut out = crate::player::empty();
        let mut render = |frame| {
            movie.render(
                &mut file,
                Target {
                    frame,
                    width: 16,
                    height: 16,
                },
                &mut raw,
                &mut out,
                &budget,
            )
        };
        render(0).unwrap();
        assert!(render(1).is_err());
        render(0).unwrap();
    }

    #[test]
    fn seek_replays_references_and_counts_only_visible_frames() {
        let budget = Budget::new(1 << 20).unwrap();
        for clip in [webm(0, 80), ivf_clip()] {
            let mut file = Cursor::new(clip);
            let mut movie = Movie::open(&mut file, &budget).unwrap();
            assert_eq!(movie.info.frames, 3);
            assert_eq!(movie.info.numerator, 25 * movie.info.denominator);
            let mut raw = Vec::new();
            let mut out = crate::player::empty();
            for (frame, width) in [(2, 16), (0, 16), (1, 16), (1, 8), (2, 8)] {
                movie
                    .render(
                        &mut file,
                        Target {
                            frame,
                            width,
                            height: width,
                        },
                        &mut raw,
                        &mut out,
                        &budget,
                    )
                    .unwrap();
                assert_eq!(out.bgra.len(), width * width * 4);
                assert!(out
                    .bgra
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p[0] < 4 && p[1] < 4 && p[2] > 250 && p[3] == 255));
            }
        }
    }

    #[test]
    fn reject_lacing_jitter_unbounded_elements_and_missing_references() {
        let budget = Budget::new(1 << 20).unwrap();
        let mut no_key = ivf_clip();
        no_key[44] |= 1;
        let mut wrong = ivf_clip();
        wrong[11] = b'9';
        let mut invalid = webm(0, 80);
        invalid[4] = 0;
        for bytes in [no_key, wrong, invalid, webm(2, 80), webm(0, 120)] {
            assert!(Movie::open(&mut Cursor::new(bytes), &budget).is_err());
        }
        for mut bytes in [webm(0, 80), ivf_clip()] {
            assert!(Movie::open(
                &mut Cursor::new(&bytes),
                &Budget::new(Budget::metadata_bytes()).unwrap()
            )
            .is_err());
            bytes.pop();
            assert!(Movie::open(&mut Cursor::new(bytes), &budget).is_err());
        }
    }
}
