//! A demuxer supplies spans of contiguous, interleaved S16LE sound.
//! The playback clock is always expressed in 48 kHz output frames.
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use td_alloc::{Budget, BudgetShared, BudgetVec};
use td_pulse::{
    client::{Client, PlaybackTiming, Transport},
    proto::format,
    socket::UnixSocket,
    tag,
};

const RATE: u64 = 48_000;
const LIMIT: &str = "PCM index too large";
const INVALID: &str = "Invalid PCM chunk";
type Result<T> = std::result::Result<T, &'static str>;

struct Span {
    offset: u64,
    start: u64,
    end: u64,
}

pub struct Pcm {
    spans: BudgetVec<Span>,
    rate: u64,
    channels: usize,
    frames: u64,
}

impl Pcm {
    /// The first sample is at time zero. Offsets are absolute in the
    /// same file as the video, in presentation order with no gaps.
    pub fn new(rate: u32, channels: u16, budget: &Budget) -> Result<Self> {
        if !(8000..=96000).contains(&rate) || !matches!(channels, 1 | 2) {
            return Err("Unsupported PCM rate or channel count");
        }
        Ok(Self {
            spans: BudgetVec::new(budget).map_err(|_| LIMIT)?,
            rate: rate.into(),
            channels: channels.into(),
            frames: 0,
        })
    }

    pub fn append_chunk(&mut self, offset: u64, bytes: usize) -> Result<()> {
        let stride = 2 * self.channels;
        if !bytes.is_multiple_of(stride) || offset.checked_add(bytes as u64).is_none() {
            return Err(INVALID);
        }
        if bytes == 0 {
            return Ok(());
        }
        let end = self
            .frames
            .checked_add((bytes / stride) as u64)
            .filter(|n| *n <= u64::MAX / RATE - 2)
            .ok_or(LIMIT)?;
        if self.spans.len() >= 500_000 {
            return Err(LIMIT);
        }
        self.spans
            .try_push(Span {
                offset,
                start: self.frames,
                end,
            })
            .map_err(|_| LIMIT)?;
        self.frames = end;
        Ok(())
    }

    pub fn length(&self) -> u64 {
        (self.frames * RATE).div_ceil(self.rate)
    }

    fn load(&self, file: &File, mut frame: u64, mut buffer: &mut [u8]) -> Result<()> {
        let first = self.spans.partition_point(|s| s.end <= frame);
        let stride = (2 * self.channels) as u64;
        for span in self.spans.get(first..).ok_or(INVALID)? {
            if buffer.is_empty() {
                return Ok(());
            }
            let offset = span.offset + (frame - span.start) * stride;
            let bytes = ((span.end - frame) * stride).min(buffer.len() as u64) as usize;
            let (chunk, rest) = buffer.split_at_mut_checked(bytes).ok_or(INVALID)?;
            file.read_exact_at(chunk, offset).map_err(|_| INVALID)?;
            frame += bytes as u64 / stride;
            buffer = rest;
        }
        if buffer.is_empty() {
            Ok(())
        } else {
            Err(INVALID)
        }
    }

    // Use absolute phase so the same seek produces the same samples at
    // every packet boundary, including a fractional 44.1 to 48 kHz step.
    fn render(&self, file: &File, at: u64, dest: &mut [[u8; 4]]) -> Result<()> {
        if dest.is_empty()
            || dest.len() > 1024
            || at
                .checked_add(dest.len() as u64)
                .is_none_or(|end| end > self.length())
        {
            return Err(INVALID);
        }
        let first = at * self.rate / RATE;
        let last = ((at + dest.len() as u64 - 1) * self.rate / RATE + 2).min(self.frames);
        let mut input = [0u8; (2048 + 1) * 4];
        let raw = input
            .get_mut(..(last - first) as usize * self.channels * 2)
            .ok_or(INVALID)?;
        self.load(file, first, raw)?;
        let samples = raw.as_chunks::<2>().0;
        let get = |i: u64, ch: usize| -> Result<i64> {
            let pos = (i.min(self.frames - 1) - first) as usize * self.channels
                + ch.min(self.channels - 1);
            Ok(i64::from(i16::from_le_bytes(
                *samples.get(pos).ok_or(INVALID)?,
            )))
        };
        for (n, pair) in dest.iter_mut().enumerate() {
            let phase = (at + n as u64) * self.rate;
            let i = phase / RATE;
            let rem = (phase % RATE) as i64;
            for (ch, out) in pair.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let value =
                    (get(i, ch)? * (RATE as i64 - rem) + get(i + 1, ch)? * rem) / RATE as i64;
                *out = (value as i16).to_le_bytes();
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Play {
    generation: u64,
    start: u64,
    end: u64,
}

struct State {
    generation: u64,
    request: Option<Play>,
    cursor: u64,
    moved: Instant,
    closed: bool,
    failed: bool,
}

struct Signal {
    state: Mutex<State>,
    wake: Condvar,
}

const OFF: &str = "Audio unavailable";
const DEADLINE: Duration = Duration::from_millis(750);
const STALL: Duration = Duration::from_secs(3);

pub struct Output {
    signal: Option<BudgetShared<Signal>>,
    muted: bool,
    end: u64,
}

impl Output {
    pub fn start(track: Pcm, file: &File, budget: &Budget, video_end: u64) -> Self {
        let end = track.length().min(video_end);
        Self {
            signal: launch(track, file, budget).ok(),
            muted: false,
            end,
        }
    }

    pub fn reset(&self) {
        let Some(signal) = &self.signal else {
            return;
        };
        if let Ok(mut state) = signal.state.lock() {
            state.generation = state.generation.wrapping_add(1);
            state.request = None;
        }
        signal.wake.notify_one();
    }

    pub fn toggle(&mut self) {
        self.muted = !self.muted;
    }

    pub fn label(&self) -> &'static str {
        if self.signal.is_none() {
            return OFF;
        }
        if self.muted {
            "M Unmute"
        } else {
            "M Mute"
        }
    }

    /// None lets the monotonic video clock take over, including beyond
    /// a shorter soundtrack and after a failed audio device.
    pub fn clock(&mut self, position: u64) -> Option<u64> {
        if self.muted || position >= self.end {
            return None;
        }
        let signal = self.signal.as_ref()?;
        let mut state = signal.state.lock().ok()?;
        if state.failed || (state.request.is_some() && state.moved.elapsed() > STALL) {
            state.closed = true;
            drop(state);
            signal.wake.notify_one();
            self.signal = None;
            return None;
        }
        if state.request.is_none() {
            state.cursor = position;
            state.moved = Instant::now();
            state.request = Some(Play {
                generation: state.generation,
                start: position,
                end: self.end,
            });
            signal.wake.notify_one();
        }
        Some(state.cursor)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Some(signal) = &self.signal {
            if let Ok(mut state) = signal.state.lock() {
                state.closed = true;
            }
            signal.wake.notify_one();
        }
    }
}

// Unix connect can wait indefinitely on a full listener backlog. A
// single worker holds its own descriptor and cannot hold the UI on exit.
fn launch(track: Pcm, file: &File, budget: &Budget) -> Result<BudgetShared<Signal>> {
    let file = File::try_clone(file).map_err(|_| OFF)?;
    let signal = BudgetShared::new(budget, Signal::new()).map_err(|_| OFF)?;
    let worker = BudgetShared::try_clone(&signal).map_err(|_| OFF)?;
    std::thread::Builder::new()
        .spawn(move || worker.run(track, file))
        .map_err(|_| OFF)?;
    Ok(signal)
}

fn connect() -> Result<UnixSocket> {
    match UnixSocket::connect(Path::new("/run/td-audio/native")) {
        Ok(socket) => Ok(socket),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let root = std::env::var_os("XDG_RUNTIME_DIR").ok_or(OFF)?;
            let root = root.to_str().filter(|s| s.starts_with('/')).ok_or(OFF)?;
            let mut path = [0; 108];
            let name = td_alloc::format_into(&mut path, format_args!("{root}/pulse/native"))
                .map_err(|_| OFF)?;
            UnixSocket::connect(Path::new(name)).map_err(|_| OFF)
        }
        Err(_) => Err(OFF),
    }
}

fn heard(timing: PlaybackTiming, written: u64) -> u64 {
    let mixed = timing.read_index.max(0) as u64 / 4;
    let queued = timing.sink_usec.saturating_mul(RATE).div_ceil(1_000_000);
    mixed.saturating_sub(queued).min(written)
}

impl Signal {
    fn new() -> Self {
        Self {
            state: Mutex::new(State {
                generation: 0,
                request: None,
                cursor: 0,
                moved: Instant::now(),
                closed: false,
                failed: false,
            }),
            wake: Condvar::new(),
        }
    }
    fn active(&self, play: Play) -> bool {
        self.state
            .lock()
            .is_ok_and(|s| !s.closed && s.generation == play.generation)
    }

    fn publish(&self, play: Play, cursor: u64) {
        if let Ok(mut s) = self.state.lock() {
            if s.generation == play.generation && cursor > s.cursor {
                s.cursor = cursor;
                s.moved = Instant::now();
            }
        }
    }

    fn run(&self, track: Pcm, file: File) {
        while let Ok(guard) = self.state.lock() {
            let Ok(state) = self
                .wake
                .wait_while(guard, |s| s.request.is_none() && !s.closed)
            else {
                return;
            };
            if state.closed {
                return;
            }
            let Some(play) = state.request else {
                return;
            };
            drop(state);
            let result = if play.start >= play.end {
                Ok(())
            } else {
                self.play(&track, &file, play)
            };
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if state.closed {
                return;
            }
            if state.generation != play.generation {
                continue;
            }
            if result.is_err() {
                state.failed = true;
                return;
            }
            state.cursor = play.end;
            state.moved = Instant::now();
            let Ok(state) = self
                .wake
                .wait_while(state, |s| !s.closed && s.generation == play.generation)
            else {
                return;
            };
            if state.closed {
                return;
            }
        }
    }

    fn play(&self, track: &Pcm, file: &File, play: Play) -> Result<()> {
        let mut socket = connect()?;
        if !self.active(play) {
            return Ok(());
        }
        socket.deadline_in(DEADLINE);
        let client = Client::connect(socket, "Video").map_err(|_| OFF)?;
        self.stream(track, file, play, client, |socket| {
            socket.deadline_in(DEADLINE)
        })
    }

    fn stream<T: Transport>(
        &self,
        track: &Pcm,
        file: &File,
        play: Play,
        mut client: Client<T>,
        arm: impl Fn(&mut T),
    ) -> Result<()> {
        let stream = client
            .create_playback(
                tag::SampleSpec {
                    format: format::SAMPLE_S16LE,
                    rate: RATE as u32,
                    channels: 2,
                },
                &[format::FRONT_LEFT, format::FRONT_RIGHT],
                &[tag::text_property("media.name", "Video")],
            )
            .map_err(|_| OFF)?;
        let mut sent = play.start;
        let mut packet = [[0u8; 4]; 1024];
        while self.active(play) {
            arm(client.transport_mut());
            let timing = client.playback_timing(&stream, (0, 0)).map_err(|_| OFF)?;
            let audible = play.start + heard(timing, sent - play.start);
            self.publish(play, audible);
            // A sink may retain its hardware latency after mixing the last frame.
            let mixed = timing.read_index.max(0) as u64 / 4;
            if sent == play.end && (sent - play.start).saturating_sub(mixed) <= 1024 {
                arm(client.transport_mut());
                client.drain(&stream).map_err(|_| OFF)?;
                return Ok(());
            }
            let mut credit = (timing.writable / 4).min(8192);
            while credit != 0 && sent < play.end {
                let frames = credit.min(play.end - sent).min(1024);
                let data = packet.get_mut(..frames as usize).ok_or(INVALID)?;
                track.render(file, sent, data)?;
                if !self.active(play) {
                    return Ok(());
                }
                client
                    .write_all(&stream, data.as_flattened())
                    .map_err(|_| OFF)?;
                sent += frames;
                credit -= frames;
                if sent == play.end {
                    client.trigger(&stream).map_err(|_| OFF)?;
                }
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use td_pulse::{proto, wire};

    fn file(bytes: &[u8]) -> File {
        let dir = td_fs::TempDir::new("video-pcm").unwrap();
        let path = dir.join("audio");
        std::fs::write(&path, bytes).unwrap();
        File::open(path).unwrap()
    }

    #[test]
    fn interpolate_across_spans_and_seek_in_output_time() {
        let budget = Budget::new(4096).unwrap();
        assert!(Pcm::new(0, 2, &budget).is_err());
        assert!(Pcm::new(48000, 3, &budget).is_err());
        let mut track = Pcm::new(24000, 1, &budget).unwrap();
        assert!(track.append_chunk(u64::MAX, 2).is_err());
        assert!(track.append_chunk(0, 3).is_err());
        track.append_chunk(1, 2).unwrap();
        track.append_chunk(4, 4).unwrap();
        assert_eq!(track.length(), 6);
        let source = file(&[4, 0, 0, 4, 100, 0, 200, 0]);
        let mut frames = [[0; 4]; 6];
        track.render(&source, 0, &mut frames).unwrap();
        assert_eq!(frames, [0, 50, 100, 150, 200, 200].map(|x| [x, 0, x, 0]));
        let mut later = [[0; 4]; 3];
        track.render(&source, 3, &mut later).unwrap();
        assert_eq!(later, frames[3..]);
        assert!(track.render(&source, 4, &mut later).is_err());
        assert!(track.render(&file(&[0; 7]), 3, &mut later).is_err());
    }

    #[test]
    fn fractional_phase_is_independent_of_packet_size() {
        let budget = Budget::new(4096).unwrap();
        let mut track = Pcm::new(44100, 2, &budget).unwrap();
        let samples: Vec<_> = (0i16..1470)
            .flat_map(|i| [i, -i])
            .flat_map(i16::to_le_bytes)
            .collect();
        track.append_chunk(0, samples.len()).unwrap();
        let source = file(&samples);
        assert_eq!(track.length(), 1600);
        let mut frames = [[0; 4]; 1024];
        track.render(&source, 0, &mut frames).unwrap();
        let mut tail = [[0; 4]; 1024];
        track.render(&source, 576, &mut tail).unwrap();
        assert_eq!(frames[576..], tail[..448]);
        assert_eq!(frames[160], [147, 0, 109, 255]);
    }

    struct Script<'a> {
        replies: &'a [u8],
        sent: &'a mut Vec<u8>,
    }

    impl Transport for Script<'_> {
        type Error = ();
        fn send(&mut self, bytes: &[u8]) -> std::result::Result<(), ()> {
            self.sent.extend_from_slice(bytes);
            Ok(())
        }
        fn receive(&mut self, buf: &mut [u8]) -> std::result::Result<usize, ()> {
            std::io::Read::read(&mut self.replies, buf).map_err(|_| ())
        }
    }

    fn reply(tag: u32, body: impl FnOnce(&mut tag::Writer)) -> Vec<u8> {
        let mut w = tag::Writer::new();
        w.u32(proto::command::REPLY).u32(tag);
        body(&mut w);
        wire::control_frame(w.as_bytes())
    }

    #[test]
    fn short_clip_triggers_drains_and_reports_only_heard_samples() {
        check_drain(4, 20, 3);
    }

    #[test]
    fn persistent_sink_latency_does_not_prevent_drain() {
        check_drain(2049, 32_000, 513);
    }

    fn check_drain(end: u64, sink_usec: u64, expected: u64) {
        let budget = Budget::new(4096).unwrap();
        let mut track = Pcm::new(48000, 2, &budget).unwrap();
        let samples: Vec<_> = (0..4 * end).map(|v| v as u8).collect();
        track.append_chunk(0, samples.len()).unwrap();
        let source = file(&samples);
        let mut replies = reply(0, |w| {
            w.u32(proto::VERSION);
        });
        replies.extend(reply(1, |w| {
            w.u32(7);
        }));
        replies.extend(reply(2, |w| {
            w.u32(0)
                .u32(9)
                .u32(8192)
                .u32(65536)
                .u32(16384)
                .u32(16384)
                .u32(4096)
                .sample_spec(tag::SampleSpec {
                    format: format::SAMPLE_S16LE,
                    rate: 48000,
                    channels: 2,
                })
                .channel_map(&[1, 2])
                .u32(0)
                .string("td-audio")
                .boolean(false)
                .usec(0)
                .format_info(format::ENCODING_PCM, &[]);
        }));
        let timing = |tag, read| {
            reply(tag, |w| {
                w.usec(sink_usec)
                    .usec(0)
                    .boolean(true)
                    .timeval(0, 0)
                    .timeval(0, 0)
                    .s64(read)
                    .s64(read)
                    .u64(0)
                    .u64(0);
            })
        };
        replies.extend(timing(3, 0));
        replies.extend(reply(4, |_| {})); // trigger
        replies.extend(timing(5, (end as i64 - 1) * 4));
        replies.extend(reply(6, |_| {})); // drain
        let mut sent = Vec::new();
        let client = Client::connect(
            Script {
                replies: &replies,
                sent: &mut sent,
            },
            "Video",
        )
        .unwrap();
        let signal = BudgetShared::new(&budget, Signal::new()).unwrap();
        let mut sound = Output {
            signal: Some(BudgetShared::try_clone(&signal).unwrap()),
            muted: false,
            end,
        };
        assert_eq!(sound.clock(1), Some(1));
        let play = signal.state.lock().unwrap().request.unwrap();
        signal
            .stream(&track, &source, play, client, |_| {})
            .unwrap();
        let mut decoder = wire::Decoder::new();
        decoder.push(&sent);
        let mut pcm = Vec::new();
        while let Some(frame) = decoder.next_frame() {
            if let wire::Frame::Data { pcm: bytes, .. } = frame.unwrap() {
                pcm.extend(bytes);
            }
        }
        assert_eq!(pcm, samples[4..]);
        assert_eq!(sound.clock(1), Some(expected)); // start + mixed - queued
        sound.reset();
        assert!(!signal.active(play));
        assert_eq!(sound.clock(0), Some(0));
        signal.publish(play, 4);
        assert_eq!(sound.clock(0), Some(0));
        sound.toggle();
        sound.reset();
        assert_eq!(sound.clock(0), None);
        sound.toggle();
        assert_eq!(sound.clock(end), None);
        assert_eq!(sound.clock(2), Some(2));
        signal.state.lock().unwrap().moved = Instant::now() - STALL;
        assert_eq!(sound.clock(2), None);
        assert_eq!(sound.label(), OFF);
    }
}
