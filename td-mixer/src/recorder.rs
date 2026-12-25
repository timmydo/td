//! Sound Recorder. One job at a time, with the local desktop owning the
//! microphone and the session user owning the resulting files.
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use td_pulse::{client::Client, proto::format, socket::UnixSocket, tag};
use td_ui::chrome::{Buttons, Status};
use td_ui::raster::{
    self, Composition, Draw, GlyphStyle, Primitive, Raster, Rect, Surface, INK, PAPER,
};
use td_ui::window::{Clipboard, Flow, Handler, Input, PointerPhase};

const DESKTOP: &str = "/run/td-compositor/1000/agent-picture";
const RATE: u32 = 16000;
const MAX_BYTES: usize = 302 * RATE as usize * 2;
const LABELS: &[&str] = &["Record", "Play", "Stop", "Test speakers", "Older", "Newer"];
const FAILED: &str = "Check microphone, mute and Sound settings";
const BINS: usize = 512;
const BAD_MEMO: &str = "Cannot read this memo";

#[derive(Default)]
struct Memo {
    id: u32,
    wave: Option<Waveform>,
}

struct Waveform {
    tenths: usize,
    peaks: [u16; BINS],
}

impl Waveform {
    // Equal time intervals, including the final sample. The worker reads
    // at most one interval at a time, even for a five-minute memo.
    fn read(mut pcm: impl Read, bytes: usize) -> Result<Self, &'static str> {
        if !valid(bytes) {
            return Err(BAD_MEMO);
        }
        let samples = bytes / 2;
        let mut peaks = [0; BINS];
        let mut buf = [0; 2 * (MAX_BYTES / 2).div_ceil(BINS)];
        let mut start = 0;
        for (i, peak) in peaks.iter_mut().enumerate() {
            let end = (i + 1) * samples / BINS;
            let part = buf.get_mut(..2 * (end - start)).ok_or(BAD_MEMO)?;
            pcm.read_exact(part).map_err(|_| BAD_MEMO)?;
            *peak = part
                .as_chunks::<2>()
                .0
                .iter()
                .map(|sample| i16::from_le_bytes(*sample).unsigned_abs())
                .max()
                .unwrap_or(0);
            start = end;
        }
        let tenths = (samples * 10 + RATE as usize / 2) / RATE as usize;
        Ok(Self { tenths, peaks })
    }

    fn summary<'a>(&self, buf: &'a mut [u8]) -> &'a str {
        let peak = self.peaks.iter().copied().max().unwrap_or(0);
        let seconds = self.tenths / 10;
        let mut level = [0; 40];
        let detail = match peak {
            0 => "Silence",
            32767.. => "Peak 0.0 dBFS   CLIPPING",
            _ => {
                let db = 20.0 * (f32::from(peak) / 32768.0).log10();
                let label = if peak < 128 { "   Quiet" } else { "" };
                if db > -0.05 {
                    "Peak > -0.1 dBFS"
                } else {
                    td_alloc::format_into(&mut level, format_args!("Peak {db:.1} dBFS{label}"))
                        .unwrap_or("")
                }
            }
        };
        td_alloc::format_into(
            buf,
            format_args!(
                "Length {:02}:{:02}.{}    {detail}",
                seconds / 60,
                seconds % 60,
                self.tenths % 10
            ),
        )
        .unwrap_or("")
    }

    fn emit(&self, rect: Rect, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let width = rect.width as usize;
        let bars = width.min(BINS);
        let middle = rect.y + i64::from(rect.height / 2);
        raster::fill(rect, raster::CHROME, damage, sink);
        raster::fill(
            Rect {
                y: middle,
                height: 1,
                ..rect
            },
            raster::BORDER,
            damage,
            sink,
        );
        for i in 0..bars {
            // Merge bins on narrow windows so a brief peak never disappears.
            let Some(group) = self.peaks.get(i * BINS / bars..(i + 1) * BINS / bars) else {
                continue;
            };
            let peak = group.iter().copied().max().unwrap_or(0);
            if peak == 0 {
                continue;
            }
            let amplitude = (f32::from(peak) / 32768.0).sqrt();
            let half = (amplitude * (rect.height.saturating_sub(1) / 2) as f32).ceil() as u32;
            let left = i * width / bars;
            let bar = Rect {
                x: rect.x + left as i64,
                y: middle - i64::from(half),
                width: ((i + 1) * width / bars - left) as u32,
                height: half * 2 + 1,
            };
            let ink = if peak >= 32767 {
                raster::MISSPELLED
            } else {
                raster::SELECTED
            };
            raster::fill(bar, ink, damage, sink);
        }
    }
}

impl Memo {
    fn load(directory: &str, id: u32) -> Self {
        // Keep an unreadable entry selected so browsing can move past it.
        let wave = if id == 0 {
            None
        } else {
            open_memo(directory, id)
                .and_then(|(file, bytes)| Waveform::read(file, bytes))
                .ok()
        };
        Self { id, wave }
    }
}

type Outcome = Result<Option<Memo>, &'static str>;

fn header(n: u32) -> [u8; 44] {
    let mut wav = [0; 44];
    let mut out = wav.as_mut_slice();
    for field in [
        b"RIFF".as_slice(),
        &(n.saturating_add(36)).to_le_bytes(),
        b"WAVEfmt ",
        &16u32.to_le_bytes(),
        &1u16.to_le_bytes(),
        &1u16.to_le_bytes(),
        &RATE.to_le_bytes(),
        &(RATE * 2).to_le_bytes(),
        &2u16.to_le_bytes(),
        &16u16.to_le_bytes(),
        b"data",
        &n.to_le_bytes(),
    ] {
        let _ = out.write_all(field);
    }
    wav
}

fn valid(n: usize) -> bool {
    (3200..=MAX_BYTES).contains(&n) && n.is_multiple_of(2)
}

fn receive(
    mut socket: UnixStream,
    admission: &impl td_alloc::Reservations,
) -> Result<Vec<u8>, &'static str> {
    socket
        .set_read_timeout(Some(Duration::from_secs(410)))
        .map_err(|_| FAILED)?;
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|_| FAILED)?;
    socket.write_all(&[22]).map_err(|_| FAILED)?;
    let mut size = [0; 4];
    let (first, rest) = size.split_first_mut().ok_or(FAILED)?;
    socket
        .read_exact(std::slice::from_mut(first))
        .map_err(|_| "Cancelled or local desktop unavailable")?;
    if *first != 0 {
        return Err(FAILED);
    }
    socket
        .set_read_timeout(Some(Duration::from_secs(6)))
        .map_err(|_| FAILED)?;
    socket.read_exact(rest).map_err(|_| FAILED)?;
    let n = u32::from_be_bytes(size) as usize;
    if !valid(n) {
        return Err(FAILED);
    }
    let mut pcm = td_alloc::filled_vec(admission, n, 0u8).map_err(|_| "Out of memory")?;
    socket
        .read_exact(&mut pcm)
        .map_err(|_| "Incomplete recording")?;
    Ok(pcm)
}

fn name<'a>(directory: &str, id: u32, buf: &'a mut [u8]) -> io::Result<&'a str> {
    td_alloc::format_into(buf, format_args!("{directory}/Memo-{id:04}.wav"))
        .map_err(|_| io::ErrorKind::InvalidInput.into())
}

fn find(directory: &str, current: u32, newer: bool) -> io::Result<u32> {
    let mut found = None;
    for entry in fs::read_dir(directory)? {
        let file = entry?;
        let filename = file.file_name();
        let Some(id) = filename
            .to_str()
            .and_then(|s| {
                s.strip_prefix("Memo-")?
                    .strip_suffix(".wav")?
                    .parse::<u32>()
                    .ok()
            })
            .filter(|&id| {
                id != 0 && (current == 0 || if newer { id > current } else { id < current })
            })
        else {
            continue;
        };
        let mut scratch = [0; 32];
        if filename
            != td_alloc::format_into(&mut scratch, format_args!("Memo-{id:04}.wav")).unwrap_or("")
            || !file.file_type()?.is_file()
        {
            continue;
        }
        found = Some(match found {
            Some(previous) if newer => id.min(previous),
            Some(previous) => id.max(previous),
            None => id,
        });
    }
    Ok(found.unwrap_or(current))
}

fn save(directory: &str, pcm: &[u8]) -> io::Result<u32> {
    let mut id = find(directory, 0, false)?;
    for _ in 0..100 {
        id = id.checked_add(1).ok_or(io::ErrorKind::AlreadyExists)?;
        let mut buf = [0; 4096];
        let path = name(directory, id, &mut buf)?;
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            other => other?,
        };
        if let Err(e) = file
            .write_all(&header(pcm.len() as u32))
            .and_then(|()| file.write_all(pcm))
            .and_then(|()| file.sync_all())
        {
            let _ = fs::remove_file(path);
            return Err(e);
        }
        return Ok(id);
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

// Repeat each mono sample in both channels over three 48 kHz frames.
fn stereo(mono: &[u8], output: &mut [u8]) {
    for (sample, frame) in mono
        .as_chunks::<2>()
        .0
        .iter()
        .zip(output.as_chunks_mut::<12>().0)
    {
        for copy in frame.as_chunks_mut::<2>().0 {
            copy.copy_from_slice(sample);
        }
    }
}

fn open_memo(directory: &str, id: u32) -> Result<(fs::File, usize), &'static str> {
    let bad = BAD_MEMO;
    let mut buf = [0; 4096];
    let path = name(directory, id, &mut buf).map_err(|_| bad)?;
    // Linux open flags below are the image target's UAPI.
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err("Reading memos requires td on x86-64");
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800) // O_NOFOLLOW | O_NONBLOCK
        .open(path)
        .map_err(|_| bad)?;
    let metadata = file.metadata().map_err(|_| bad)?;
    if !metadata.is_file() {
        return Err(bad);
    }
    let mut wav = [0; 44];
    file.read_exact(&mut wav).map_err(|_| bad)?;
    let left = usize::try_from(metadata.len())
        .ok()
        .and_then(|len| len.checked_sub(44))
        .filter(|&len| valid(len))
        .ok_or(bad)?;
    if wav != header(left as u32) {
        return Err(bad);
    }
    Ok((file, left))
}

fn play(directory: &str, id: u32, stop: Receiver<()>) -> Result<(), &'static str> {
    let bad = BAD_MEMO;
    let audio = "Check audio output in Sound";
    let (mut file, mut left) = open_memo(directory, id)?;
    let mut buf = [0; 2048];
    let mut socket = UnixSocket::connect(Path::new(td_mixer::SOCKET)).map_err(|_| audio)?;
    let limit = Duration::from_secs(4);
    socket.deadline_in(limit);
    let mut client = Client::connect(socket, "Sound Recorder").map_err(|_| audio)?;
    let playback = client
        .create_playback(
            tag::SampleSpec {
                format: format::SAMPLE_S16LE,
                rate: 48000,
                channels: 2,
            },
            &[format::FRONT_LEFT, format::FRONT_RIGHT],
            &[tag::text_property("media.name", "Voice memo")],
        )
        .map_err(|_| audio)?;
    let mut pcm = [0; 12288];
    while left != 0 {
        if !matches!(stop.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            return Ok(());
        }
        let n = left.min(buf.len());
        let mono = buf.get_mut(..n).ok_or(bad)?;
        file.read_exact(mono).map_err(|_| bad)?;
        let output = pcm.get_mut(..n * 6).ok_or(bad)?;
        stereo(mono, output);
        client.transport_mut().deadline_in(limit);
        client.write_all(&playback, output).map_err(|_| audio)?;
        left -= n;
    }
    client.transport_mut().deadline_in(limit);
    client.drain(&playback).map_err(|_| audio)?;
    client.delete_playback(playback).map_err(|_| audio)?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    Record,
    Play,
    Speakers,
    Older,
    Newer,
    Load,
}

impl Job {
    fn run(self, id: u32, stop: Receiver<()>, admission: &impl td_alloc::Reservations) -> Outcome {
        if self == Job::Speakers {
            return if std::process::Command::new("/bin/td-audio")
                .args(["play", "1000"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
            {
                Ok(None)
            } else {
                Err("Speaker test failed. Check Sound settings")
            };
        }
        let fail = "Cannot open ~/Recordings";
        let home = std::env::var("HOME").map_err(|_| fail)?;
        if !Path::new(&home).is_absolute() {
            return Err(fail);
        }
        let mut buf = [0; 4096];
        let directory =
            td_alloc::format_into(&mut buf, format_args!("{home}/Recordings")).map_err(|_| fail)?;
        if let Err(e) = fs::DirBuilder::new().mode(0o700).create(directory) {
            if e.kind() != io::ErrorKind::AlreadyExists
                || !fs::symlink_metadata(directory).is_ok_and(|meta| meta.is_dir())
            {
                return Err(fail);
            }
        }
        match self {
            Job::Record => {
                let socket =
                    UnixStream::connect(DESKTOP).map_err(|_| "Local desktop unavailable")?;
                let pcm = receive(socket, admission)?;
                let wave = Waveform::read(pcm.as_slice(), pcm.len())?;
                let id =
                    save(directory, &pcm).map_err(|_| "Could not save memo. Check disk space")?;
                Ok(Some(Memo {
                    id,
                    wave: Some(wave),
                }))
            }
            Job::Play => play(directory, id, stop).map(|()| None),
            Job::Older | Job::Newer | Job::Load => {
                let id = find(directory, id, self == Job::Newer).map_err(|_| fail)?;
                Ok(Some(Memo::load(directory, id)))
            }
            Job::Speakers => Ok(None),
        }
    }
}

struct Work {
    job: Job,
    stop: mpsc::SyncSender<()>,
    done: Receiver<Outcome>,
}
struct Recorder {
    surface: Surface,
    memo: Memo,
    work: Option<Work>,
    status: &'static str,
    redraw: bool,
    budget: td_alloc::Budget,
}

impl Recorder {
    fn start(&mut self, job: Job) {
        if self.work.is_some()
            || (self.memo.id == 0 && matches!(job, Job::Play | Job::Older | Job::Newer))
        {
            return;
        }
        self.redraw = true;
        let id = self.memo.id;
        let (stop, commands) = mpsc::sync_channel(1);
        let (reply, done) = mpsc::sync_channel(1);
        self.status = "Cannot start audio worker";
        let Ok(admission) = self.budget.try_clone() else {
            return;
        };
        if std::thread::Builder::new()
            .spawn(move || {
                let _ = reply.send(job.run(id, commands, &admission));
            })
            .is_err()
        {
            return;
        }
        self.work = Some(Work { job, stop, done });
        self.status = match job {
            Job::Record => "Waiting for local microphone confirmation",
            Job::Play => "Playing memo",
            Job::Speakers => "Testing speakers",
            _ => "Opening recordings",
        };
    }

    fn buttons(&self) -> Buttons<'static> {
        Buttons::new(self.surface, 0, LABELS)
    }

    fn activate(&mut self, index: usize) {
        match index {
            0 => self.start(Job::Record),
            1 => self.start(Job::Play),
            2 => {
                if let Some(play) = self.work.as_ref().filter(|w| w.job == Job::Play) {
                    let _ = play.stop.try_send(());
                }
            }
            3 => self.start(Job::Speakers),
            4 => self.start(Job::Older),
            5 => self.start(Job::Newer),
            _ => {}
        }
    }
}

impl Handler for Recorder {
    fn app_id(&self) -> &str {
        "td-recorder"
    }
    fn title(&self) -> &str {
        "Sound Recorder"
    }
    fn input(&mut self, input: Input<'_>, _: &mut dyn Clipboard) -> Flow {
        match input {
            Input::Close | Input::Key { chord: "C-q", .. } => return Flow::Quit,
            Input::Resize(surface) => {
                self.surface = surface;
                self.redraw = true;
            }
            Input::Key {
                chord,
                repeat: false,
            } => match chord {
                "r" | "R" => self.activate(0),
                " " | "Return" => self.activate(if self.work.is_some() { 2 } else { 1 }),
                "t" | "T" => self.activate(3),
                "Left" => self.activate(4),
                "Right" => self.activate(5),
                _ => {}
            },
            Input::Pointer {
                phase: PointerPhase::Press,
                x,
                y,
                ..
            } => {
                if let Some(index) = self.buttons().hit(x, y) {
                    self.activate(index);
                }
            }
            _ => {}
        }
        Flow::Continue
    }
    fn poll(&mut self, _: u64) -> Flow {
        if let Some(work) = &self.work {
            let result = match work.done.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return Flow::Continue,
                Err(_) => Err("Audio worker stopped"),
            };
            self.status = match result {
                Ok(None) => "Ready",
                Ok(Some(memo)) => {
                    let same = memo.id == self.memo.id;
                    self.memo = memo;
                    match work.job {
                        Job::Record => "Saved. Press Space to listen",
                        Job::Newer if same => "Newest memo",
                        Job::Older if same => "Oldest memo",
                        _ => "Ready",
                    }
                }
                Err(message) => message,
            };
            self.work = None;
            self.redraw = true;
        }
        Flow::Continue
    }
    fn wait_ms(&self, _: u64) -> u64 {
        if self.work.is_some() {
            100
        } else {
            1000
        }
    }
    fn needs_redraw(&self) -> bool {
        self.redraw
    }
    fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<(), String> {
        self.surface = surface;
        self.redraw = false;
        raster
            .paint(self, surface.bounds())
            .map_err(|e| td_alloc::format_in(&self.budget, format_args!("{e}")).unwrap_or_default())
    }
}

impl Composition for Recorder {
    fn surface(&self) -> Surface {
        self.surface
    }
    fn emit(&self, damage: Rect, sink: &mut dyn FnMut(Draw)) {
        let bounds = self.surface.bounds();
        sink(Draw {
            clip: damage,
            primitive: Primitive::Fill {
                rect: bounds,
                color: PAPER,
            },
        });
        let idle = self.work.is_none();
        let play = self.work.as_ref().is_some_and(|w| w.job == Job::Play);
        let has = idle && self.memo.id != 0;
        let buttons = self.buttons();
        buttons.emit(
            [
                (idle, idle),
                (false, has),
                (play, play),
                (false, idle),
                (false, has),
                (false, has),
            ],
            damage,
            sink,
        );
        let s = self.surface.scale;
        let mut scratch = [0; 64];
        let name = if self.memo.id == 0 {
            "No saved memos"
        } else {
            td_alloc::format_into(
                &mut scratch,
                format_args!("~/Recordings/Memo-{:04}.wav", self.memo.id),
            )
            .unwrap_or("")
        };
        let step = s.value() as i64;
        let top = i64::from(buttons.rect().height);
        let room = (Status::new(self.surface).rect().y - top) / step;
        let mut summary = [0; 80];
        let detail = match &self.memo.wave {
            Some(wave) => wave.summary(&mut summary),
            None if self.memo.id == 0 => "Press R to record or test your microphone",
            None => BAD_MEMO,
        };
        let help = [
            "R  Record     Space  Play / stop",
            "Left / Right  Browse     T  Test speakers",
        ];
        let show_help = room >= 156 || self.memo.wave.is_none();
        let bottom = if show_help { room - 58 } else { room - 10 };
        if let Some(wave) = &self.memo.wave {
            if bottom >= 78 {
                wave.emit(
                    Rect {
                        x: 16 * step,
                        y: top + 60 * step,
                        width: bounds.width.saturating_sub(32 * step as u32),
                        height: ((bottom - 60) * step) as u32,
                    },
                    damage,
                    sink,
                );
            }
        }
        for (dy, line) in [(10, name), (34, detail)].into_iter().chain(
            help.into_iter()
                .enumerate()
                .filter(|_| show_help)
                .map(|(i, line)| (bottom.max(60) + 8 + i as i64 * 22, line)),
        ) {
            if dy + 16 > room {
                continue;
            }
            raster::text_run(
                s,
                line.chars(),
                (16 * step, top + dy * step),
                bounds,
                GlyphStyle::medium(INK, PAPER),
                damage,
                sink,
            );
        }
        Status::new(self.surface).emit(self.status.chars(), damage, sink);
    }
}

pub fn run() -> Result<(), String> {
    let budget = td_alloc::Budget::new(usize::MAX).map_err(|_| String::new())?;
    let surface = super::window::surface(&budget, 560, 260)?;
    let mut recorder = Recorder {
        surface,
        memo: Memo::default(),
        work: None,
        status: "",
        redraw: true,
        budget,
    };
    let stream = super::window::connect()?;
    recorder.start(Job::Load);
    super::window::show(&mut recorder, "td-recorder", stream)
}

#[cfg(test)]
#[path = "../../td-fs/src/temp_dir.rs"]
mod temp_dir;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn numbered_private_waves_reopen_in_order_and_never_replace_an_entry() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = temp_dir::TempDir::new("memos").unwrap();
        let dir = root.path().to_str().unwrap();
        let pcm = [3; 3200];
        assert_eq!(save(dir, &pcm).unwrap(), 1);
        let first = root.path().join("Memo-0001.wav");
        symlink(&first, root.path().join("Memo-0002.wav")).unwrap();
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        assert_eq!(
            play(dir, 2, mpsc::channel().1),
            Err("Cannot read this memo")
        );
        assert_eq!(save(dir, &[4; 6400]).unwrap(), 3);
        assert_eq!(find(dir, 0, false).unwrap(), 3);
        assert_eq!(find(dir, 3, false).unwrap(), 1);
        assert_eq!(find(dir, 1, true).unwrap(), 3);
        assert_eq!(
            fs::metadata(&first).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let wav = fs::read(first).unwrap();
        assert_eq!(&wav[..12], b"RIFF\xa4\x0c\0\0WAVE");
        assert_eq!(&wav[20..28], b"\x01\0\x01\0\x80>\0\0");
        assert_eq!(&wav[36..44], b"data\x80\x0c\0\0");
        assert_eq!(&wav[44..], pcm);
    }

    #[test]
    fn waveform_distinguishes_silence_quiet_and_full_scale() {
        let mut buf = [0; 80];
        let mut pcm = [0; 3202];
        let silent = Waveform::read(pcm.as_slice(), pcm.len()).unwrap();
        assert_eq!(silent.summary(&mut buf), "Length 00:00.1    Silence");
        assert!(Waveform::read(&pcm[..3200], pcm.len()).is_err());
        pcm[..2].copy_from_slice(&(-32i16).to_le_bytes());
        let quiet = Waveform::read(pcm.as_slice(), pcm.len()).unwrap();
        assert!(quiet.summary(&mut buf).contains("-60.2 dBFS   Quiet"));
        pcm[3200..].copy_from_slice(&32766i16.to_le_bytes());
        let near = Waveform::read(pcm.as_slice(), pcm.len()).unwrap();
        assert!(near.summary(&mut buf).ends_with("Peak > -0.1 dBFS"));
        pcm[3200..].copy_from_slice(&i16::MIN.to_le_bytes());
        let loud = Waveform::read(pcm.as_slice(), pcm.len()).unwrap();
        assert_eq!(loud.peaks[0], 32);
        assert_eq!(loud.peaks[BINS - 1], 32768);
        assert!(loud.summary(&mut buf).contains("0.0 dBFS   CLIPPING"));

        // Even a two-pixel window keeps the first and last peaks distinct.
        let rect = Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 41,
        };
        let mut bars = Vec::new();
        loud.emit(rect, rect, &mut |draw| {
            if let Primitive::Fill {
                rect,
                color: raster::SELECTED | raster::MISSPELLED,
            } = draw.primitive
            {
                bars.push((rect.x, rect.height));
            }
        });
        assert_eq!(bars, [(0, 3), (1, 41)]);
    }

    #[test]
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn saved_memos_show_their_own_length_and_peak_or_no_preview() {
        let root = temp_dir::TempDir::new("memo-preview").unwrap();
        let dir = root.path().to_str().unwrap();
        save(dir, &[0; 3200]).unwrap();
        let mut pcm = vec![0; 32000 * 61 + 16000];
        pcm[32000..32002].copy_from_slice(&16384i16.to_le_bytes());
        save(dir, &pcm).unwrap();
        let latest = Memo::load(dir, find(dir, 0, false).unwrap());
        let mut buf = [0; 80];
        assert_eq!(
            latest.wave.unwrap().summary(&mut buf),
            "Length 01:01.5    Peak -6.0 dBFS"
        );
        let older = Memo::load(dir, find(dir, latest.id, false).unwrap());
        assert_eq!(older.wave.unwrap().tenths, 1);
        fs::write(root.path().join("Memo-0002.wav"), [0; 3244]).unwrap();
        let bad = Memo::load(dir, find(dir, older.id, true).unwrap());
        assert_eq!(bad.id, 2);
        assert!(bad.wave.is_none());
        assert_eq!(find(dir, bad.id, false).unwrap(), 1);
    }

    #[test]
    fn only_complete_bounded_memos_are_accepted() {
        for (size, attempts, ok) in [
            (3200u32, 1, true),
            (3200, 0, false),
            (3202, 1, false),
            (3201, 1, false),
            (2, 1, false),
            (MAX_BYTES as u32 + 2, 1, false),
        ] {
            let (client, mut desktop) = UnixStream::pair().unwrap();
            desktop.write_all(&size.to_be_bytes()).unwrap();
            desktop.write_all(&[5; 3200]).unwrap();
            desktop.shutdown(std::net::Shutdown::Write).unwrap();
            let result = receive(client, &td_alloc::Alloc::new(attempts));
            let mut op = [0];
            desktop.read_exact(&mut op).unwrap();
            assert_eq!(op, [22]);
            assert_eq!(result.is_ok(), ok);
            if ok {
                assert_eq!(result.unwrap(), [5; 3200]);
            }
        }
    }

    #[test]
    fn playback_preserves_duration_channels_and_sample_bytes() {
        let mut output = [0; 24];
        stereo(&[0, 128, 255, 127], &mut output);
        assert_eq!(&output[..12], [0, 128].repeat(6));
        assert_eq!(&output[12..], [255, 127].repeat(6));
    }

    #[test]
    fn recorder_paints_and_hits_the_same_buttons() {
        let budget = td_alloc::Budget::new(usize::MAX).unwrap();
        let surface = super::super::window::surface(&budget, 560, 260).unwrap();
        let recorder = Recorder {
            budget,
            surface,
            memo: Memo {
                id: 3,
                wave: Some(Waveform::read(&[0, 64].repeat(1600)[..], 3200).unwrap()),
            },
            work: None,
            status: "Ready",
            redraw: true,
        };
        for index in 0..LABELS.len() {
            let button = recorder.buttons().button(index).unwrap().rect();
            assert_eq!(recorder.buttons().hit(button.x, button.y), Some(index));
        }
        let mut text = String::new();
        let mut bars = 0;
        recorder.emit(surface.bounds(), &mut |draw| match draw.primitive {
            Primitive::Glyph { scalar, .. } => text.push(scalar),
            Primitive::Fill {
                color: raster::SELECTED,
                rect,
            } if rect.y > 60 => bars += 1,
            _ => {}
        });
        assert!(text.contains("Length 00:00.1    Peak -6.0 dBFS"));
        assert_eq!(bars, BINS);
        td_ui::driven::paint_in(&recorder.budget, &recorder).unwrap();
    }
}
