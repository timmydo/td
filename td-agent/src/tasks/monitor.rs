//! One sampler for all waiting conversations. No provider, image or disk
//! access on the sample path. The jailed worker only sees visible text.
use crate::desktop_worker;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};
use td_alloc::Alloc;

pub(super) use td_agent_prompt::WATCH_TARGETS as TARGETS;
const MAX: usize = 61440;
pub(super) type Digest = [u8; 32];
type Samples = [Option<Digest>; TARGETS.len()];

pub(super) struct Monitor {
    tx: SyncSender<(u8, super::Group)>,
    rx: Receiver<(super::Group, io::Result<Samples>)>,
}
impl Monitor {
    pub(super) fn start() -> io::Result<Self> {
        let (tx, requests) = mpsc::sync_channel::<(u8, super::Group)>(1);
        let (answers, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new().spawn(move || {
            let a = Alloc::UNLIMITED;
            let mut worker = None;
            let mut previous = 0u8;
            while let Ok((mask, group)) = requests.recv() {
                if previous & !mask != 0 && reset(&mut worker, previous & !mask).is_err() {
                    worker = None;
                }
                previous = mask;
                let samples = sample(&a, &mut worker, mask);
                if samples.is_err() {
                    worker = None;
                }
                if answers.send((group, samples)).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self { tx, rx })
    }
    pub(super) fn poll(
        &self,
        mask: u8,
        group: super::Group,
    ) -> (super::Group, io::Result<Samples>) {
        let result = match self.rx.try_recv() {
            Ok(answer) => answer,
            Err(mpsc::TryRecvError::Empty) => (group, Ok([None; TARGETS.len()])),
            Err(_) => return (group, Err(io::ErrorKind::BrokenPipe.into())),
        };
        if matches!(
            self.tx.try_send((mask, group)),
            Err(TrySendError::Disconnected(_))
        ) {
            return (group, Err(io::ErrorKind::BrokenPipe.into()));
        }
        result
    }
}

fn reset(worker: &mut Option<UnixStream>, mask: u8) -> io::Result<()> {
    if let Some(link) = worker {
        for n in 0..TARGETS.len() {
            if mask & (1 << n) != 0 {
                link.write_all(&[n as u8])?;
                desktop_worker::send(link, b"")?;
                link.read_exact(&mut [0; 32])?;
            }
        }
    }
    Ok(())
}

fn sample(a: &Alloc, worker: &mut Option<UnixStream>, mask: u8) -> io::Result<Samples> {
    let mut result = [None; TARGETS.len()];
    let mut buf = [0; MAX];
    for (n, slot) in result.iter_mut().enumerate() {
        if mask & (1 << n) == 0 {
            continue;
        }
        let Some(mut seat) = crate::screen::connect(Path::new(crate::screen::ENDPOINT), 19) else {
            *worker = None;
            return Ok([None; TARGETS.len()]);
        };
        let mut size = [0; 2];
        if seat
            .write_all(&[n as u8])
            .and_then(|()| seat.read_exact(&mut size))
            .is_err()
        {
            *worker = None;
            return Ok([None; TARGETS.len()]);
        }
        let len = usize::from(u16::from_be_bytes(size));
        if len == 0 && worker.is_none() {
            continue;
        }
        let bytes = buf.get_mut(..len).ok_or(io::ErrorKind::InvalidData)?;
        if seat.read_exact(bytes).is_err() {
            *worker = None;
            return Ok([None; TARGETS.len()]);
        }
        if worker.is_none() {
            let mut stream = desktop_worker::launch(a)?;
            desktop_worker::send(&mut stream, b"monitor")?;
            *worker = Some(stream);
        }
        let link = worker.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        link.write_all(&[n as u8])?;
        desktop_worker::send(link, bytes)?;
        let mut digest = [0; 32];
        link.read_exact(&mut digest)?;
        *slot = (digest != [0; 32]).then_some(digest);
    }
    Ok(result)
}

// Strip only the protocol header. Leave room for the full decimal
// revision even when a frame was clipped at the 4096 byte limit.
fn watch_text(text: &str) -> &str {
    for prefix in ["Actions ", "Web view ", "Terminal view "] {
        if let Some(tail) = text.strip_prefix(prefix) {
            let body = tail.trim_start_matches(|ch: char| ch.is_ascii_digit());
            if tail.len() > body.len() && body.starts_with([' ', '\n']) && body.contains('\n') {
                return body
                    .get(..body.floor_char_boundary(4000))
                    .unwrap_or_default();
            }
        }
    }
    text
}
#[derive(Default)]
struct Change(Option<(Instant, Digest)>);
impl Change {
    fn observe(&mut self, now: Instant, text: &str, terminal: bool) -> Digest {
        let mut hash = crate::sha256::Sha256::new();
        if text.is_empty() || (terminal && !crate::screen::session::settled(text, Duration::MAX)) {
            self.0 = None;
            return [0; 32];
        }
        for part in text.split('\0') {
            hash.update(watch_text(part).as_bytes());
            hash.update(&[0]);
        }
        let digest = hash.finalize();
        let since = match self.0 {
            Some((time, last)) if last == digest => time,
            _ => {
                self.0 = Some((now, digest));
                now
            }
        };
        let elapsed = now.saturating_duration_since(since);
        let settled = if terminal {
            crate::screen::session::settled(text, elapsed)
        } else {
            elapsed >= Duration::from_secs(2)
        };
        if settled {
            digest
        } else {
            [0; 32]
        }
    }
}

pub(crate) fn worker(input: &mut impl Read, out: &mut impl Write) -> io::Result<()> {
    let mut changes = [const { Change(None) }; TARGETS.len()];
    let mut buf = [0; MAX];
    let mut n = [0];
    while input.read(&mut n)? == 1 {
        let [tag] = n;
        let change = changes
            .get_mut(usize::from(tag))
            .ok_or(io::ErrorKind::InvalidData)?;
        let text = desktop_worker::read(input, &mut buf)?;
        let target =
            td_agent_prompt::WatchTarget::from_tag(tag).ok_or(io::ErrorKind::InvalidData)?;
        let digest = change.observe(Instant::now(), text, target.terminal);
        out.write_all(&digest)?;
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_watch_normalizes_only_frame_headers() {
        assert_eq!(watch_text("Actions 12 pending"), "Actions 12 pending");
        let full = "x".repeat(4096);
        let frame = |n| format!("Actions {n} open\nActions 12 pending\n{full}");
        let a = frame(9);
        let b = frame(10);
        assert_eq!(a.get(..4096).map(watch_text), b.get(..4096).map(watch_text));
        assert!(watch_text(&a).contains("Actions 12 pending"));
    }

    #[test]
    fn desktop_watch_restarts_after_hidden_intervals() {
        let now = Instant::now();
        let mut change = Change::default();
        let mut step = |sec, text| change.observe(now + Duration::from_secs(sec), text, false);
        assert_eq!(step(0, "Web view 1\nActions 12 pending"), [0; 32]);
        assert_ne!(step(3, "Web view 1\nActions 12 pending"), [0; 32]);
        assert_eq!(step(4, "Web view 1\nActions 13 pending"), [0; 32]);
        step(5, "");
        assert_eq!(step(20, "Web view 1\nActions 13 pending"), [0; 32]);
    }
    #[test]
    fn desktop_watch_wakes_only_on_stable_content() {
        let long = format!("Terminal view 9\n{}esc to interrupt", "x".repeat(4010));
        let mut busy = Change::default();
        let start = Instant::now();
        busy.observe(start, &long, true);
        assert_eq!(
            busy.observe(start + Duration::from_secs(10), &long, true),
            [0; 32]
        );
        let idle = long.trim_end_matches("esc to interrupt");
        assert_eq!(
            busy.observe(start + Duration::from_secs(11), idle, true),
            [0; 32]
        );
        assert_ne!(
            busy.observe(start + Duration::from_secs(17), idle, true),
            [0; 32]
        );
        let mut change = Change::default();
        let now = Instant::now();
        let later = |seconds| now + Duration::from_secs(seconds);
        assert_eq!(change.observe(now, "esc to interrupt", true), [0; 32]);
        assert_eq!(change.observe(later(20), "esc to interrupt", true), [0; 32]);
        assert_eq!(change.observe(later(22), "finished", true), [0; 32]);
        let ready = change.observe(later(29), "finished", true);
        assert_ne!(ready, [0; 32]);
        assert_eq!(change.observe(later(30), "finished", true), ready);
        assert_eq!(change.observe(later(31), "new mail", false), [0; 32]);
        assert_ne!(change.observe(later(33), "new mail", false), ready);
    }
}
