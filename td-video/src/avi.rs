//! A single RIFF with a flat movi list. Ignore idx1 offsets and index
//! video and optional PCM using the byte extents observed in the list.
use crate::audio::Pcm;
use crate::media::{Info, Target};
use std::io::{Read, Seek, SeekFrom};
use td_alloc::{Budget, BudgetVec};

type Result<T> = std::result::Result<T, &'static str>;
const INVALID: &str = "Invalid or unsupported single-segment AVI";
const CODEC: &str = "Expected Motion JPEG (MJPG) as the first AVI stream";
const JPEG: &str = "Expected a complete baseline JPEG frame";
const LIMIT: &str = "AVI index too large";

#[derive(Clone, Copy)]
struct Chunk {
    id: [u8; 4],
    start: u64,
    end: u64,
}

fn word(buf: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        *buf.get(offset..)
            .and_then(|s| s.first_chunk::<4>())
            .ok_or(INVALID)?,
    ))
}

impl Chunk {
    fn read<const N: usize>(self, file: &mut (impl Read + Seek)) -> Result<[u8; N]> {
        if self.end - self.start < N as u64 {
            return Err(INVALID);
        }
        let mut bytes = [0; N];
        file.seek(SeekFrom::Start(self.start))
            .and_then(|_| file.read_exact(&mut bytes))
            .map_err(|_| INVALID)?;
        Ok(bytes)
    }

    fn next(&mut self, file: &mut (impl Read + Seek), left: &mut usize) -> Result<Option<Self>> {
        if self.start == self.end {
            return Ok(None);
        }
        *left = left.checked_sub(1).ok_or(LIMIT)?;
        let h = self.read::<8>(file)?;
        let size = u64::from(word(&h, 4)?);
        let start = self.start + 8;
        let end = start + size;
        self.start = end + (size & 1);
        if self.start > self.end {
            return Err(INVALID);
        }
        Ok(Some(Self {
            id: *h.first_chunk().ok_or(INVALID)?,
            start,
            end,
        }))
    }

    fn find(
        &mut self,
        file: &mut (impl Read + Seek),
        left: &mut usize,
        id: &[u8; 4],
    ) -> Result<Self> {
        let list = matches!(id, b"hdrl" | b"strl" | b"movi");
        while let Some(mut child) = self.next(file, left)? {
            if (&child.id == b"LIST") != list {
                continue;
            }
            if list {
                child.id = child.read(file)?;
                child.start += 4;
            }
            if child.id == *id {
                return Ok(child);
            }
        }
        Err(INVALID)
    }
}

fn audio_header(header: &[u8], format: &[u8], budget: &Budget) -> Result<Option<Pcm>> {
    if header.get(..4) != Some(b"auds")
        || header.get(28..32) != Some(&[0; 4])
        || format.get(..2) != Some(&[1, 0])
        || format.get(14..16) != Some(&[16, 0])
    {
        return Ok(None);
    }
    let channels = u16::from_le_bytes(
        *format
            .get(2..)
            .and_then(|b| b.first_chunk())
            .ok_or(INVALID)?,
    );
    let rate = word(format, 4)?;
    if !matches!(channels, 1 | 2) || !(8000..=96000).contains(&rate) {
        return Ok(None);
    }
    if format.get(12..14) != Some(&(channels * 2).to_le_bytes())
        || word(format, 8)? != rate * u32::from(channels) * 2
    {
        return Err(INVALID);
    }
    Ok(Some(Pcm::new(rate, channels, budget)?))
}

pub struct Avi(BudgetVec<(u64, usize)>);

impl Avi {
    pub fn open(
        file: &mut (impl Read + Seek),
        end: u64,
        budget: &Budget,
    ) -> Result<(Info, Self, Option<Pcm>)> {
        let mut riff = Chunk {
            id: *b"RIFF",
            start: 0,
            end,
        };
        let header = riff.read::<12>(file)?;
        if header.get(8..) != Some(b"AVI ") || u64::from(word(&header, 4)?) + 8 != end {
            return Err(INVALID);
        }
        riff.start = 12;
        let mut left = 1_000_000;
        let mut hdrl = riff.find(file, &mut left, b"hdrl")?;
        let mut stream = hdrl.find(file, &mut left, b"strl")?;
        let h = stream.find(file, &mut left, b"strh")?.read::<48>(file)?;
        let f = stream.find(file, &mut left, b"strf")?.read::<40>(file)?;
        if h.get(..4) != Some(b"vids") || f.get(16..20) != Some(b"MJPG") {
            return Err(CODEC);
        }
        let mut audio = None;
        while let Some(mut child) = hdrl.next(file, &mut left)? {
            if &child.id != b"LIST" || &child.read::<4>(file)? != b"strl" {
                continue;
            }
            child.start += 4;
            let header = child.find(file, &mut left, b"strh")?.read::<48>(file)?;
            if header.get(..4) == Some(b"auds") && word(&h, 28)? == 0 {
                let fmt = child.find(file, &mut left, b"strf")?.read::<16>(file)?;
                audio = audio_header(&header, &fmt, budget)?;
            }
            break;
        }
        let info = Info {
            width: word(&f, 4)? as usize,
            height: word(&f, 8)? as usize,
            numerator: word(&h, 24)?.into(),
            denominator: word(&h, 20)?.into(),
            frames: word(&h, 32)?.into(),
            format: "MJPEG",
        }
        .checked()?;
        if info.frames > 500_000 {
            return Err(LIMIT);
        }
        let mut entries =
            td_alloc::BudgetVec::with_capacity(budget, info.frames as usize).map_err(|_| LIMIT)?;
        let mut data = riff.find(file, &mut left, b"movi")?;
        while let Some(frame) = data.next(file, &mut left)? {
            if &frame.id == b"LIST" {
                return Err(INVALID);
            }
            if &frame.id == b"01wb" {
                if let Some(audio) = &mut audio {
                    audio.append_chunk(frame.start, (frame.end - frame.start) as usize)?;
                }
            }
            if matches!(&frame.id, b"00dc" | b"00db") {
                let size = (frame.end - frame.start) as usize;
                if !(1..=16 << 20).contains(&size) {
                    return Err(JPEG);
                }
                entries
                    .push_within_capacity((frame.start, size))
                    .map_err(|_| INVALID)?;
            }
        }
        if entries.len() != info.frames as usize {
            return Err(INVALID);
        }
        Ok((
            info,
            Self(entries),
            audio.filter(|track| track.length() != 0),
        ))
    }

    pub fn span(&self, frame: u64) -> Result<(u64, usize)> {
        self.0.get(frame as usize).copied().ok_or(INVALID)
    }
}

pub fn decode(
    info: Info,
    target: Target,
    bytes: &[u8],
    admission: &impl td_alloc::Reservations,
) -> Result<td_jpeg::Rgb8> {
    let explain = |e| match e {
        td_jpeg::Error::Allocation => "Not enough memory for JPEG frame",
        _ => JPEG,
    };
    let h = td_jpeg::header(admission, bytes).map_err(explain)?;
    if h.progressive || (h.width, h.height) != (info.width, info.height) {
        return Err(JPEG);
    }
    let scale = td_jpeg::Scale::covering(h.width, h.height, target.width.max(target.height));
    if h.adobe_transform == Some(0) {
        td_jpeg::decode_untransformed(admission, bytes, scale)
    } else {
        td_jpeg::decode(admission, bytes, scale)
    }
    .map_err(explain)
}
