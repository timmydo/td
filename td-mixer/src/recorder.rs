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
type Outcome = Result<u32, &'static str>;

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

fn play(directory: &str, id: u32, stop: Receiver<()>) -> Outcome {
    let bad = "Cannot read this memo";
    let audio = "Check audio output in Sound";
    let mut buf = [0; 4096];
    let path = name(directory, id, &mut buf).map_err(|_| bad)?;
    // Linux open flags below are the image target's UAPI.
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return Err("Playback requires td on x86-64");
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
    let mut left = usize::try_from(metadata.len())
        .ok()
        .and_then(|len| len.checked_sub(44))
        .filter(|&len| valid(len))
        .ok_or(bad)?;
    if wav != header(left as u32) {
        return Err(bad);
    }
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
            return Ok(id);
        }
        let n = left.min(2048);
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
    Ok(id)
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
                Ok(id)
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
                save(directory, &pcm).map_err(|_| "Could not save memo. Check disk space")
            }
            Job::Play => play(directory, id, stop),
            Job::Older | Job::Newer | Job::Load => {
                find(directory, id, self == Job::Newer).map_err(|_| fail)
            }
            Job::Speakers => Ok(id),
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
    id: u32,
    work: Option<Work>,
    status: &'static str,
    redraw: bool,
    budget: td_alloc::Budget,
}

impl Recorder {
    fn start(&mut self, job: Job) {
        if self.work.is_some()
            || (self.id == 0 && matches!(job, Job::Play | Job::Older | Job::Newer))
        {
            return;
        }
        self.redraw = true;
        let id = self.id;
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
                Ok(id) => {
                    let same = id == self.id;
                    self.id = id;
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
        let has = idle && self.id != 0;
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
        let name = if self.id == 0 {
            "No saved memos"
        } else {
            td_alloc::format_into(
                &mut scratch,
                format_args!("~/Recordings/Memo-{:04}.wav", self.id),
            )
            .unwrap_or("")
        };
        let step = s.value() as i64;
        let top = i64::from(buttons.rect().height);
        for (dy, line) in [
            (20, name),
            (60, "R  Record a voice memo or check the mic"),
            (86, "Space  Play / stop     T  Test speakers"),
            (112, "Left / Right  Browse saved memos"),
        ] {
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
        id: 0,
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
            id: 3,
            work: None,
            status: "Ready",
            redraw: true,
        };
        for index in 0..LABELS.len() {
            let button = recorder.buttons().button(index).unwrap().rect();
            assert_eq!(recorder.buttons().hit(button.x, button.y), Some(index));
        }
        td_ui::driven::paint_in(&recorder.budget, &recorder).unwrap();
    }
}
