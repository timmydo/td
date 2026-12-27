//! The daemon: a Unix socket, a set of client sessions, and one PCM.
//!
//! applications/audio.md#the-daemon-and-its-account fixes the shape. The socket is
//! `/run/td-audio/native`, in a directory `td-seatd` creates and this daemon does not: "`td-seatd`
//! **creates the directory only**; it cannot create a listening socket and exit, because a
//! listening socket dies with the process that holds it unless it is passed on, and nothing here
//! passes descriptors between units. The daemon binds its own socket." The directory is 0755 and
//! the socket is 0666, and the gate is `SO_PEERCRED` rather than mode bits, "in code that can say
//! why it refused".
//!
//! One audio thread. Audio arrives from clients, is summed, and is handed to
//! the device; a second would buy nothing but a lock around the mixer. (A
//! helper thread writes the kept state, `crate::state`, and touches nothing
//! else.) The
//! wait is one `poll(2)` over the listener, every client, and the PCM together,
//! so a client that writes and a device that drains are the same event loop.

use crate::alsa::Shape;
use crate::device::Microphones;
use crate::mixer::Mixer;
use crate::output::OutputSet;
use crate::proto::{error, subscription};
use crate::session::{Disconnect, GlobalRequest, Session};
use crate::sink::{is_gone, is_underrun, AudioSink, Spec};
use crate::sys::{self, Interest, PollSet};
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// applications/audio.md#the-daemon-and-its-account: "its socket lives at `/run/td-audio/native`".
pub const SOCKET_PATH: &str = "/run/td-audio/native";

const VOICE_PATH: &str = "/run/td-voice/record";
const CLIP_BYTES: usize = 60 * 16000 * 2;

fn voice_listener() -> io::Result<UnixListener> {
    let path = Path::new(VOICE_PATH);
    remove_stale_socket(path)?;
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE))?;
    Ok(listener)
}

/// A clip's rate, mono.
const CLIP_RATE: u32 = 16_000;

/// One microphone's frames, averaged to mono 16 kHz. Each output sample is
/// the mean of the time it spans, an input frame counting for the part of it
/// inside: at 48 kHz, of three frames. The partial sum is kept across reads,
/// since a read need not end on an output sample.
#[derive(Default)]
struct Mono {
    sum: i64,
    /// How much of an output sample `sum` holds, `rate` being all of it.
    held: u32,
    bytes: usize,
}

impl Mono {
    fn downsample(
        &mut self,
        shape: Shape,
        pcm: &[u8],
        out: &mut [u8],
        gain: f32,
    ) -> io::Result<()> {
        let width = shape.format.bytes();
        let channels = shape.channels as usize;
        let frames = pcm.chunks_exact(width.saturating_mul(channels).max(1));
        if shape.rate == 0 || channels == 0 || !frames.remainder().is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // A whole output sample, every channel at full scale 32 bits.
        let whole = f64::from(shape.rate) * f64::from(shape.channels) * 65_536.0;
        for frame in frames {
            let mut mixed = 0i64;
            for sample in frame.chunks_exact(width) {
                // The sample's bytes are the high ones of 32 bits.
                let mut word = [0; 4];
                word.get_mut(4usize.saturating_sub(width)..)
                    .filter(|high| high.len() == sample.len())
                    .ok_or(io::ErrorKind::InvalidData)?
                    .copy_from_slice(sample);
                mixed += i64::from(i32::from_le_bytes(word));
            }
            let mut left = CLIP_RATE;
            while left > 0 {
                let part = left.min(shape.rate - self.held);
                self.sum += mixed * i64::from(part);
                self.held += part;
                left -= part;
                if self.held == shape.rate {
                    let end = self.bytes + 2;
                    // The float-to-integer cast saturates boosted samples at both rails.
                    let sample = (self.sum as f64 * f64::from(gain) / whole) as i16;
                    out.get_mut(self.bytes..end)
                        .ok_or(io::ErrorKind::InvalidData)?
                        .copy_from_slice(&sample.to_le_bytes());
                    self.bytes = end;
                    self.held = 0;
                    self.sum = 0;
                }
            }
        }
        Ok(())
    }
}

fn record_from<R: Read>(
    mut stream: UnixStream,
    mut clip: Vec<u8>,
    gain: f32,
    open: impl FnOnce() -> io::Result<(R, Shape)>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    let mut begin = [0];
    stream.read_exact(&mut begin)?;
    let seconds = match begin {
        [3] => 62,  // One minute plus time for the stop request.
        [4] => 302, // Five-minute memo plus time for the stop request.
        _ => return Ok(()),
    };
    let limit = if begin == [3] {
        CLIP_BYTES
    } else {
        seconds as usize * 32000
    };
    stream.set_nonblocking(true)?;
    let start = Instant::now();
    let (mut file, shape) = open()?;
    let mut mono = Mono::default();
    let mut sent = 0;
    let mut buffer = [0; 8192];
    // Whole frames, as the device requires, and at most 40 ms: with an
    // unsent tail under 6400 bytes the clip buffer holds it at any rate.
    let frame = shape.format.bytes().saturating_mul(shape.channels as usize);
    let frames = (shape.rate as usize / 25).min(buffer.len() / frame.max(1));
    let room = buffer
        .get_mut(..frames * frame)
        .ok_or(io::ErrorKind::InvalidData)?;
    loop {
        if start.elapsed() >= Duration::from_secs(seconds) {
            return Ok(());
        }
        let mut stop = [0];
        match stream.read(&mut stop) {
            Ok(1) if stop == [1] => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            _ => return Ok(()),
        }
        if sent == limit {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        match file.read(room) {
            Ok(0) => return Ok(()),
            Ok(n) => mono.downsample(
                shape,
                room.get(..n).ok_or(io::ErrorKind::InvalidData)?,
                &mut clip,
                gain,
            )?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(e) => return Err(e),
        }
        // Stream 200 ms at a time. The final length starts with zero.
        mono.bytes = mono.bytes.min(limit - sent);
        if mono.bytes >= 6400 {
            stream.set_nonblocking(false)?;
            stream.set_write_timeout(Some(Duration::from_millis(300)))?;
            stream.write_all(&[255])?;
            stream.write_all(clip.get(..6400).ok_or(io::ErrorKind::InvalidData)?)?;
            sent += 6400;
            // Keep just the unsent tail, including across device periods.
            clip.copy_within(6400..mono.bytes, 0);
            mono.bytes -= 6400;
            stream.set_nonblocking(true)?;
        }
    }
    drop(file);
    if sent + mono.bytes < 3200 {
        return Ok(());
    }
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(&((sent + mono.bytes) as u32).to_be_bytes())?;
    stream.write_all(clip.get(..mono.bytes).ok_or(io::ErrorKind::InvalidData)?)
}

/// applications/audio.md#the-daemon-and-its-account: "the socket is 0666", because the gate is
/// `SO_PEERCRED` and not the mode. A 0600 socket would exclude the jailed app this exists to serve.
pub const SOCKET_MODE: u32 = 0o666;

/// The human seat user; deployment policy separately admits the audio service
/// and the immutable assigned Firefox UID (applications/audio.md#the-daemon-and-its-account).
pub const SEAT_UID: u32 = 1000;

/// The most clients this daemon will hold at once.
///
/// Not politeness: every accepted connection costs a decoder buffer and a poll
/// slot, and a local process can call `connect(2)` in a loop. Refusing the
/// N+1st is a bounded failure; running out of descriptors takes the audio down
/// for everyone already playing.
pub const MAX_CLIENTS: usize = 32;

/// One kernel-authenticated process may not reserve the whole connection
/// table. Multiple Pulse contexts are ordinary; thirty-two from one pid are a
/// slot-exhaustion attack.
pub const MAX_CLIENTS_PER_PID: usize = 4;

/// The most connections one pass will take off the backlog.
///
/// The socket is 0666 by design, so a uid the policy REFUSES can still keep the
/// backlog non-empty. Without a budget, `accept` returns only when the backlog
/// drains, and a peer that reconnects in a loop keeps the pass from ever
/// reaching the device — the daemon stops playing audio while doing nothing but
/// refusing. Enough to fill the table in one pass, and then the device gets its
/// turn.
pub const MAX_ACCEPTS_PER_PASS: usize = MAX_CLIENTS;

/// How long a connection may stay unauthenticated.
///
/// A peer that connects and sends nothing is never readable, never hangs up and
/// owes nothing, so no other path drops it. Thirty-two of those hold the table
/// shut against every real client, at the cost of one `connect(2)` apiece.
///
/// Measured on `Instant`, not on the clock the timing replies use. A deadline
/// read from the wall clock is one an NTP correction can move: a step backwards
/// holds every unauthenticated peer until the clock catches up, and a step
/// forwards drops them all at once.
pub const AUTH_DEADLINE: Duration = Duration::from_secs(10);

/// A complete local protocol frame must arrive within this monotonic window.
/// The descriptor bounds memory, while this bounds how long a peer may reserve
/// that memory and an admission slot by trickling or abandoning its body.
pub const FRAME_DEADLINE: Duration = Duration::from_secs(5);

/// How long one wait may block. A period at 48 kHz is about 21 ms, so this is
/// generous enough to be a backstop rather than a poll rate.
pub const WAIT_MS: i32 = 100;

/// How long a resumed ring must stop growing before it starts short of
/// primed: one idle wake, five periods, and well under the 170 ms a full
/// ring would have held.
const SWITCH_SETTLE: Duration = Duration::from_millis(WAIT_MS as u64);

/// The most bytes read from one client per pass.
const READ_CHUNK: usize = 64 * 1024;

/// The one application whose account may connect.
const BROWSER: &str = "firefox";

/// What an admitted peer may reach beyond its own streams, fixed at accept
/// from its kernel uid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The daemon's own uid and the seat user: every connection's streams
    /// are visible and controllable, as for a same-user Pulse mixer.
    Controller,
    /// An application account: only its own streams. Another connection's
    /// sink inputs are absent, never merely forbidden.
    Player,
    /// The compositor's account, for the volume keys and the bar: the
    /// output's real level and mute, and the events that change them, and
    /// nothing else. Another connection's streams are as absent to it as to
    /// a player, and it plays none of its own.
    Output,
}

impl Role {
    /// Whether this role sees the output's real level and mute and may set
    /// them. Exhaustive, so a new role decides rather than inherits.
    fn controls_output(self) -> bool {
        match self {
            Self::Controller | Self::Output => true,
            Self::Player => false,
        }
    }

    /// Whether this role may create playback streams. The compositor plays
    /// nothing, so a stream under a name it chose never reaches a
    /// controller's list or an application's summary.
    fn plays(self) -> bool {
        match self {
            Self::Controller | Self::Player => true,
            Self::Output => false,
        }
    }

    /// Whether a peer in this role hears another connection's event.
    fn hears(self, event: u32) -> bool {
        match self {
            Self::Controller => true,
            // The output's changes and the microphone mute's, which the
            // compositor's keys set and its notices show.
            Self::Output => matches!(
                event & subscription::EVENT_FACILITY_MASK,
                subscription::EVENT_SINK | subscription::EVENT_SOURCE
            ),
            Self::Player => false,
        }
    }
}

/// Who may connect.
pub struct Policy {
    /// Dedicated audio and the human seat, the controller uids.
    pub allowed_uids: Vec<u32>,
    /// The deployment's application policy, which names the browser's
    /// account. Asked on each admission, so an account the ledger gains
    /// after the daemon started is admitted without a restart.
    applications: Option<crate::app_policy::Policy>,
    /// The compositor's account, admitted in the `Output` role.
    output_uid: Option<u32>,
}

impl Policy {
    /// The uid this daemon runs as, plus the seat user.
    ///
    /// The daemon's own uid is included because applications/audio.md#the-daemon-and-its-account's
    /// CLI personalities are "ordinary Pulse *clients* of the daemon's own socket" — `td-audio
    /// volume` connects the same way Firefox does, and it runs as the audio user.
    pub fn for_uid(own: u32) -> Self {
        let mut allowed_uids = vec![own];
        if own != SEAT_UID {
            allowed_uids.push(SEAT_UID);
        }
        Self {
            allowed_uids,
            applications: None,
            output_uid: None,
        }
    }

    /// Admit `uid` in the `Output` role, unless it already has another.
    pub fn with_output_uid(mut self, uid: u32) -> Self {
        self.output_uid = Some(uid);
        self
    }

    pub fn for_deployment(own: u32) -> io::Result<Self> {
        Self::deployment_policy(
            own,
            std::fs::symlink_metadata(crate::app_policy::PATH).map(|_| ()),
            || crate::app_policy::load_session().map_err(io::Error::other),
        )
    }

    fn deployment_policy(
        own: u32,
        exists: io::Result<()>,
        load: impl FnOnce() -> io::Result<crate::app_policy::Policy>,
    ) -> io::Result<Self> {
        let mut policy = Self::for_uid(own);
        match exists {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                eprintln!("td-audio: no deployment policy; application peers are not admitted");
                return Ok(policy);
            }
            Err(error) => return Err(error),
            Ok(()) => {}
        }
        policy.applications = Some(load()?);
        Ok(policy)
    }

    /// The browser's account, when the deployment declares it and the
    /// ledger holds its row.
    fn browser(&self) -> Option<u32> {
        self.applications
            .as_ref()
            .and_then(|applications| applications.account(BROWSER))
    }

    /// Every uid admitted now: the fixed pair, the browser's account and
    /// the compositor's.
    pub fn permitted(&self) -> Vec<u32> {
        let mut uids = self.allowed_uids.clone();
        for uid in [self.browser(), self.output_uid].into_iter().flatten() {
            if !uids.contains(&uid) {
                uids.push(uid);
            }
        }
        uids
    }

    /// The role an admitted peer gets, or `None` for a refused one.
    ///
    /// The browser account is a player even if a ledger row ever named a
    /// controller uid for it: sharing an account must not promote an
    /// application, so the ambiguous case fails toward less authority.
    #[cfg(test)]
    pub fn role(&self, peer: &sys::Peer) -> Option<Role> {
        self.role_with_browser(peer, self.browser())
    }

    fn role_with_browser(&self, peer: &sys::Peer, browser: Option<u32>) -> Option<Role> {
        if browser == Some(peer.uid) {
            return Some(Role::Player);
        }
        if self.allowed_uids.contains(&peer.uid) {
            return Some(Role::Controller);
        }
        (self.output_uid == Some(peer.uid)).then_some(Role::Output)
    }

    /// Why a peer was refused, in words a log line can carry.
    /// applications/audio.md#the-daemon-and-its-account asks for a decision "in code that can say
    /// why it refused".
    fn refusal<'a>(&'a self, peer: &'a sys::Peer, browser: Option<u32>) -> impl fmt::Display + 'a {
        let fixed = &self.allowed_uids;
        let extra = [
            browser.filter(|uid| !fixed.contains(uid)),
            self.output_uid
                .filter(|uid| Some(*uid) != browser && !fixed.contains(uid)),
        ];
        fmt::from_fn(move |f| {
            let uids = fixed.iter().copied().chain(extra.into_iter().flatten());
            write!(
                f,
                "uid {} (pid {}) is not one of the {} permitted uids ",
                peer.uid,
                peer.pid,
                fixed.len() + extra.iter().flatten().count()
            )?;
            f.debug_list().entries(uids).finish()
        })
    }
}

/// The most one client may be owed before the daemon stops holding it.
///
/// A client that never reads still causes replies: grants, timing, subscription
/// events. Without a ceiling those accumulate in `pending` for as long as it
/// keeps asking, and one jailed client could exhaust the daemon every other
/// client depends on. Sixteen maximum-size control frames is far more than any
/// exchange in this protocol needs and still a bound.
const MAX_PENDING: usize = crate::session::MAX_OUTPUT_BYTES;

/// Resident storage may carry at most one consumed window beside the owed
/// bytes. Crossing this threshold pays for one compaction only after roughly a
/// whole `MAX_PENDING` window was consumed, rather than copying a megabyte for
/// every one-byte read followed by a small query.
const MAX_PENDING_STORAGE: usize = 2 * MAX_PENDING;

/// Attacker-driven diagnostics retained over the daemon's whole lifetime.
/// They are printed only after the audio loop stops, so even the first line
/// cannot block that loop on an undrained stderr pipe.
const MAX_DAEMON_DIAGNOSTICS: usize = 16;

/// Tiny packets, not bytes, are the CPU/fan-out currency. One client gets at
/// most this many frames and all clients share the second bound per pass.
const MAX_FRAMES_PER_CLIENT_PASS: usize = 32;
const MAX_FRAMES_PER_PASS: usize = 256;

/// The applications a connection can be a player for, each with a level of
/// its own that the daemon keeps (applications/audio.md#the-daemon-and-its-account) so it outlives
/// the application's streams and connections. `Policy::role` makes only the browser's account a
/// player, so this is the browser alone; a later player application is a row here, which keeps the
/// table fixed and allocation-free.
const PLAYER_APPLICATIONS: &[&str] = &[BROWSER];

/// Unity and unmuted: an application the human has not turned down.
const UNITY_LEVEL: (u32, bool) = (crate::mixer::VOLUME_NORM, false);

/// Two distinct clients, mutably: the requester and the owner of what it
/// asked about.
fn pair_mut(
    clients: &mut [Client],
    first: usize,
    second: usize,
) -> Option<(&mut Client, &mut Client)> {
    if first == second || first.max(second) >= clients.len() {
        return None;
    }
    if first < second {
        let (left, right) = clients.split_at_mut(second);
        Some((left.get_mut(first)?, right.first_mut()?))
    } else {
        let (left, right) = clients.split_at_mut(first);
        let second = left.get_mut(second)?;
        Some((right.first_mut()?, second))
    }
}

/// One connected client.
struct Client {
    stream: UnixStream,
    session: Session,
    peer: sys::Peer,
    /// What it may reach beyond its own streams.
    role: Role,
    /// Bytes owed to the client that the socket would not take yet.
    pending: Vec<u8>,
    /// How far into `pending` the socket has got.
    pending_at: usize,
    /// When it connected, for `AUTH_DEADLINE`.
    since: Instant,
    /// When the current incomplete frame first reserved decoder bytes.
    partial_since: Option<Instant>,
    /// This fd was readable in the current poll snapshot, or it carries
    /// decoder work deferred from the preceding pass. Admission may not call
    /// it idle before that work reaches the session and router.
    ready_input: bool,
}

impl Client {
    fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    fn wants_write(&self) -> bool {
        self.pending_at < self.pending.len() || self.session.has_output()
    }

    /// Bytes written into `pending` that the socket has not taken.
    fn owed(&self) -> usize {
        self.pending.len().saturating_sub(self.pending_at)
    }

    fn evictable_idle(&self) -> bool {
        self.session.stream_count() == 0
            && !self.session.holds_idle_control_state()
            && !self.ready_input
            && !self.session.has_incomplete_input()
            && !self.session.has_output()
            && self.owed() == 0
    }

    fn update_partial_deadline(&mut self) {
        if self.session.has_incomplete_input() {
            if self.partial_since.is_none() {
                self.partial_since = Some(Instant::now());
            }
        } else {
            self.partial_since = None;
        }
    }

    /// Move whatever the session produced into the outgoing buffer.
    ///
    /// Compacting here rather than draining from the front keeps this a copy
    /// per flush instead of a memmove per write.
    fn collect(&mut self) {
        if self.session.has_output() {
            let bytes = self.session.take_output();
            if self.pending_at >= self.pending.len() {
                self.pending.clear();
                self.pending_at = 0;
            } else if self.pending_at > 0
                && self.pending.len().saturating_add(bytes.len()) > MAX_PENDING_STORAGE
            {
                let consumed = self.pending_at.min(self.pending.len());
                self.pending.copy_within(consumed.., 0);
                self.pending
                    .truncate(self.pending.len().saturating_sub(consumed));
                self.pending_at = 0;
            }
            self.pending.extend_from_slice(&bytes);
        }
    }

    /// Write what the socket will take. `false` means the client is gone.
    fn flush(&mut self) -> bool {
        while self.pending_at < self.pending.len() {
            let tail = self.pending.get(self.pending_at..).unwrap_or(&[]);
            match self.stream.write(tail) {
                Ok(0) => return false,
                Ok(written) => self.pending_at = self.pending_at.saturating_add(written),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return true,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        self.pending.clear();
        self.pending_at = 0;
        true
    }
}

/// Why the daemon stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// The device went away. Clients get a best-effort KILLED event or EOF.
    DeviceGone,
    /// The run limit was reached, which only a test sets.
    Finished,
}

/// Opens an output's device, in the fixed shape, for a switch.
pub type Open<S> = fn(&crate::device::Playback) -> io::Result<S>;

/// Writes the microphone mute to card `card`'s capture switches
/// (applications/audio.md#reaching-the-hardware, "The microphone mute").
pub type InputSwitch = fn(u32, bool) -> io::Result<()>;

/// How often a running daemon reads its outputs again (applications/audio.md#reaching-the-hardware,
/// "Hotplug").
const RESCAN_PERIOD: Duration = Duration::from_secs(1);

/// The longest the microphone mute waits before telling a card that would
/// not take it again: each telling opens and lists every capture card on
/// the audio thread, which a card refusing for good must not repeat each
/// second.
const INPUT_RETRY_MAX: Duration = Duration::from_secs(64);

/// A microphone-mute telling that failed: when, how long until the next,
/// and which mute it was.
#[derive(Debug, Clone, Copy)]
struct InputFailed {
    at: Instant,
    wait: Duration,
    muted: bool,
}

/// Keeping what the human set across restarts (`crate::state`).
struct Keeping {
    saver: crate::state::Saver,
    /// The output set's generation last seen.
    seen: u64,
    /// When the first change still unwritten was, and the last.
    unsaved: Option<(Instant, Instant)>,
    /// A snapshot the writer was too busy to take, and its generation.
    pending: Option<(u64, String)>,
}

/// Where and when outputs are read again.
struct Rescanning {
    pcm: PathBuf,
    wanted: Option<(u32, u32)>,
    last: Instant,
    /// The last read failed, so the next failure is not said again.
    failing: bool,
    /// The index of a returning output whose open was refused as a node
    /// still being handed to audio is: tried again each rescan it stays.
    retry: Option<u32>,
}

#[derive(Clone, Copy)]
enum IdlePcm {
    Disabled,
    Open,
    Quiet(Instant),
    Released { failed_at: Option<Instant> },
}

/// The daemon.
pub struct Server<S: AudioSink> {
    admission: crate::allocation::Alloc,
    listener: UnixListener,
    voice: Option<UnixListener>,
    recorder: Option<(UnixStream, std::thread::JoinHandle<()>)>,
    path: PathBuf,
    clients: Vec<Client>,
    /// The human's level per player application, by `PLAYER_APPLICATIONS`
    /// position.
    app_levels: [(u32, bool); PLAYER_APPLICATIONS.len()],
    mixer: Mixer,
    sink: S,
    idle_pcm: IdlePcm,
    /// How another output is opened; `None` for a daemon given one device
    /// and no list, which has nothing to switch to.
    open: Option<Open<S>>,
    /// Fallbacks since an output last took a frame.
    fallbacks_without_audio: usize,
    /// Rereading the outputs; `None` for a daemon that never does.
    rescan: Option<Rescanning>,
    /// Writing what the human set; `None` for a daemon that keeps nothing.
    state: Option<Keeping>,
    /// A resumption's ring fill, and since when it has not grown.
    resume_held: Option<(u64, Instant)>,
    /// The mute the device's own output stage was last told to follow;
    /// `None` until this device has been told one.
    hardware_muted: Option<bool>,
    /// When telling it last failed, while it still has not followed.
    hardware_failed: Option<Instant>,
    /// When the playing device's ports were last read (applications/audio.md#reaching-the-hardware,
    /// "Ports").
    ports_read: Option<Instant>,
    /// Every card's microphone, as last listed.
    microphones: Microphones,
    /// Writes the microphone mute to one card's capture switches; `None`
    /// for a daemon with none to write.
    input: Option<InputSwitch>,
    /// The microphone mute the cards were last told; `None` until told,
    /// and again when a card appears.
    input_applied: Option<bool>,
    /// The last failed telling, while they still have not followed.
    input_failed: Option<InputFailed>,
    policy: Policy,
    spec: Spec,
    poll: PollSet,
    next_client_index: u64,
    read_cursor: usize,
    /// Peers turned away, so a refusal is visible without a log scrape.
    pub refused: u32,
    /// Clients dropped for a protocol error, ditto.
    pub disconnected: u32,
    diagnostics: Vec<String>,
}

impl<S: AudioSink> Server<S> {
    /// Bind the socket and take ownership of the device.
    ///
    /// The socket is removed first if it is there. A stale socket from a daemon
    /// that was killed is the ordinary case on a reboot-less restart, and
    /// `bind(2)` fails with `EADDRINUSE` rather than replacing it — but only a
    /// socket is removed, never a regular file or directory that happens to
    /// have the name.
    pub fn bind(
        admission: crate::allocation::Alloc,
        path: &Path,
        sink: S,
        policy: Policy,
    ) -> io::Result<Self> {
        remove_stale_socket(path)?;
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE))?;
        let spec = sink.spec();
        // Keep one transfer of target headroom beyond the hardware ring. Pulse's
        // default prebuffer threshold is `target + 1 - minreq`, so a target
        // equal to the ring can start with no software frames left for the
        // next refill. The extra period leaves the captured Firefox stream's
        // bounded `period + 1 - minreq` reserve. The reserve covers a
        // scheduling delay just after START in the audio boot test.
        let target_floor_frames = sink.buffer_frames().saturating_add(sink.period_frames());
        Ok(Self {
            admission,
            listener,
            path: path.to_path_buf(),
            clients: Vec::new(),
            app_levels: [UNITY_LEVEL; PLAYER_APPLICATIONS.len()],
            voice: if path == Path::new(SOCKET_PATH) && policy.output_uid.is_some() {
                voice_listener()
                    .inspect_err(|error| {
                        let _ = writeln!(io::stderr().lock(), "td-audio: {VOICE_PATH}: {error}");
                    })
                    .ok()
            } else {
                None
            },
            recorder: None,
            mixer: Mixer::with_target_floor(spec, target_floor_frames),
            sink,
            idle_pcm: IdlePcm::Disabled,
            open: None,
            fallbacks_without_audio: 0,
            rescan: None,
            state: None,
            resume_held: None,
            hardware_muted: None,
            hardware_failed: None,
            ports_read: None,
            microphones: Microphones::default(),
            input: None,
            input_applied: None,
            input_failed: None,
            policy,
            spec,
            poll: PollSet::new(),
            next_client_index: 0,
            read_cursor: 0,
            refused: 0,
            disconnected: 0,
            diagnostics: Vec::new(),
        })
    }

    pub fn admission(&self) -> &crate::allocation::Alloc {
        &self.admission
    }

    /// The device, for another module's test to set what it reports.
    #[cfg(test)]
    pub(crate) fn sink_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// Record from `microphones`, until a rescan lists others, and write the
    /// microphone mute to each one's card
    /// through `input`.
    pub fn with_input(mut self, microphones: Microphones, input: InputSwitch) -> Self {
        self.microphones = microphones;
        self.input = Some(input);
        self
    }

    /// Offer every output in `outputs`, the active one being the device
    /// `bind` was given, and open the others with `open` when one is asked
    /// for or the active one is lost.
    pub fn with_outputs(mut self, outputs: OutputSet, open: Open<S>) -> Self {
        self.offer(outputs, open);
        self
    }

    fn offer(&mut self, outputs: OutputSet, open: Open<S>) {
        *self.mixer.outputs_mut() = outputs;
        self.open = Some(open);
    }

    pub fn with_idle_release(mut self, enabled: bool) -> Self {
        if enabled && self.open.is_some() {
            self.idle_pcm = IdlePcm::Open;
        }
        self
    }

    /// Keep what the human sets with `saver`: about two seconds after the
    /// last change to a choice, a level or a mute, and as the daemon stops.
    pub fn keeping_state(mut self, saver: crate::state::Saver) -> Self {
        self.state = Some(Keeping {
            saver,
            seen: self.mixer.outputs().generation(),
            unsaved: None,
            pending: None,
        });
        self
    }

    /// Read the outputs again from `pcm` about once a second, as discovery
    /// first read them with `wanted`, adding the outputs that appear and
    /// dropping those that go (applications/audio.md#reaching-the-hardware, "Hotplug").
    pub fn rescanning(mut self, pcm: PathBuf, wanted: Option<(u32, u32)>) -> Self {
        self.rescan = Some(Rescanning {
            pcm,
            wanted,
            last: Instant::now(),
            failing: false,
            retry: None,
        });
        self
    }

    /// The device that plays now, for a test to play it.
    #[cfg(test)]
    pub(crate) fn device_mut(&mut self) -> &mut S {
        &mut self.sink
    }

    /// The most any one client is owed and has not taken.
    #[cfg(test)]
    fn owed_to_clients(&self) -> usize {
        self.clients.iter().map(Client::owed).max().unwrap_or(0)
    }

    /// Move every client's arrival back, so the authentication deadline can be
    /// reached without spending ten seconds of test time on it.
    #[cfg(test)]
    fn age_clients_for_test(&mut self, by: Duration) {
        for client in &mut self.clients {
            // `Instant` cannot go before the monotonic epoch, which on Linux is
            // boot: on a machine younger than `by` — a fresh VM, which is where
            // td's own checks run — this would silently not age, and the test
            // would fail pointing at the deadline instead of at the clock.
            match client.since.checked_sub(by) {
                Some(earlier) => client.since = earlier,
                None => panic!(
                    "this machine has been up for less than {by:?}, so a client's \
                     arrival cannot be moved back that far"
                ),
            }
        }
    }

    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    pub fn stream_count(&self) -> usize {
        self.mixer.stream_count()
    }

    pub fn socket_path(&self) -> &Path {
        &self.path
    }

    /// The uids this daemon will admit, for the banner it prints on startup.
    /// applications/audio.md#the-daemon-and-its-account wants the decision visible, and a daemon
    /// that announces who it serves is one whose refusals can be read against something.
    pub fn policy_uids(&self) -> Vec<u32> {
        self.policy.permitted()
    }

    /// Run until the device is gone, or for `max_passes` passes.
    ///
    /// The bound is what makes this testable and what stops a daemon whose
    /// device has wedged from spinning forever; `None` is the real daemon.
    pub fn run(&mut self, max_passes: Option<u32>) -> io::Result<Stopped> {
        let mut passes = 0u32;
        loop {
            if let Some(limit) = max_passes {
                if passes >= limit {
                    return Ok(Stopped::Finished);
                }
            }
            passes = passes.saturating_add(1);
            if self.pass()? {
                return Ok(Stopped::DeviceGone);
            }
        }
    }

    fn service_voice(&mut self) {
        let muted = self.mixer.input_muted() | std::mem::take(&mut self.mixer.input_interrupted);
        if let Some((socket, worker)) = &self.recorder {
            if muted {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
            if worker.is_finished() {
                self.recorder = None;
            } else {
                // Leave an immediate restart queued until the old PCM closes.
                return;
            }
        }
        let Some(listener) = &self.voice else { return };
        for _ in 0..MAX_ACCEPTS_PER_PASS {
            let (stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            if muted || self.input.is_none() {
                continue;
            }
            let Ok(peer) = sys::peer_credentials(stream.as_raw_fd()) else {
                continue;
            };
            if self.policy.role_with_browser(&peer, self.policy.browser()) == Some(Role::Output) {
                self.start_voice(stream);
                break;
            }
        }
    }

    fn start_voice(&mut self, stream: UnixStream) {
        let playing = self.mixer.outputs().active().playback.as_ref();
        let playing = playing.map(|playback| playback.card);
        let microphones = self.microphones;
        let Ok(clip) = crate::allocation::filled_vec(&self.admission, 8192, 0u8) else {
            return;
        };
        let Ok(cancel) = stream.try_clone() else {
            return;
        };
        let gain = self.mixer.input_gain();
        if let Ok(worker) = std::thread::Builder::new().spawn(move || {
            let _ = record_from(stream, clip, gain, || {
                crate::alsa::microphone(&microphones, playing)
            });
        }) {
            self.recorder = Some((cancel, worker));
        }
    }

    /// One trip round the loop. `true` means the device is gone.
    pub fn pass(&mut self) -> io::Result<bool> {
        self.wait()?;
        // Order the device clock before commands delivered by this poll wake.
        // A CORK/UNCORK or DRAIN cannot retroactively change whether an
        // already-crossed stream endpoint was intentional.
        if self.observe_device()? && !self.fall_back() {
            self.finish_device_gone();
            return Ok(true);
        }
        let due = self
            .rescan
            .as_ref()
            .is_some_and(|rescan| rescan.last.elapsed() >= RESCAN_PERIOD);
        if due && self.rescan_outputs() {
            self.finish_device_gone();
            return Ok(true);
        }
        self.read_clients();
        self.service_voice();
        // Consume the poll snapshot before accepting. A full-table admission
        // may evict an idle client and shift the vector; doing that first
        // would apply an old fd's readiness to whichever client shifted into
        // its slot.
        self.accept();
        self.route_global_requests();
        self.broadcast_session_events();
        self.drop_output_overflows();
        let gone = self.drive_device()? && !self.fall_back();
        self.service_clients();
        self.write_clients();
        if gone {
            self.finish_device_gone();
        } else {
            self.follow_hardware();
            self.follow_input();
            self.follow_ports();
        }
        self.keep_state();
        Ok(gone)
    }

    /// Tell the playing device's own output stage the active output's mute
    /// when it has not been told it yet (applications/audio.md#reaching-the-hardware, "The card's
    /// mixer"). A stage that will not follow does not stop the audio: it is tried again once a
    /// rescan period has passed, as a card whose control node td-seatd is still handing over will
    /// follow a moment later, and its failing is said on stderr, as the rescan's own trouble is,
    /// once until it follows.
    fn follow_hardware(&mut self) {
        let muted = self.mixer.master_muted();
        if self.hardware_muted == Some(muted) {
            return;
        }
        if self
            .hardware_failed
            .is_some_and(|failed| failed.elapsed() < RESCAN_PERIOD)
        {
            return;
        }
        match self.sink.follow_mute(muted) {
            Ok(()) => {
                self.hardware_muted = Some(muted);
                if self.hardware_failed.take().is_some() {
                    let _ = writeln!(io::stderr(), "td-audio: the card's output stage follows");
                }
            }
            Err(failure) => {
                if self.hardware_failed.is_none() {
                    let _ = writeln!(
                        io::stderr(),
                        "td-audio: the card's own output stage would not follow: {failure}"
                    );
                }
                self.hardware_failed = Some(Instant::now());
            }
        }
    }

    /// Read the playing device's ports once a rescan period
    /// (applications/audio.md#reaching-the-hardware, "Ports"), and when they changed, record them
    /// on its output and say so as a sink change to whoever hears one: a headphone plugged in or
    /// pulled out reaches the panel and the CLI's `status`.
    fn follow_ports(&mut self) {
        if self
            .ports_read
            .is_some_and(|read| read.elapsed() < RESCAN_PERIOD)
        {
            return;
        }
        self.ports_read = Some(Instant::now());
        let ports = self.sink.ports();
        let active = self.mixer.outputs().active_position();
        if !self.mixer.outputs_mut().set_ports(active, ports) {
            return;
        }
        if let Some(index) = self.mixer.outputs().entries().get(active).map(|e| e.index) {
            self.notify_others(
                None,
                subscription::EVENT_SINK | subscription::EVENT_CHANGE,
                index,
            );
        }
    }

    /// Tell each card that has a microphone the microphone mute
    /// when they have not been told it yet (applications/audio.md#reaching-the-hardware, "The
    /// microphone mute"), once per card. A card that will not take it, a control node left root's
    /// say, is tried again, every card, after a rescan period that doubles with each failure up to
    /// `INPUT_RETRY_MAX`, or at once when the mute asked for changes; the failing is said once,
    /// naming the card, until they all follow.
    fn follow_input(&mut self) {
        let Some(input) = self.input else {
            return;
        };
        let muted = self.mixer.input_muted();
        if self.input_applied == Some(muted) {
            return;
        }
        if self
            .input_failed
            .is_some_and(|failed| failed.muted == muted && failed.at.elapsed() < failed.wait)
        {
            return;
        }
        let mut failure = None;
        for microphone in self.microphones.iter() {
            if let Err(error) = input(microphone.card, muted) {
                failure = Some((microphone.card, error));
            }
        }
        match failure {
            None => {
                self.input_applied = Some(muted);
                if self.input_failed.take().is_some() {
                    let _ = writeln!(io::stderr(), "td-audio: the microphone mute follows");
                }
            }
            Some((card, error)) => {
                if self.input_failed.is_none() {
                    let _ = writeln!(
                        io::stderr(),
                        "td-audio: card {card} would not take the microphone mute: {error}"
                    );
                }
                let wait = match self.input_failed {
                    Some(failed) if failed.muted == muted => {
                        failed.wait.saturating_mul(2).min(INPUT_RETRY_MAX)
                    }
                    _ => RESCAN_PERIOD,
                };
                self.input_failed = Some(InputFailed {
                    at: Instant::now(),
                    wait,
                    muted,
                });
            }
        }
    }

    /// Hand the writer the state once the last change is `SAVE_AFTER` old,
    /// or the first unwritten one `SAVE_AT_MOST`; while it is still writing
    /// the last, offer the same snapshot again next pass.
    fn keep_state(&mut self) {
        let generation = self.mixer.outputs().generation();
        let Some(keeping) = self.state.as_mut() else {
            return;
        };
        if generation != keeping.seen {
            keeping.seen = generation;
            let now = Instant::now();
            let first = keeping.unsaved.map_or(now, |(first, _)| first);
            keeping.unsaved = Some((first, now));
        }
        let Some((first, last)) = keeping.unsaved else {
            return;
        };
        if last.elapsed() < crate::state::SAVE_AFTER && first.elapsed() < crate::state::SAVE_AT_MOST
        {
            return;
        }
        let text = match keeping.pending.take() {
            Some((of, text)) if of == generation => text,
            _ => match self.mixer.outputs().state_text(&self.admission) {
                Ok(text) => text,
                Err(_) => {
                    // Tried again after another pause.
                    let now = Instant::now();
                    keeping.unsaved = Some((now, now));
                    let _ = writeln!(io::stderr(), "td-audio: no memory to keep the state");
                    return;
                }
            },
        };
        match keeping.saver.offer(text) {
            None => keeping.unsaved = None,
            Some(text) => keeping.pending = Some((generation, text)),
        }
    }

    fn finish_device_gone(&mut self) {
        // Queue KILLED and make one nonblocking delivery attempt before
        // close. A backpressured peer observes EOF instead; device loss
        // cannot block the single audio thread waiting for it to read.
        for client in &mut self.clients {
            client.session.kill_all_streams();
            client.collect();
            client.flush();
        }
        self.clients.clear();
        self.forget_orphaned_streams();
    }

    fn has_device_work(&self) -> bool {
        self.mixer
            .has_device_work(self.sink.is_running(), self.sink.period_frames())
            || self.mixer.drain_padding(&self.sink) > 0
    }

    fn wait(&mut self) -> io::Result<()> {
        self.poll.clear();
        self.poll.push(self.listener.as_raw_fd(), Interest::READ)?;
        for client in &self.clients {
            let interest = if client.wants_write() {
                Interest::BOTH
            } else {
                Interest::READ
            };
            self.poll.push(client.fd(), interest)?;
        }
        // Keep every client's index stable. Only poll the second listener
        // when we can accept, otherwise a queued restart spins the mixer.
        let sink = self.sink.raw_fd().filter(|_| self.has_device_work());
        let voice = self.voice.as_ref().filter(|_| self.recorder.is_none());
        for (fd, interest) in [
            (sink, Interest::WRITE),
            (voice.map(AsRawFd::as_raw_fd), Interest::READ),
        ] {
            if let Some(fd) = fd {
                self.poll.push(fd, interest)?;
            }
        }
        let deferred = self
            .clients
            .iter()
            .any(|client| client.session.input_deferred());
        let timeout = if self.recorder.is_some() { 10 } else { WAIT_MS };
        self.poll.wait(if deferred { 0 } else { timeout })?;
        Ok(())
    }

    fn accept(&mut self) {
        if !self.poll.readiness(0).readable {
            return;
        }
        // One full-table replacement per snapshot admits progress without
        // letting one listener wake churn every old idle context or the
        // newcomer that this same wake just admitted.
        let mut replaced_idle = false;
        for _ in 0..MAX_ACCEPTS_PER_PASS {
            let (stream, _) = match self.listener.accept() {
                Ok(pair) => pair,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            };
            if stream.set_nonblocking(true).is_err() {
                continue;
            }
            // The gate, before a single byte is read. A refused peer never
            // reaches the parser at all, which is the point of doing this at
            // connect time rather than at AUTH.
            let peer = match sys::peer_credentials(stream.as_raw_fd()) {
                Ok(peer) => peer,
                Err(_) => {
                    // A connection whose credentials cannot be read is refused.
                    // There is no safe default here: the alternative is
                    // admitting a peer whose uid is unknown.
                    self.refused = self.refused.saturating_add(1);
                    continue;
                }
            };
            self.admit(stream, peer, &mut replaced_idle);
        }
    }

    /// Give an accepted connection, whose kernel credentials have been read,
    /// its role and a slot, or refuse it. The role is fixed here for the
    /// connection's life.
    fn admit(&mut self, stream: UnixStream, peer: sys::Peer, replaced_idle: &mut bool) {
        let browser = self.policy.browser();
        let Some(role) = self.policy.role_with_browser(&peer, browser) else {
            // applications/audio.md#the-daemon-and-its-account asks for the decision to be "in code
            // that can say why it refused", so it says so.
            diagnostic(
                &self.admission,
                &mut self.diagnostics,
                format_args!(
                    "refused a connection: {}",
                    self.policy.refusal(&peer, browser)
                ),
            );
            self.refused = self.refused.saturating_add(1);
            return;
        };
        if self
            .clients
            .iter()
            .filter(|client| client.peer.pid == peer.pid)
            .count()
            >= MAX_CLIENTS_PER_PID
        {
            diagnostic(
                &self.admission,
                &mut self.diagnostics,
                format_args!(
                    "refused uid {} pid {}: already serving its \
                     {MAX_CLIENTS_PER_PID} client limit",
                    peer.uid, peer.pid
                ),
            );
            self.refused = self.refused.saturating_add(1);
            return;
        }
        if self.clients.len() >= MAX_CLIENTS {
            let idle = if *replaced_idle {
                None
            } else {
                self.clients.iter().position(Client::evictable_idle)
            };
            if let Some(idle) = idle {
                self.drop_clients(&[idle]);
                *replaced_idle = true;
            } else {
                diagnostic(
                    &self.admission,
                    &mut self.diagnostics,
                    format_args!(
                        "refused uid {} (pid {}): already serving {MAX_CLIENTS} active clients",
                        peer.uid, peer.pid
                    ),
                );
                self.refused = self.refused.saturating_add(1);
                return;
            }
        }
        let Some(index) = self.allocate_client_index() else {
            self.refused = self.refused.saturating_add(1);
            return;
        };
        let mut session = Session::new(self.spec, index)
            .with_controller_role(role == Role::Controller)
            .with_output_control(role.controls_output())
            .with_playback(role.plays());
        if role == Role::Player {
            // The role and the name come from the same policy row: the only
            // player today is the browser's account.
            session = session.with_application(BROWSER);
            session.set_app_level(self.app_level(BROWSER), &mut self.mixer);
        }
        self.clients.push(Client {
            stream,
            session,
            peer,
            role,
            pending: Vec::new(),
            pending_at: 0,
            since: Instant::now(),
            partial_since: None,
            ready_input: false,
        });
    }

    fn allocate_client_index(&mut self) -> Option<u32> {
        if self.next_client_index >= u64::from(crate::tag::INVALID_INDEX) {
            return None;
        }
        let candidate = u32::try_from(self.next_client_index).ok()?;
        self.next_client_index = self.next_client_index.saturating_add(1);
        self.clients
            .iter()
            .all(|client| client.session.client_index() != candidate)
            .then_some(candidate)
    }

    fn broadcast_session_events(&mut self) {
        let mut events = Vec::new();
        for (origin, client) in self.clients.iter_mut().enumerate() {
            for (event, index) in client.session.take_global_events() {
                events.push((origin, event, index));
            }
        }
        for (origin, event, index) in events {
            self.notify_others(Some(origin), event, index);
        }
    }

    /// The one fan-out of another connection's sink-input, sink or source
    /// event, to whoever `Role::hears` it: a controller hears all three, the
    /// compositor the output's and the microphone mute's, and a player none.
    /// A player learns of no stream but its own, whose events its session
    /// already delivered locally, of no change to the output, which in its
    /// view never changes, and of no source, which it is never shown.
    fn notify_others(&mut self, origin: Option<usize>, event: u32, index: u32) {
        for (recipient, client) in self.clients.iter_mut().enumerate() {
            if Some(recipient) != origin && client.role.hears(event) {
                client.session.notify_global(event, index);
            }
        }
    }

    fn route_global_requests(&mut self) {
        let mut requests = Vec::new();
        for (requester, client) in self.clients.iter_mut().enumerate() {
            for request in client.session.take_global_requests() {
                requests.push((requester, request));
            }
        }
        for (requester, request) in requests {
            // Only a controller's session raises the list requests, and a
            // player's own streams never reach this router, so whatever a
            // player names here is another connection's or nobody's, and gets
            // the same answer either way: an index that exists is not
            // revealed.
            let controller = self
                .clients
                .get(requester)
                .is_some_and(|client| client.role == Role::Controller);
            if !controller {
                if let Some(client) = self.clients.get_mut(requester) {
                    client.session.reject_global_request(request);
                }
                continue;
            }
            match request {
                GlobalRequest::SinkInputList { tag, version } => {
                    self.reply_sink_input_list(requester, tag, version);
                }
                GlobalRequest::ClientList { tag, version } => {
                    self.reply_clients(requester, tag, version, None);
                }
                GlobalRequest::DefaultSink { tag, index } => {
                    let from = self.mixer.outputs().active_position();
                    // By index, as an output a rescan dropped since the
                    // request was read is gone, not another one.
                    let outcome = self.choose_output(index);
                    if let Some(client) = self.clients.get_mut(requester) {
                        client.session.finish_default_sink(tag, outcome.map(|_| ()));
                    }
                    if outcome.is_ok_and(|position| position != from) {
                        self.announce_switch(from, "asked for");
                    }
                }
                GlobalRequest::ClientInfo {
                    tag,
                    index,
                    version,
                } => {
                    self.reply_clients(requester, tag, version, Some(index));
                }
                stream_request => self.route_stream_request(requester, stream_request),
            }
        }
    }

    /// Every connection's streams, in one reply to a controller. A player's
    /// are shown at its application's level, which is the one a controller
    /// sets.
    fn reply_sink_input_list(&mut self, requester: usize, tag: u32, version: u32) {
        let mut writer = crate::tag::Writer::new();
        writer.u32(crate::proto::command::REPLY).u32(tag);
        for client in &self.clients {
            let level = (client.role == Role::Player).then(|| client.session.app_level());
            client
                .session
                .write_sink_inputs(&mut writer, version, &self.mixer, level);
        }
        if let Some(client) = self.clients.get_mut(requester) {
            client.session.deliver(tag, writer.as_bytes());
        }
    }

    /// Every connection, or the one whose client index is `only`, in one
    /// reply to a controller.
    fn reply_clients(&mut self, requester: usize, tag: u32, version: u32, only: Option<u32>) {
        let mut writer = crate::tag::Writer::new();
        writer.u32(crate::proto::command::REPLY).u32(tag);
        let mut found = false;
        for client in &self.clients {
            if only.is_none_or(|index| client.session.client_index() == index) {
                client.session.write_client(&mut writer, version);
                found = true;
            }
        }
        let Some(client) = self.clients.get_mut(requester) else {
            return;
        };
        if only.is_some() && !found {
            client.session.fail(tag, crate::proto::error::NOENTITY);
            return;
        }
        client.session.deliver(tag, writer.as_bytes());
    }

    /// A controller's request about one stream another connection owns.
    ///
    /// A controller's write to a controller's stream lands in that stream,
    /// as it always has. One to a PLAYER's stream sets the human's level for
    /// the player's application instead: a gain of its own that every stream
    /// of that application plays under, that the application cannot see or
    /// rewrite, and that its next stream starts at. A lookup of a player's
    /// stream reports that level, the one the controller sets.
    fn route_stream_request(&mut self, requester: usize, request: GlobalRequest) {
        let index = match &request {
            GlobalRequest::Info { index, .. }
            | GlobalRequest::Volume { index, .. }
            | GlobalRequest::Mute { index, .. } => *index,
            GlobalRequest::SinkInputList { .. }
            | GlobalRequest::ClientInfo { .. }
            | GlobalRequest::ClientList { .. }
            | GlobalRequest::DefaultSink { .. } => {
                if let Some(client) = self.clients.get_mut(requester) {
                    client.session.reject_global_request(request);
                }
                return;
            }
        };
        let owner = self
            .clients
            .iter()
            .position(|client| client.session.owns_sink_input(index))
            .filter(|owner| *owner != requester);
        let Some(owner) = owner else {
            if let Some(client) = self.clients.get_mut(requester) {
                client.session.reject_global_request(request);
            }
            return;
        };
        let player = self
            .clients
            .get(owner)
            .is_some_and(|client| client.role == Role::Player);
        match request {
            GlobalRequest::Volume { tag, volumes, .. } if player => {
                let volume = volumes
                    .iter()
                    .copied()
                    .max()
                    .unwrap_or(crate::mixer::VOLUME_NORM);
                self.set_app_level(requester, owner, tag, |level| (volume, level.1));
            }
            GlobalRequest::Mute { tag, muted, .. } if player => {
                self.set_app_level(requester, owner, tag, |level| (level.0, muted));
            }
            GlobalRequest::Info {
                tag,
                index,
                version,
            } if player => {
                if let Some((requester, owner)) = pair_mut(&mut self.clients, requester, owner) {
                    let level = Some(owner.session.app_level());
                    requester.session.describe_foreign(
                        &owner.session,
                        tag,
                        index,
                        version,
                        &self.mixer,
                        level,
                    );
                }
            }
            request => {
                if let Some((requester, owner)) = pair_mut(&mut self.clients, requester, owner) {
                    requester.session.complete_global_request(
                        &mut owner.session,
                        request,
                        &mut self.mixer,
                    );
                }
            }
        }
    }

    /// The human's level for `application`, unity until one is set.
    fn app_level(&self, application: &str) -> (u32, bool) {
        PLAYER_APPLICATIONS
            .iter()
            .position(|name| *name == application)
            .and_then(|at| self.app_levels.get(at).copied())
            .unwrap_or(UNITY_LEVEL)
    }

    /// Change the human's level for the application `owner` runs: on every
    /// connection of that application, and remembered for its later ones.
    /// Then acknowledge the requester and, when the level changed, tell every
    /// controller that each of the application's streams did. The player is
    /// told nothing: in its view nothing changed.
    fn set_app_level(
        &mut self,
        requester: usize,
        owner: usize,
        tag: u32,
        change: impl FnOnce((u32, bool)) -> (u32, bool),
    ) {
        let found = self.clients.get(owner).and_then(|client| {
            PLAYER_APPLICATIONS
                .iter()
                .position(|name| *name == client.session.application())
        });
        let (Some(at), Some(application)) = (
            found,
            found.and_then(|at| PLAYER_APPLICATIONS.get(at).copied()),
        ) else {
            // A player is named from this table at admission, so a player
            // whose application is not in it is a daemon fault.
            if let Some(client) = self.clients.get_mut(requester) {
                client.session.fail(tag, crate::proto::error::INTERNAL);
            }
            return;
        };
        let Some(slot) = self.app_levels.get_mut(at) else {
            return;
        };
        let before = *slot;
        let (volume, muted) = change(before);
        let level = (volume.min(crate::mixer::VOLUME_MAX), muted);
        *slot = level;
        let is_application = |client: &Client| {
            client.role == Role::Player && client.session.application() == application
        };
        for client in self.clients.iter_mut() {
            if is_application(client) {
                client.session.set_app_level(level, &mut self.mixer);
            }
        }
        if let Some(client) = self.clients.get_mut(requester) {
            client.session.acknowledge(tag);
        }
        if level == before {
            return;
        }
        for at in 0..self.clients.len() {
            let indexes = match self.clients.get(at) {
                Some(client) if is_application(client) => client.session.sink_input_indexes(),
                _ => continue,
            };
            for index in indexes {
                self.notify_others(
                    None,
                    subscription::EVENT_SINK_INPUT | subscription::EVENT_CHANGE,
                    index,
                );
            }
        }
    }

    fn read_clients(&mut self) {
        let mut buffer = [0u8; READ_CHUNK];
        let mut drop_indexes: Vec<usize> = Vec::new();
        let mut frames_left = MAX_FRAMES_PER_PASS;
        let client_count = self.clients.len();
        let start = self.read_cursor % client_count.max(1);
        let mut visited = 0usize;
        for index in 0..client_count {
            let readiness = self.poll.readiness(index.saturating_add(1));
            if let Some(client) = self.clients.get_mut(index) {
                client.ready_input = readiness.readable || client.session.input_deferred();
            }
        }
        for offset in 0..client_count {
            if frames_left == 0 {
                break;
            }
            let index = start.saturating_add(offset) % client_count.max(1);
            visited = visited.saturating_add(1);
            let Some(client) = self.clients.get_mut(index) else {
                continue;
            };
            // Slot 0 is the listener, so client `index` is poll slot
            // `index + 1`.
            let readiness = self.poll.readiness(index.saturating_add(1));
            if readiness.gone && !readiness.readable && !client.session.input_deferred() {
                drop_indexes.push(index);
                continue;
            }
            let per_client = frames_left.min(MAX_FRAMES_PER_CLIENT_PASS);
            if client.session.input_deferred() {
                match client
                    .session
                    .feed_limited(&[], &mut self.mixer, per_client)
                {
                    Ok(processed) => {
                        frames_left = frames_left.saturating_sub(processed);
                        client.update_partial_deadline();
                    }
                    Err(reason) => {
                        // The failing frame can follow every allowed frame in
                        // this turn. Charge the whole slice when the decoder
                        // cannot return a precise successful count.
                        frames_left = frames_left.saturating_sub(per_client);
                        report_disconnect(
                            &self.admission,
                            &mut self.diagnostics,
                            &client.peer,
                            &reason,
                            client.session.stream_count(),
                        );
                        drop_indexes.push(index);
                    }
                }
                continue;
            }
            if !readiness.readable {
                continue;
            }
            match client.stream.read(&mut buffer) {
                Ok(0) => drop_indexes.push(index),
                Ok(read) => {
                    let bytes = buffer.get(..read).unwrap_or(&[]);
                    let before = client.session.version();
                    if let Err(reason) = client
                        .session
                        .feed_limited(bytes, &mut self.mixer, per_client)
                        .map(|processed| {
                            frames_left = frames_left.saturating_sub(processed);
                        })
                    {
                        frames_left = frames_left.saturating_sub(per_client);
                        // A protocol error is not survivable: the stream is out
                        // of frame and every later byte would be read at the
                        // wrong offset. applications/audio.md#the-wire-protocol's schemas exist to
                        // detect exactly this, and detecting it means hanging up.
                        report_disconnect(
                            &self.admission,
                            &mut self.diagnostics,
                            &client.peer,
                            &reason,
                            client.session.stream_count(),
                        );
                        drop_indexes.push(index);
                    } else {
                        client.update_partial_deadline();
                    }
                    if !drop_indexes.contains(&index) && before.is_none() {
                        if let Some(version) = client.session.version() {
                            diagnostic(
                                &self.admission,
                                &mut self.diagnostics,
                                format_args!(
                                    "uid {} (pid {}) authenticated at protocol {version}",
                                    client.peer.uid, client.peer.pid
                                ),
                            );
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => drop_indexes.push(index),
            }
        }
        if client_count > 0 {
            self.read_cursor = start.saturating_add(visited) % client_count;
        }
        self.drop_clients(&drop_indexes);
    }

    fn drop_output_overflows(&mut self) {
        let indexes: Vec<usize> = self
            .clients
            .iter()
            .enumerate()
            .filter_map(|(index, client)| client.session.output_overflowed().then_some(index))
            .collect();
        self.drop_clients(&indexes);
    }

    fn choose_output(&mut self, index: u32) -> Result<usize, u32> {
        let position = self
            .mixer
            .outputs()
            .position_of(index)
            .ok_or(error::NOENTITY)?;
        let choice = self
            .mixer
            .outputs()
            .prepare_choice(&self.admission, position)
            .map_err(|_| error::INTERNAL)?;
        self.switch_to(position)?;
        self.mixer
            .outputs_mut()
            .remember_choice(&self.admission, choice)
            .map_err(|_| error::INTERNAL)?;
        Ok(position)
    }

    /// Make the output at `position` the one that plays, or answer the
    /// protocol error why not with the old one still playing.
    ///
    /// The new device is opened first, so a refusal costs nothing. It must
    /// take the shape and ring geometry the old one had, because every
    /// session's target was negotiated against that ring; one that cannot
    /// is unusable rather than a reason to renegotiate live streams. Only
    /// then is the old ring stopped, its unplayed tail lost, and the mixer
    /// rebased onto the new, empty one, which starts once it is primed. The
    /// streams, their queues and every connection carry on.
    fn switch_to(&mut self, position: usize) -> Result<(), u32> {
        // Two controllers asking for one output in a pass: the second is
        // already answered, and re-opening a playing device would only fail
        // busy or throw its ring away.
        if position == self.mixer.outputs().active_position() {
            return Ok(());
        }
        let new = self.open_output(position)?;
        if !matches!(self.idle_pcm, IdlePcm::Disabled) {
            self.idle_pcm = IdlePcm::Open;
        }
        self.replace_output(position, new);
        Ok(())
    }

    fn open_output(&mut self, position: usize) -> Result<S, u32> {
        let Some(playback) = self
            .mixer
            .outputs()
            .entries()
            .get(position)
            .and_then(|entry| entry.playback.as_ref())
        else {
            return Err(error::NOENTITY);
        };
        let Some(open) = self.open else {
            return Err(error::NOTSUPPORTED);
        };
        let reopening = position == self.mixer.outputs().active_position();
        let mut report = |message: std::fmt::Arguments<'_>| {
            if reopening {
                let _ = writeln!(io::stderr(), "td-audio: idle reopen: {message}");
            } else {
                diagnostic(&self.admission, &mut self.diagnostics, message);
            }
        };
        let new = match open(playback) {
            Ok(sink) => sink,
            Err(failure) => {
                report(format_args!(
                    "/dev/snd/pcmC{}D{}p would not open: {failure}",
                    playback.card, playback.device
                ));
                return Err(if failure.kind() == io::ErrorKind::PermissionDenied {
                    error::ACCESS
                } else {
                    error::NOTSUPPORTED
                });
            }
        };
        if new.spec() != self.spec
            || new.buffer_frames() != self.sink.buffer_frames()
            || new.period_frames() != self.sink.period_frames()
        {
            report(format_args!(
                "/dev/snd/pcmC{}D{}p would not take the {}-frame ring of {}-frame periods",
                playback.card,
                playback.device,
                self.sink.buffer_frames(),
                self.sink.period_frames()
            ));
            return Err(error::NOTSUPPORTED);
        }
        Ok(new)
    }

    fn replace_output(&mut self, position: usize, new: S) {
        let mut old = std::mem::replace(&mut self.sink, new);
        let was_running = old.is_running();
        // Discards what the old ring held. A lost device answers with an
        // error, and is dropped all the same.
        let _ = old.stop();
        drop(old);
        self.mixer.rebase_epoch(was_running);
        // The hold watched the old ring; the new one's fill starts anew.
        self.resume_held = None;
        // The new device's card has been told nothing yet.
        self.hardware_muted = None;
        self.hardware_failed = None;
        // The output left no longer plays: its ports say nothing now.
        let left = self.mixer.outputs().active_position();
        self.mixer.outputs_mut().set_ports(left, None);
        self.ports_read = None;
        self.mixer.outputs_mut().set_active(position);
    }

    /// The active output is gone: play on the first other output that opens,
    /// in preference order. `false` when none does, which ends the daemon as
    /// losing its one device always has (applications/audio.md#the-daemon-and-its-account: no
    /// silent fake sink).
    ///
    /// Outputs that open and are then lost before taking a frame would be
    /// switched between forever, and the supervisor never told; so once
    /// every output has had its turn without taking one, the daemon ends.
    fn fall_back(&mut self) -> bool {
        let outputs = self.mixer.outputs().entries().len();
        if self.fallbacks_without_audio >= outputs {
            return false;
        }
        self.fallbacks_without_audio = self.fallbacks_without_audio.saturating_add(1);
        let lost = self.mixer.outputs().active_position();
        self.switch_away(lost, "fell back from a lost output")
    }

    /// Play on the first output other than `lost` that opens, in
    /// preference order: those the human chose, most recent first, then
    /// the rest. `false` when none does.
    fn switch_away(&mut self, lost: usize, why: &str) -> bool {
        for n in 0..self.mixer.outputs().entries().len() {
            let Some(position) = self.mixer.outputs().preferred(n) else {
                break;
            };
            if position != lost && self.switch_to(position).is_ok() {
                self.announce_switch(lost, why);
                return true;
            }
        }
        false
    }

    /// Read the outputs again and follow them: announce each that appears
    /// and each that goes, move off the playing one when it went, and
    /// bring back the output the human chose most recently when it
    /// reappears. A table that cannot be read keeps the outputs as they
    /// were. `true` when the playing output went and none other opens,
    /// which ends the daemon as losing its last device always has.
    fn rescan_outputs(&mut self) -> bool {
        let Some(rescan) = self.rescan.as_mut() else {
            return false;
        };
        rescan.last = Instant::now();
        let retry = rescan.retry.take();
        // Listed apart from the outputs: a microphone may come or go alone. A
        // table that cannot be read keeps them, and says so below.
        if let Ok(microphones) = crate::device::microphones(&self.admission, &rescan.pcm) {
            if microphones != self.microphones {
                self.microphones = microphones;
                // One that appeared has not been told the microphone mute.
                self.input_applied = None;
                self.input_failed = None;
            }
        }
        let found = match crate::device::rescan(&self.admission, &rescan.pcm, rescan.wanted) {
            Ok(found) => {
                if std::mem::take(&mut rescan.failing) {
                    let _ = writeln!(io::stderr(), "td-audio: the outputs read again");
                }
                found
            }
            Err(failure) => {
                if !std::mem::replace(&mut rescan.failing, true) {
                    let _ = writeln!(
                        io::stderr(),
                        "td-audio: keeping the outputs as they were: {failure}"
                    );
                }
                rescan.retry = retry;
                return false;
            }
        };
        let Ok(change) = self.mixer.outputs_mut().rescan(&self.admission, found) else {
            let _ = writeln!(io::stderr(), "td-audio: no memory to follow the outputs");
            if let Some(rescan) = self.rescan.as_mut() {
                rescan.retry = retry;
            }
            return false;
        };
        // An output the table dropped was lost for real, not a device that
        // opens and fails, so the fallbacks it took count no longer: a
        // headset unplugged and replugged while nothing plays would
        // otherwise run the limit down and end the daemon.
        if !change.removed.is_empty() || change.active_gone {
            self.fallbacks_without_audio = 0;
        }
        if change.refused > 0 {
            let _ = writeln!(
                io::stderr(),
                "td-audio: {} listed output(s) not offered",
                change.refused
            );
        }
        for entry in &change.removed {
            self.announce_output(entry, "went away", subscription::EVENT_REMOVE);
        }
        for index in &change.added {
            let outputs = self.mixer.outputs();
            if let Some(entry) = outputs
                .position_of(*index)
                .and_then(|position| outputs.entries().get(position))
            {
                let _ = writeln!(
                    io::stderr(),
                    "td-audio: output {} ({}) appeared",
                    entry.name,
                    entry.key
                );
            }
            self.notify_others(
                None,
                subscription::EVENT_SINK | subscription::EVENT_NEW,
                *index,
            );
        }
        if change.active_gone {
            let lost = self.mixer.outputs().active_position();
            if !self.switch_away(lost, "the playing output went away") {
                return true;
            }
            if let Some(entry) = self.mixer.outputs_mut().remove(&self.admission, lost) {
                self.announce_output(&entry, "went away", subscription::EVENT_REMOVE);
            }
        }
        let outputs = self.mixer.outputs();
        let fresh = |index| change.added.contains(&index) || retry == Some(index);
        let Some((position, index)) = outputs.returning(fresh).and_then(|position| {
            outputs
                .entries()
                .get(position)
                .map(|entry| (position, entry.index))
        }) else {
            return false;
        };
        let from = outputs.active_position();
        match self.switch_to(position) {
            Ok(()) => self.announce_switch(from, "an output chosen before came back"),
            Err(error::ACCESS) => {
                if let Some(rescan) = self.rescan.as_mut() {
                    rescan.retry = Some(index);
                }
            }
            Err(_) => {}
        }
        false
    }

    /// Log an output's coming or going and tell whoever hears outputs.
    fn announce_output(&mut self, entry: &crate::output::Entry, what: &str, event: u32) {
        let _ = writeln!(
            io::stderr(),
            "td-audio: output {} ({}) {what}",
            entry.name,
            entry.key
        );
        self.notify_others(None, subscription::EVENT_SINK | event, entry.index);
    }

    /// Tell whoever hears it that another output plays: the server's
    /// default sink changed, so did the state of the two outputs, and every
    /// stream is now on the new one. A player hears none of it; its one sink
    /// never changes. The log says it too, as nothing else would.
    fn announce_switch(&mut self, from: usize, why: &str) {
        let outputs = self.mixer.outputs();
        let to = outputs.active();
        let from = outputs.entries().get(from).unwrap_or(to);
        let _ = writeln!(
            io::stderr(),
            "td-audio: {why}, {} plays on {}",
            from.name,
            to.name
        );
        let (from, to) = (from.index, to.index);
        self.notify_others(
            None,
            subscription::EVENT_SERVER | subscription::EVENT_CHANGE,
            crate::tag::INVALID_INDEX,
        );
        for index in [from, to] {
            self.notify_others(
                None,
                subscription::EVENT_SINK | subscription::EVENT_CHANGE,
                index,
            );
        }
        for at in 0..self.clients.len() {
            let Some(client) = self.clients.get(at) else {
                continue;
            };
            for index in client.session.sink_input_indexes() {
                self.notify_others(
                    None,
                    subscription::EVENT_SINK_INPUT | subscription::EVENT_CHANGE,
                    index,
                );
            }
        }
    }

    /// Settle the device timeline before applying this wake's client commands.
    /// `true` means the device is gone, whichever ioctl found it so.
    fn observe_device(&mut self) -> io::Result<bool> {
        gone_or(self.observe_device_once())
    }

    fn observe_device_once(&mut self) -> io::Result<bool> {
        if matches!(self.idle_pcm, IdlePcm::Released { .. }) || !self.mixer.sink_is_running() {
            return Ok(false);
        }
        match self.sink.wait(0)? {
            crate::sink::Wait::Gone => Ok(true),
            crate::sink::Wait::Underrun => {
                self.mixer.recover(&mut self.sink)?;
                Ok(false)
            }
            crate::sink::Wait::Writable | crate::sink::Wait::Timeout => {
                match self.mixer.observe_playhead(&mut self.sink) {
                    Ok(()) => Ok(false),
                    Err(error) if is_underrun(&error) => {
                        self.mixer.recover(&mut self.sink)?;
                        Ok(false)
                    }
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(true),
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// Whether the stopped device may start: primed, or a released tail;
    /// or, after a switch from a playing device, what the streams had left
    /// once it has stopped growing for `SWITCH_SETTLE`. A client between
    /// writes grows it again and primes the ring as ever; a finished tail
    /// starts that much late instead of never.
    fn may_start(&mut self) -> bool {
        let period = self.sink.period_frames();
        if self.mixer.ring_frames() < period && self.mixer.drain_padding(&self.sink) > 0 {
            return false;
        }
        if self.mixer.ready_to_start(self.sink.buffer_frames(), period) {
            return true;
        }
        if !self.mixer.ready_to_resume(period) {
            self.resume_held = None;
            return false;
        }
        let held = self.mixer.ring_frames();
        let now = Instant::now();
        match self.resume_held {
            Some((frames, since)) if frames == held => {
                now.saturating_duration_since(since) >= SWITCH_SETTLE
            }
            _ => {
                self.resume_held = Some((held, now));
                false
            }
        }
    }

    /// True skips this pass's PCM operations. A new stream needs the
    /// device before its first pump, even if it is still prebuffering.
    fn idle_playback(&mut self, now: Instant) -> Result<bool, u32> {
        if matches!(self.idle_pcm, IdlePcm::Disabled) {
            return Ok(false);
        }
        let empty = self.mixer.stream_count() == 0
            && !self.mixer.sink_is_running()
            && self.mixer.ring_frames() == 0
            && !self.sink.is_running();
        if let IdlePcm::Released { failed_at } = self.idle_pcm {
            if empty {
                self.idle_pcm = IdlePcm::Released { failed_at: None };
                return Ok(true);
            }
            if failed_at.is_some_and(|at| now.saturating_duration_since(at) < SWITCH_SETTLE) {
                return Ok(true);
            }
            let mut new = match self.open_output(self.mixer.outputs().active_position()) {
                Ok(sink) => sink,
                Err(_) if failed_at.is_none() => {
                    // Give a busy node one idle poll interval, keeping the
                    // client queues intact and the server responsive.
                    self.idle_pcm = IdlePcm::Released {
                        failed_at: Some(now),
                    };
                    return Ok(true);
                }
                Err(error) => return Err(error),
            };
            new.retain_controls(&mut self.sink);
            self.sink = new;
            self.idle_pcm = IdlePcm::Open;
            self.hardware_muted = None;
            self.hardware_failed = None;
            self.follow_hardware();
            return Ok(false);
        }
        if !empty
            || self.recorder.is_some()
            || !self
                .mixer
                .outputs()
                .active()
                .playback
                .as_ref()
                .is_some_and(|pcm| pcm.id == "ALC257 Analog")
        {
            self.idle_pcm = IdlePcm::Open;
            return Ok(false);
        }
        if let IdlePcm::Quiet(since) = self.idle_pcm {
            if now.saturating_duration_since(since) >= Duration::from_secs(5) {
                self.sink.release_pcm();
                self.idle_pcm = IdlePcm::Released { failed_at: None };
                return Ok(true);
            }
        } else {
            self.idle_pcm = IdlePcm::Quiet(now);
        }
        Ok(false)
    }

    /// Hand at most one period of real audio to the device.
    /// `true` means the device is gone.
    fn drive_device(&mut self) -> io::Result<bool> {
        gone_or(self.drive_device_once())
    }

    fn drive_device_once(&mut self) -> io::Result<bool> {
        if !matches!(self.idle_pcm, IdlePcm::Disabled) {
            match self.idle_playback(Instant::now()) {
                Ok(true) => return Ok(false),
                Err(_) => return Ok(true),
                Ok(false) => {}
            }
        }
        match self.sink.wait(0)? {
            crate::sink::Wait::Gone => return Ok(true),
            crate::sink::Wait::Underrun => {
                // applications/audio.md#reaching-the-hardware's recovery: re-prepare and re-prime.
                // The mixer rebases its output axis, so the clients' positions stay consistent
                // across the gap rather than jumping by the lost frames.
                self.mixer.recover(&mut self.sink)?;
                // Deliberately NOT started here. `PREPARE` left the ring empty
                // and `start_threshold` is the boundary, so a START now runs
                // the device on nothing and underruns again immediately. The
                // rule below — prime the ring, or accept an explicitly
                // released finite tail — is the same rule, and a later pass
                // reaches it.
                return Ok(false);
            }
            crate::sink::Wait::Timeout => return Ok(false),
            crate::sink::Wait::Writable => {}
        }
        match self.mixer.pump(&mut self.sink) {
            Ok(pumped) => {
                if pumped.frames_written > 0 {
                    self.fallbacks_without_audio = 0;
                }
            }
            Err(error) if is_underrun(&error) => {
                self.mixer.recover(&mut self.sink)?;
                // Deliberately NOT started here. `PREPARE` left the ring empty
                // and `start_threshold` is the boundary, so a START now runs
                // the device on nothing and underruns again immediately. The
                // rule below — prime the ring, or accept an explicitly
                // released finite tail — is the same rule, and a later pass
                // reaches it.
                return Ok(false);
            }
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(true),
            Err(error) => return Err(error),
        }
        // Start only once there is audio in the ring. `SwParams::set_playback`
        // sets `start_threshold` to the boundary so the device never starts
        // itself, which is what keeps the first sound aligned with the first
        // audio instead of with the silence before it.
        if !self.sink.is_running() && self.may_start() {
            self.sink.start()?;
            self.mixer.note_started();
            self.resume_held = None;
        }
        Ok(false)
    }

    fn service_clients(&mut self) {
        let now = now_usec();
        let mut drop_indexes: Vec<usize> = Vec::new();
        for (index, client) in self.clients.iter_mut().enumerate() {
            client.session.tick(now);
            client.session.service(&mut self.mixer);
            client.collect();
            if client.session.version().is_none() && client.since.elapsed() > AUTH_DEADLINE {
                diagnostic(
                    &self.admission,
                    &mut self.diagnostics,
                    format_args!(
                        "hung up on uid {} pid {}: connected and never authenticated",
                        client.peer.uid, client.peer.pid
                    ),
                );
                drop_indexes.push(index);
                continue;
            }
            if client
                .partial_since
                .is_some_and(|since| since.elapsed() > FRAME_DEADLINE)
            {
                diagnostic(
                    &self.admission,
                    &mut self.diagnostics,
                    format_args!(
                        "hung up on uid {} pid {}: an incomplete protocol frame exceeded \
                         the {FRAME_DEADLINE:?} deadline",
                        client.peer.uid, client.peer.pid
                    ),
                );
                drop_indexes.push(index);
                continue;
            }
            if client.owed() > MAX_PENDING {
                diagnostic(
                    &self.admission,
                    &mut self.diagnostics,
                    format_args!(
                        "hung up on uid {} pid {}: {} bytes owed and not reading",
                        client.peer.uid,
                        client.peer.pid,
                        client.owed()
                    ),
                );
                drop_indexes.push(index);
            }
        }
        self.drop_clients(&drop_indexes);
    }

    fn write_clients(&mut self) {
        let mut drop_indexes: Vec<usize> = Vec::new();
        for (index, client) in self.clients.iter_mut().enumerate() {
            if !client.flush() {
                drop_indexes.push(index);
            }
        }
        self.drop_clients(&drop_indexes);
    }

    /// Remove clients by index, and every mixer stream that went with them.
    ///
    /// Back to front, so an earlier removal does not shift a later index — the
    /// bug that makes a disconnect drop somebody else's audio.
    fn drop_clients(&mut self, indexes: &[usize]) {
        if indexes.is_empty() {
            return;
        }
        let mut sorted = indexes.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut removed_sink_inputs = Vec::new();
        for index in sorted.into_iter().rev() {
            if index >= self.clients.len() {
                continue;
            }
            let mut removed = self.clients.remove(index);
            // A change it made this pass outlives it — the output's level stays
            // where it set it — so the event announcing it is relayed before
            // the client goes, not discarded with it.
            for (event, sink_index) in removed.session.take_global_events() {
                self.notify_others(None, event, sink_index);
            }
            removed_sink_inputs.extend(removed.session.sink_input_indexes());
            self.disconnected = self.disconnected.saturating_add(1);
        }
        // And every stream those clients had is the mixer's to forget. A client
        // that vanishes mid-stream leaves audio queued, and audio nobody owns
        // would keep playing. Dropping the client does not do this: the mixer
        // is a separate table, reconciled here against the sessions that remain.
        self.forget_orphaned_streams();
        for index in removed_sink_inputs {
            self.notify_others(
                None,
                subscription::EVENT_SINK_INPUT | subscription::EVENT_REMOVE,
                index,
            );
        }
    }

    /// Streams whose session is gone.
    ///
    /// The mixer is keyed by ids it issues itself, and a dropped session takes
    /// its streams with it — so the mixer is reconciled against the sessions
    /// that remain rather than trusted to have been told.
    fn forget_orphaned_streams(&mut self) {
        let live: Vec<crate::mixer::StreamId> = self
            .clients
            .iter()
            .flat_map(|client| client.session.stream_ids())
            .collect();
        self.mixer.retain(&live);
    }

    /// Unbind. Called on the way out so a restart does not meet its own socket.
    ///
    /// The device is drained rather than dropped: applications/audio.md#reaching-the-hardware's
    /// `DRAIN` exists for exactly this, and stopping with audio in the ring truncates whatever was
    /// playing. The bound inside `drain_all` is what keeps a wedged card from hanging shutdown.
    pub fn shutdown(&mut self) {
        if let Some((stream, _)) = self.recorder.take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        if self.voice.take().is_some() && self.path == Path::new(SOCKET_PATH) {
            let _ = std::fs::remove_file(VOICE_PATH);
        }
        if !matches!(self.idle_pcm, IdlePcm::Released { .. }) {
            let _ = self.mixer.drain_all(&mut self.sink, 64);
            let _ = self.sink.drain();
        }
        let generation = self.mixer.outputs().generation();
        if let Some(keeping) = self.state.as_mut() {
            let unsaved = keeping.unsaved.is_some() || generation != keeping.seen;
            let text = match keeping.pending.take() {
                Some((of, text)) if unsaved && of == generation => Some(text),
                _ => unsaved
                    .then(|| self.mixer.outputs().state_text(&self.admission).ok())
                    .flatten(),
            };
            keeping.saver.finish(text);
            keeping.unsaved = None;
            keeping.seen = generation;
        }
        for diagnostic in &self.diagnostics {
            eprintln!("td-audio: {diagnostic}");
        }
        eprintln!(
            "td-audio: {} closing with {} client(s) and {} stream(s); \
             {} peer(s) refused, {} hung up on",
            self.socket_path().display(),
            self.client_count(),
            self.stream_count(),
            self.refused,
            self.disconnected
        );
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Microseconds since the epoch, for the timing replies' server timestamp.
///
/// A clock read that fails is reported as zero rather than propagated: a
/// timestamp is the one field in a timing reply a client can survive being
/// wrong, and refusing to answer at all would stall it.
fn now_usec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Remove a socket left behind by a previous daemon — and only a socket.
fn remove_stale_socket(path: &Path) -> io::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a socket", path.display()),
        ));
    }
    std::fs::remove_file(path)
}

/// One line about a client that was hung up on. applications/audio.md#the-daemon-and-its-account
/// wants the refusal to be able to say why.
fn diagnostic(
    admission: &impl crate::allocation::Reservations,
    diagnostics: &mut Vec<String>,
    message: fmt::Arguments<'_>,
) {
    if diagnostics.len() >= MAX_DAEMON_DIAGNOSTICS {
        return;
    }
    if crate::allocation::reserve_vec(admission, diagnostics, 1).is_ok() {
        if let Ok(line) = crate::allocation::format_in(admission, message) {
            let _ = crate::allocation::push_in(admission, diagnostics, line);
        }
    }
}

/// A device result, with an error that means the device went away read as
/// its going away.
fn gone_or(outcome: io::Result<bool>) -> io::Result<bool> {
    match outcome {
        Err(error) if is_gone(&error) => Ok(true),
        other => other,
    }
}

fn report_disconnect(
    admission: &impl crate::allocation::Reservations,
    diagnostics: &mut Vec<String>,
    peer: &sys::Peer,
    reason: &Disconnect,
    streams: usize,
) {
    diagnostic(
        admission,
        diagnostics,
        format_args!(
            "hung up on uid {} pid {} with {streams} stream(s): {reason}",
            peer.uid, peer.pid
        ),
    );
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used)]
    /// What every microphone delivered before others were taken.
    const STEREO: Shape = Shape {
        format: Format::S16,
        channels: 2,
        rate: 48_000,
    };

    fn microphones(cards: &[(u32, u32)]) -> Microphones {
        Microphones::of(cards.iter().map(|&(card, device)| Microphone {
            card,
            device,
            kind: Kind::Internal,
        }))
    }

    /// AMD's digital microphones: 32-bit samples, whose high half is the
    /// clip's sample, not its low one.
    #[test]
    fn wide_samples_keep_their_high_bits() {
        let sample = 0x1234_5678i32;
        for (format, bytes) in [
            (Format::S32, sample.to_le_bytes().to_vec()),
            (Format::S24Packed, sample.to_le_bytes()[1..].to_vec()),
            (Format::S16, sample.to_le_bytes()[2..].to_vec()),
        ] {
            for channels in [1, 2] {
                let shape = Shape {
                    format,
                    channels,
                    rate: 48_000,
                };
                let mut out = [0; 2];
                let pcm = bytes.repeat(3 * channels as usize);
                Mono::default()
                    .downsample(shape, &pcm, &mut out, 1.0)
                    .unwrap();
                assert_eq!(i16::from_le_bytes(out), 0x1234, "{format:?} {channels}");
                let mut torn = Mono::default();
                assert!(torn.downsample(shape, &pcm[1..], &mut [0; 8], 1.0).is_err());
            }
        }
        // Full scale in both channels neither wraps nor loses its sign.
        let shape = Shape {
            format: Format::S32,
            ..STEREO
        };
        for (sample, expected) in [(i32::MIN, i16::MIN), (i32::MAX, i16::MAX)] {
            let mut out = [0; 2];
            let pcm = sample.to_le_bytes().repeat(6);
            Mono::default()
                .downsample(shape, &pcm, &mut out, 1.0)
                .unwrap();
            assert_eq!(i16::from_le_bytes(out), expected);
        }
    }

    /// A second at any rate is a second of clip, however the reads cut it,
    /// and a steady level stays that level.
    #[test]
    fn every_rate_becomes_sixteen_kilohertz() {
        for rate in [96_000, 48_000, 44_100, 32_000, 16_000, 8_000] {
            let shape = Shape {
                format: Format::S16,
                channels: 1,
                rate,
            };
            let mut mono = Mono::default();
            let mut out = vec![0; 32_000];
            for read in 1_000i16.to_le_bytes().repeat(rate as usize).chunks(774) {
                mono.downsample(shape, read, &mut out, 1.0).unwrap();
            }
            assert_eq!(mono.bytes, 32_000, "{rate}");
            assert!(out.chunks(2).all(|s| s == 1_000i16.to_le_bytes()), "{rate}");
        }
        let shape = Shape { rate: 0, ..STEREO };
        assert!(Mono::default()
            .downsample(shape, &[0; 4], &mut [0; 8], 1.0)
            .is_err());
    }

    /// A card with no capture switch is silenced all the same: the mute ends
    /// the recording, closes the device and nothing of the clip is answered.
    #[test]
    fn a_mute_closes_a_recording_microphone() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static CLOSED: AtomicBool = AtomicBool::new(false);
        struct Loud;
        impl Read for Loud {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                std::thread::sleep(Duration::from_millis(1));
                out.fill(0x55);
                Ok(out.len())
            }
        }
        impl Drop for Loud {
            fn drop(&mut self) {
                CLOSED.store(true, Ordering::SeqCst);
            }
        }
        let (mut server, _path) = server("mute-closes");
        let (mut client, stream) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(&[3]).unwrap();
        let cancel = stream.try_clone().unwrap();
        let shape = Shape {
            format: Format::S32,
            ..STEREO
        };
        let worker = std::thread::spawn(move || {
            let _ = record_from(stream, vec![0; 8192], 1.0, || Ok((Loud, shape)));
        });
        server.recorder = Some((cancel, worker));
        let mut first = [0; 6401];
        client.read_exact(&mut first).unwrap();
        assert!(!CLOSED.load(Ordering::SeqCst));
        server.mixer.set_input_muted(true);
        server.service_voice();
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.recorder.is_some() {
            assert!(Instant::now() < deadline, "the mute left it recording");
            std::thread::sleep(Duration::from_millis(1));
            server.service_voice();
        }
        assert!(CLOSED.load(Ordering::SeqCst), "the microphone stays open");
        let _ = client.write_all(&[1]);
        let mut rest = Vec::new();
        let _ = client.read_to_end(&mut rest);
        assert!(
            rest.is_empty() || rest.first() == Some(&255),
            "a finished clip was answered"
        );
        server.shutdown();
    }

    /// A microphone that appears alone, with no output beside it, is found
    /// by a rescan and told the mute; one that goes is told nothing.
    #[test]
    fn a_microphone_that_only_records_is_hotplugged() {
        let (server, _path, proc) = hotplug_server("hotplug-mic", &[(0, "Intel")]);
        let mut server = server.with_input(Microphones::default(), record_input);
        passes(&mut server, 1);
        assert_eq!(server.input_applied, Some(false));
        let table = std::fs::read_to_string(proc.path().join("pcm")).unwrap();
        let listed = format!("{table}24-00: USB Audio : USB Audio : capture 1\n");
        std::fs::write(proc.path().join("pcm"), listed).unwrap();
        std::fs::create_dir(proc.path().join("card24")).unwrap();
        std::fs::write(proc.path().join("card24/id"), "Mic\n").unwrap();
        std::fs::write(proc.path().join("card24/usbid"), "0d8c:0014\n").unwrap();
        assert!(!server.rescan_outputs());
        assert_eq!(server.mixer.outputs().entries().len(), 1, "not an output");
        assert_eq!(
            server.microphones.iter().collect::<Vec<_>>(),
            [Microphone {
                card: 24,
                device: 0,
                kind: Kind::Usb
            }]
        );
        assert_eq!(server.input_applied, None);
        server.follow_input();
        assert!(INPUT_WRITES.lock().unwrap().contains(&(24, false)));
        std::fs::write(proc.path().join("pcm"), table).unwrap();
        assert!(!server.rescan_outputs());
        assert_eq!(server.microphones, Microphones::default());
        server.shutdown();
    }

    #[test]
    fn voice_record_scales_both_complete_blocks_and_the_final_tail() {
        let (mut client, stream) = UnixStream::pair().unwrap();
        // The tail comes in a read of its own: stop only once it was taken.
        struct Mic(std::io::Cursor<Vec<u8>>, std::sync::mpsc::Sender<()>);
        impl Read for Mic {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                match self.0.read(out)? {
                    0 => {
                        let _ = self.1.send(());
                        Err(io::ErrorKind::WouldBlock.into())
                    }
                    n => Ok(n),
                }
            }
        }
        // Half volume scales every sample from 0x0808 to 0x0101.
        let mut mixer = Mixer::new(Spec::fixed());
        mixer.set_input_volume(crate::mixer::VOLUME_NORM / 2);
        let gain = mixer.input_gain();
        let (drained, all_read) = std::sync::mpsc::channel();
        let source = Mic(std::io::Cursor::new(vec![8; 38412]), drained);
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let worker = std::thread::spawn(move || {
            record_from(stream, vec![0; CLIP_BYTES], gain, || Ok((source, STEREO)))
        });
        client.write_all(&[3]).unwrap();
        let mut packet = [0; 6401];
        client.read_exact(&mut packet).unwrap();
        assert_eq!(packet[0], 255);
        assert_eq!(&packet[1..], &[1; 6400]);
        all_read.recv_timeout(Duration::from_secs(2)).unwrap();
        client.write_all(&[1]).unwrap();
        worker.join().unwrap().unwrap();
        let mut tail = Vec::new();
        client.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, [0, 0, 25, 2, 1, 1]);
    }
    #[test]
    fn prompt_keeps_a_full_minute_and_memo_streams_past_it_in_bounded_space() {
        struct Mic(usize);
        impl Read for Mic {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let n = self.0.min(out.len());
                out[..n].fill(7);
                self.0 -= n;
                Ok(n)
            }
        }
        for (mode, size) in [(3, CLIP_BYTES), (4, CLIP_BYTES + 6400)] {
            let (mut client, stream) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let worker = std::thread::spawn(move || {
                record_from(stream, vec![0; 8192], 1.0, || {
                    Ok((Mic((CLIP_BYTES + 6400) * 6), STEREO))
                })
            });
            client.write_all(&[mode]).unwrap();
            for _ in 0..size / 6400 {
                let mut block = [0; 6401];
                client.read_exact(&mut block).unwrap();
                assert_eq!(block[0], 255);
                assert!(block[1..].iter().all(|&b| b == 7));
            }
            client.write_all(&[1]).unwrap();
            let mut length = [0; 4];
            client.read_exact(&mut length).unwrap();
            assert_eq!(u32::from_be_bytes(length) as usize, size);
            worker.join().unwrap().unwrap();
        }
    }

    #[test]
    fn voice_gain_attenuates_boosts_and_saturates_both_polarities() {
        let mut mixer = Mixer::new(Spec::fixed());
        assert_eq!(mixer.input_gain(), 1.0);
        for (percent, sample, expected) in [
            (0, 1234i16, 0),
            (50, -800, -100),
            (100, -32123, -32123),
            (150, 800, 2700),
            (150, 30000, i16::MAX),
            (150, -30000, i16::MIN),
        ] {
            mixer.set_input_volume(td_pulse::client::mic_volume_of(percent));
            let mut out = [0; 2];
            Mono::default()
                .downsample(
                    STEREO,
                    &sample.to_le_bytes().repeat(6),
                    &mut out,
                    mixer.input_gain(),
                )
                .unwrap();
            assert_eq!(i16::from_le_bytes(out), expected);
        }
    }

    #[test]
    fn voice_mixes_complete_stereo_frames_across_periods_and_stops_at_capacity() {
        let mut mono = super::Mono::default();
        let mut out = [0; 2];
        mono.downsample(STEREO, &[6, 0, 0, 0], &mut out, 1.0)
            .unwrap();
        mono.downsample(STEREO, &[12, 0, 0, 0, 0, 0, 0, 0], &mut out, 1.0)
            .unwrap();
        assert_eq!(i16::from_le_bytes(out), 3);
        assert!(mono.downsample(STEREO, &[0; 12], &mut out, 1.0).is_err());
    }
    use super::*;
    use crate::device::{Kind, Microphone};
    use crate::pcm::Format;
    use crate::proto::command;
    use crate::sink::{AudioSink, MemorySink, Wait};
    use crate::tag;
    use crate::wire;

    fn admits(policy: &Policy, peer: &sys::Peer) -> bool {
        policy.role(peer).is_some()
    }

    impl<S: AudioSink> Server<S> {
        /// The output's level, and the first player's application level.
        pub(crate) fn levels(&self) -> (u32, Option<(u32, bool)>) {
            let app = self
                .clients
                .iter()
                .find(|client| client.role == Role::Player)
                .map(|client| client.session.app_level());
            (self.mixer.master_volume(), app)
        }
    }

    pub(crate) fn socket_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("td-audio-{}-{}", name, std::process::id()))
    }

    fn server(name: &str) -> (Server<MemorySink>, PathBuf) {
        let path = socket_path(name);
        let _ = std::fs::remove_file(&path);
        // Match the production default: eight 1,024-frame periods.  A larger
        // synthetic ring would require correspondingly more client data
        // before the target-floor invariant permits START.
        let mut sink = MemorySink::new(Spec::fixed(), 8_192, 1_024);
        sink.start().unwrap();
        let uid = own_uid();
        let server = Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &path,
            sink,
            Policy::for_uid(uid),
        )
        .unwrap();
        (server, path)
    }

    #[test]
    fn only_an_unmuted_output_peer_can_begin_voice_and_mute_revokes_it() {
        let dir = td_fs::TempDir::new("td-voice").unwrap();
        let path = dir.path().join("voice");
        let mut server = Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &dir.path().join("native"),
            MemorySink::new(Spec::fixed(), 8192, 1024),
            Policy::for_uid(own_uid()).with_output_uid(own_uid()),
        )
        .unwrap()
        .with_input(microphones(&[(23, 0)]), record_input);
        let found = vec![crate::device::Output {
            playback: crate::device::Playback {
                card: 23,
                device: 0,
                id: "test".into(),
                name: "test".into(),
                subdevices: 1,
            },
            key: "test:0".into(),
            name: "test".into(),
        }];
        server.offer(
            OutputSet::discovered(&crate::UNLIMITED, found, 0).unwrap(),
            memory_output,
        );
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        server.voice = Some(listener);
        let connect = || {
            let socket = UnixStream::connect(&path).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_millis(500)))
                .unwrap();
            socket
        };
        // Controller takes precedence over a conflicting output UID.
        let mut controller = connect();
        server.wait().unwrap();
        assert!(server.poll.readiness(1).readable);
        server.service_voice();
        assert!(server.recorder.is_none());
        assert_eq!(controller.read(&mut [0]).unwrap(), 0);
        server.policy.allowed_uids.clear();
        server.mixer.set_input_muted(true);
        let mut muted = connect();
        server.service_voice();
        assert!(server.recorder.is_none());
        assert_eq!(muted.read(&mut [0]).unwrap(), 0);
        server.mixer.set_input_muted(false);
        let mut active = connect();
        server.service_voice();
        assert!(server.recorder.is_some());
        server.mixer.set_input_muted(true);
        server.mixer.set_input_muted(false);
        server.service_voice();
        assert_eq!(active.read(&mut [0]).unwrap(), 0);
        let mut retry = connect();
        let deadline = Instant::now() + Duration::from_millis(500);
        while server
            .recorder
            .as_ref()
            .is_some_and(|(_, worker)| !worker.is_finished())
        {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        server.service_voice();
        assert!(server.recorder.is_some());
        server.shutdown();
        assert_eq!(retry.read(&mut [0]).unwrap(), 0);
    }

    #[test]
    fn production_sessions_keep_one_period_behind_the_selected_device_ring() {
        let (mut server, path) = server("target-floor");
        assert_eq!(server.sink.buffer_frames(), 8_192);
        assert_eq!(server.sink.period_frames(), 1_024);
        assert_eq!(server.mixer.target_floor_frames(), 9_216);
        server.shutdown();
        assert!(!path.exists());
    }

    /// A stopped sink whose descriptor is nevertheless always writable, which
    /// is the state a prepared ALSA playback PCM presents before real audio.
    struct WritableIdleSink {
        inner: MemorySink,
        ready: UnixStream,
        _peer: UnixStream,
    }

    impl WritableIdleSink {
        fn new() -> Self {
            let (ready, peer) = UnixStream::pair().unwrap();
            Self {
                inner: MemorySink::fixed(),
                ready,
                _peer: peer,
            }
        }
    }

    impl AudioSink for WritableIdleSink {
        fn spec(&self) -> Spec {
            self.inner.spec()
        }

        fn device_delay(&mut self) -> io::Result<u64> {
            self.inner.device_delay()
        }

        fn wait(&mut self, timeout_ms: i32) -> io::Result<Wait> {
            self.inner.wait(timeout_ms)
        }

        fn write(&mut self, pcm: &[u8]) -> io::Result<usize> {
            self.inner.write(pcm)
        }

        fn start(&mut self) -> io::Result<()> {
            self.inner.start()
        }

        fn stop(&mut self) -> io::Result<()> {
            self.inner.stop()
        }

        fn drain(&mut self) -> io::Result<()> {
            self.inner.drain()
        }

        fn recover(&mut self) -> io::Result<()> {
            self.inner.recover()
        }

        fn buffer_frames(&self) -> u64 {
            self.inner.buffer_frames()
        }

        fn period_frames(&self) -> u64 {
            self.inner.period_frames()
        }

        fn raw_fd(&self) -> Option<RawFd> {
            Some(self.ready.as_raw_fd())
        }

        fn is_running(&self) -> bool {
            self.inner.is_running()
        }
    }

    #[test]
    fn an_idle_writable_pcm_does_not_spin_the_event_loop() {
        let path = socket_path("idle-writable");
        let _ = std::fs::remove_file(&path);
        let uid = own_uid();
        let mut server = Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &path,
            WritableIdleSink::new(),
            Policy::for_uid(uid),
        )
        .unwrap();
        let began = Instant::now();
        assert_eq!(server.run(Some(2)).unwrap(), Stopped::Finished);
        assert!(
            began.elapsed() >= Duration::from_millis(WAIT_MS as u64),
            "the permanently writable PCM bypassed the idle poll timeout"
        );
        server.shutdown();
    }

    #[test]
    fn each_poll_wake_observes_the_device_before_client_commands() {
        let source = include_str!("serve.rs");
        let start = source.find("pub fn pass(&mut self)").unwrap();
        let end = source
            .get(start..)
            .unwrap()
            .find("fn finish_device_gone")
            .unwrap();
        let pass = source.get(start..start + end).unwrap();
        let observe = pass.find("self.observe_device()?").unwrap();
        let commands = pass.find("self.read_clients();").unwrap();
        assert!(observe < commands);
    }

    /// This test process's uid, read from `/proc/self/status` so the test needs
    /// no syscall of its own.
    pub(crate) fn own_uid() -> u32 {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|text| {
                text.lines()
                    .find_map(|line| line.strip_prefix("Uid:"))
                    .and_then(|rest| rest.split_whitespace().next().map(|s| s.to_string()))
            })
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    }

    fn control(packet: &[u8]) -> Vec<u8> {
        wire::control_frame(packet)
    }

    pub(crate) fn build(
        command: u32,
        tag_value: u32,
        body: impl FnOnce(&mut tag::Writer),
    ) -> Vec<u8> {
        let mut writer = tag::Writer::new();
        writer.u32(command).u32(tag_value);
        body(&mut writer);
        control(&writer.into_bytes())
    }

    pub(crate) fn auth_packet() -> Vec<u8> {
        build(command::AUTH, 0, |writer| {
            writer
                .u32(35)
                .arbitrary(&[0u8; crate::session::AUTH_COOKIE_LEN]);
        })
    }

    /// Read whatever the server has written, without blocking forever.
    pub(crate) fn drain_socket(stream: &mut UnixStream) -> Vec<u8> {
        stream.set_nonblocking(true).unwrap();
        let mut out = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => out.extend_from_slice(buffer.get(..read).unwrap_or(&[])),
                Err(_) => break,
            }
        }
        out
    }

    /// Every control packet's command, in order.
    fn commands_in(bytes: &[u8]) -> Vec<u32> {
        control_packets(bytes)
            .iter()
            .filter_map(|packet| wire::command_and_tag(packet).ok().map(|(c, _)| c))
            .collect()
    }

    fn first_command(bytes: &[u8]) -> Option<u32> {
        control_packets(bytes)
            .first()
            .and_then(|packet| wire::command_and_tag(packet).ok().map(|(c, _)| c))
    }

    fn control_packets(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut decoder = wire::Decoder::new();
        decoder.push(bytes);
        let mut packets = Vec::new();
        while let Some(frame) = decoder.next_frame() {
            match frame {
                Ok(wire::Frame::Control(packet)) => packets.push(packet),
                Ok(_) => {}
                // A frame td-pulse refuses, such as one over `CONTROL_MAX`, is
                // a failure to report, not one to retry forever.
                Err(error) => panic!("the server sent a frame td-pulse refuses: {error:?}"),
            }
        }
        packets
    }

    pub(crate) fn created_sink_input(bytes: &[u8]) -> Option<u32> {
        let mut decoder = wire::Decoder::new();
        decoder.push(bytes);
        while let Some(frame) = decoder.next_frame() {
            let Ok(wire::Frame::Control(packet)) = frame else {
                continue;
            };
            let mut reader = tag::Reader::new(&packet);
            if reader.u32().ok()? != command::REPLY {
                continue;
            }
            let _tag = reader.u32().ok()?;
            let _channel = reader.u32().ok()?;
            return reader.u32().ok();
        }
        None
    }

    fn subscription_events(bytes: &[u8]) -> Vec<(u32, u32)> {
        control_packets(bytes)
            .into_iter()
            .filter_map(|packet| {
                let mut reader = tag::Reader::new(&packet);
                if reader.u32().ok()? != command::SUBSCRIBE_EVENT
                    || reader.u32().ok()? != tag::INVALID_INDEX
                {
                    return None;
                }
                let event = reader.u32().ok()?;
                let index = reader.u32().ok()?;
                reader.finish().ok()?;
                Some((event, index))
            })
            .collect()
    }

    fn sink_input_state(bytes: &[u8], expected_tag: u32) -> Option<(u32, u32, Vec<u32>, bool)> {
        for packet in control_packets(bytes) {
            let mut reader = tag::Reader::new(&packet);
            if reader.u32().ok()? != command::REPLY || reader.u32().ok()? != expected_tag {
                continue;
            }
            let index = reader.u32().ok()?;
            let _name = reader.string().ok()?;
            let _module = reader.u32().ok()?;
            let client = reader.u32().ok()?;
            let _sink = reader.u32().ok()?;
            let _spec = reader.sample_spec().ok()?;
            let _map = reader.channel_map().ok()?;
            let volume = reader.cvolume().ok()?;
            let _queued = reader.usec().ok()?;
            let _device = reader.usec().ok()?;
            let _resample = reader.string().ok()?;
            let _driver = reader.string().ok()?;
            let muted = reader.boolean().ok()?;
            return Some((index, client, volume, muted));
        }
        None
    }

    /// The socket is 0666 and the daemon does not create its directory.
    /// applications/audio.md#the-daemon-and-its-account specifies both, and a 0600 socket would
    /// exclude the jailed app.
    #[test]
    fn the_socket_is_world_writable_because_the_gate_is_peercred() {
        let (mut server, path) = server("mode");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, SOCKET_MODE,
            "applications/audio.md#the-daemon-and-its-account pins the socket at 0666"
        );
        assert_eq!(server.socket_path(), path.as_path());
        server.shutdown();
        assert!(!path.exists(), "the socket is removed on the way out");
    }

    #[test]
    fn a_readiness_probe_does_not_start_or_break_the_pcm() {
        let path = socket_path("probe");
        let _ = std::fs::remove_file(&path);
        let sink = MemorySink::fixed();
        let uid = own_uid();
        let mut server = Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &path,
            sink,
            Policy::for_uid(uid),
        )
        .unwrap();
        let probe = UnixStream::connect(&path).unwrap();
        server.pass().unwrap();
        drop(probe);
        server.pass().unwrap();

        assert_eq!(server.client_count(), 0);
        assert_eq!(server.stream_count(), 0);
        assert_eq!(server.sink.frames_written(), 0);
        assert!(!server.sink.is_running());
        server.shutdown();
    }

    /// A large readable socket gets one bounded batch while another readable
    /// client gets its own batch in the same pass. The retained complete
    /// frames force a zero-timeout next pass instead of blocking for new I/O.
    #[test]
    fn one_pass_bounds_each_clients_control_work() {
        let (mut server, path) = server("control-fairness");
        let mut first = UnixStream::connect(&path).unwrap();
        let mut second = UnixStream::connect(&path).unwrap();
        first.write_all(&auth_packet()).unwrap();
        second.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut first);
        let _ = drain_socket(&mut second);

        let mut questions = Vec::new();
        for tag_value in 0..64 {
            questions.extend(build(command::GET_SERVER_INFO, tag_value, |_| {}));
        }
        first.write_all(&questions).unwrap();
        second.write_all(&questions).unwrap();
        server.pass().unwrap();

        assert_eq!(control_packets(&drain_socket(&mut first)).len(), 32);
        assert_eq!(control_packets(&drain_socket(&mut second)).len(), 32);
        assert!(server
            .clients
            .iter()
            .all(|client| client.session.input_deferred()));
        assert!(server
            .clients
            .iter()
            .all(|client| !client.session.output_overflowed()));
        server.shutdown();
    }

    /// The global frame budget charges work performed, not each client's full
    /// allowance. More than eight one-frame clients therefore all make
    /// progress in one pass; charging 32 apiece would stop after the eighth.
    #[test]
    fn one_frame_clients_share_the_actual_work_budget() {
        let (mut server, path) = server("actual-frame-budget");
        let mut clients = Vec::new();
        for batch in 0..3 {
            let before = server.client_count();
            for _ in 0..MAX_CLIENTS_PER_PID {
                let mut client = UnixStream::connect(&path).unwrap();
                client.write_all(&auth_packet()).unwrap();
                clients.push(client);
            }
            server.pass().unwrap();
            for held in server.clients.iter_mut().skip(before) {
                held.peer.pid = 30_000 + batch;
            }
            server.pass().unwrap();
        }
        for client in &mut clients {
            let _ = drain_socket(client);
            client
                .write_all(&build(command::GET_SERVER_INFO, 50, |_| {}))
                .unwrap();
        }
        server.pass().unwrap();
        assert!(clients.iter_mut().all(|client| {
            control_packets(&drain_socket(client))
                .iter()
                .any(|packet| wire::command_and_tag(packet) == Ok((command::REPLY, 50)))
        }));
        server.shutdown();
    }

    /// A partial frame discovered only after the bounded complete-frame batch
    /// still gets its own progress deadline.
    #[test]
    fn deferred_complete_frames_cannot_hide_an_abandoned_partial_frame() {
        let (mut server, path) = server("deferred-partial-frame");
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut client);

        let mut input = Vec::new();
        for tag_value in 0..33 {
            input.extend(build(command::GET_SERVER_INFO, tag_value, |_| {}));
        }
        input.extend(wire::Descriptor::encode(1024, 0, 0, 0));
        client.write_all(&input).unwrap();
        server.pass().unwrap();
        assert!(server.clients.first().unwrap().session.input_deferred());
        assert!(server.clients.first().unwrap().partial_since.is_none());

        server.pass().unwrap();
        let held = server.clients.first().unwrap();
        assert!(!held.session.input_deferred());
        assert!(held.session.has_incomplete_input());
        assert!(
            held.partial_since.is_some(),
            "the deferred branch exposed a partial frame without arming it"
        );
        server.shutdown();
    }

    /// A stale socket is replaced; a regular file with the same name is not,
    /// because deleting an unrelated file to make room is a worse failure than
    /// refusing to start.
    #[test]
    fn a_stale_socket_is_replaced_but_a_regular_file_is_not() {
        let path = socket_path("stale");
        let _ = std::fs::remove_file(&path);
        let mut sink = MemorySink::fixed();
        sink.start().unwrap();
        let first = Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &path,
            sink,
            Policy::for_uid(own_uid()),
        )
        .unwrap();
        drop(first);
        // The socket is still on disk; binding again must succeed.
        let mut sink = MemorySink::fixed();
        sink.start().unwrap();
        let mut second = Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &path,
            sink,
            Policy::for_uid(own_uid()),
        )
        .unwrap();
        second.shutdown();

        std::fs::write(&path, b"not a socket").unwrap();
        let sink = MemorySink::fixed();
        let error = match Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &path,
            sink,
            Policy::for_uid(own_uid()),
        ) {
            Ok(_) => panic!("a regular file was replaced by a socket"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        let _ = std::fs::remove_file(&path);
    }

    /// A real client connects, authenticates and creates a stream over a real
    /// socket. This is the rung: bytes on a socket become a mixer stream.
    #[test]
    fn a_client_connects_authenticates_and_plays() {
        let (mut server, path) = server("play");
        let mut client = UnixStream::connect(&path).unwrap();
        client.set_nonblocking(false).unwrap();

        client.write_all(&auth_packet()).unwrap();
        // Two passes: the first accepts the connection and reads the packet,
        // the second finds the socket writable and flushes the reply. A daemon
        // that needed only one would be one that wrote while holding the read.
        server.pass().unwrap();
        server.pass().unwrap();
        assert_eq!(server.client_count(), 1);
        assert_eq!(
            first_command(&drain_socket(&mut client)),
            Some(command::REPLY)
        );

        // The version-35 create request.
        let create = build(command::CREATE_PLAYBACK_STREAM, 1, |writer| {
            writer
                .sample_spec(tag::SampleSpec {
                    format: crate::proto::format::SAMPLE_S16LE,
                    channels: 2,
                    rate: 48_000,
                })
                .channel_map(&crate::session::CHANNEL_MAP)
                .u32(tag::INVALID_INDEX)
                .null_string()
                .u32(tag::INVALID_INDEX)
                .boolean(false)
                .u32(tag::INVALID_INDEX)
                .u32(tag::INVALID_INDEX)
                .u32(tag::INVALID_INDEX)
                .u32(0)
                .cvolume(&[crate::mixer::VOLUME_NORM, crate::mixer::VOLUME_NORM]);
            for _ in 0..9 {
                writer.boolean(false);
            }
            writer.proplist(&[tag::text_property("media.name", "over a socket")]);
            for _ in 0..7 {
                writer.boolean(false);
            }
            writer.u8(0);
        });
        client.set_nonblocking(false).unwrap();
        client.write_all(&create).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        assert_eq!(server.stream_count(), 1, "the client has a mixer stream");
        assert_eq!(
            first_command(&drain_socket(&mut client)),
            Some(command::REPLY)
        );

        // And audio on the stream channel reaches the device.
        let mut pcm = Vec::new();
        for _ in 0..9600 * 2 {
            pcm.extend_from_slice(&900i16.to_le_bytes());
        }
        let mut audio = wire::Descriptor::encode(pcm.len() as u32, 0, 0, 0).to_vec();
        audio.extend_from_slice(&pcm);
        client.write_all(&audio).unwrap();
        for _ in 0..4 {
            server.pass().unwrap();
        }
        assert!(
            server.sink.frames_written() > 0,
            "audio from the socket never reached the device"
        );
        // Prebuffering forbids a silent period before the client's first data.
        let samples = server.sink.samples();
        assert!(
            samples
                .get(..64)
                .is_some_and(|run| run.iter().all(|s| *s == 900)),
            "the client's audio arrived altered or in pieces"
        );
        server.shutdown();
    }

    /// A client that hangs up loses its mixer stream. Audio nobody owns would
    /// keep playing, and the mixer would keep summing it forever.
    #[test]
    fn a_client_that_leaves_takes_its_stream_with_it() {
        let (mut server, path) = server("leave");
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        let create = build(command::CREATE_PLAYBACK_STREAM, 1, |writer| {
            writer
                .sample_spec(tag::SampleSpec {
                    format: crate::proto::format::SAMPLE_S16LE,
                    channels: 2,
                    rate: 48_000,
                })
                .channel_map(&crate::session::CHANNEL_MAP)
                .u32(tag::INVALID_INDEX)
                .null_string()
                .u32(tag::INVALID_INDEX)
                .boolean(false)
                .u32(tag::INVALID_INDEX)
                .u32(tag::INVALID_INDEX)
                .u32(tag::INVALID_INDEX)
                .u32(0)
                .cvolume(&[crate::mixer::VOLUME_NORM, crate::mixer::VOLUME_NORM]);
            for _ in 0..9 {
                writer.boolean(false);
            }
            writer.proplist(&[]);
            for _ in 0..7 {
                writer.boolean(false);
            }
            writer.u8(0);
        });
        client.write_all(&create).unwrap();
        server.pass().unwrap();
        assert_eq!(server.stream_count(), 1);

        drop(client);
        for _ in 0..3 {
            server.pass().unwrap();
        }
        assert_eq!(server.client_count(), 0);
        assert_eq!(
            server.stream_count(),
            0,
            "the mixer still holds a dead stream"
        );
        server.shutdown();
    }

    /// Recovering from an underrun does not start the device on an empty ring.
    ///
    /// `PREPARE` discards the ring, and `start_threshold` is the boundary, so a
    /// `START` with nothing queued runs the device on silence and underruns
    /// again at the next pointer update — a prepare/start/XRUN churn that never
    /// converges. The rule below starts only after the ring is fully primed or
    /// every accepted contribution is an explicitly released finite tail.
    #[test]
    fn recovery_does_not_start_the_device_on_an_empty_ring() {
        let (mut server, _path) = server("recovery");
        // Ask the device for more than it holds, which is what an underrun is.
        server.sink.advance(1_000_000);
        assert!(!server.sink.is_running(), "the underrun stopped it");

        server.pass().unwrap();
        assert!(
            !server.sink.is_running(),
            "started on a ring PREPARE had just emptied"
        );

        // And it does start again once there is audio to start on.
        let id = server.mixer.open(4096).unwrap();
        let audio = vec![0u8; 4 * 512];
        server.mixer.write(id, &audio).unwrap();
        server.mixer.set_prebuffer(id, 0, false).unwrap();
        server.pass().unwrap();
        assert!(server.sink.is_running(), "and it never started at all");
        server.shutdown();
    }

    #[test]
    fn a_quiet_draining_client_keeps_a_partial_batch_device_pollable() {
        let root = td_fs::TempDir::new("audio-batch-drain").unwrap();
        let mut sink = MemorySink::new(crate::sink::Spec::fixed(), 16, 4);
        sink.batch = true;
        let mut server = Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &root.path().join("audio"),
            sink,
            Policy::for_uid(own_uid()),
        )
        .unwrap();
        let id = server.mixer.open(32).unwrap();
        server.mixer.write(id, &[17; 12]).unwrap();
        server.mixer.begin_drain(id, 0).unwrap();
        server.drive_device().unwrap();
        assert!(!server.sink.is_running());
        assert!(server.has_device_work());
        server.drive_device().unwrap();
        assert!(server.sink.is_running());
        assert_eq!(server.sink.frames_written(), 4);
        assert!(!server.has_device_work());
        assert!(!server.mixer.is_drained(id).unwrap());
        server.sink.advance(4);
        server.observe_device().unwrap();
        assert!(server.mixer.is_drained(id).unwrap());
    }

    /// Production starts a prepared PCM only after every whole-period slot is
    /// primed, rather than racing the first client period against playback.
    #[test]
    fn a_continuous_stream_primes_the_ring_before_device_start() {
        let path = socket_path("prime");
        let _ = std::fs::remove_file(&path);
        let sink = MemorySink::new(crate::sink::Spec::fixed(), 12, 4);
        let mut server = Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &path,
            sink,
            Policy::for_uid(own_uid()),
        )
        .unwrap();
        let id = server.mixer.open(32).unwrap();
        server.mixer.write(id, &[0u8; 16 * 4]).unwrap();

        assert!(!server.drive_device().unwrap());
        assert!(!server.sink.is_running());
        assert!(!server.drive_device().unwrap());
        assert!(!server.sink.is_running());
        assert!(!server.drive_device().unwrap());
        assert!(
            server.sink.is_running(),
            "the primed ring was never started"
        );
        assert_eq!(server.sink.frames_written(), 12);
        server.shutdown();
    }

    /// A create request at version 35, as a modern client sends it.
    fn create_request(tag_number: u32, corked: bool) -> Vec<u8> {
        build(command::CREATE_PLAYBACK_STREAM, tag_number, |writer| {
            writer
                .sample_spec(tag::SampleSpec {
                    format: crate::proto::format::SAMPLE_S16LE,
                    channels: 2,
                    rate: 48_000,
                })
                .channel_map(&crate::session::CHANNEL_MAP)
                .u32(tag::INVALID_INDEX)
                .null_string()
                .u32(tag::INVALID_INDEX)
                .boolean(corked)
                .u32(tag::INVALID_INDEX)
                .u32(tag::INVALID_INDEX)
                .u32(tag::INVALID_INDEX)
                .u32(0)
                .cvolume(&[crate::mixer::VOLUME_NORM, crate::mixer::VOLUME_NORM]);
            for _ in 0..9 {
                writer.boolean(false);
            }
            writer.proplist(&[]);
            for _ in 0..7 {
                writer.boolean(false);
            }
            writer.u8(0);
        })
    }

    /// TWO clients each play a stream. This is
    /// applications/audio.md#the-daemon-and-its-account's "mix from the start —
    /// browser plus notification".
    ///
    /// It did not work. Every session numbers its Pulse channels from zero, and
    /// that number was handed straight to the shared mixer as its key, so the
    /// SECOND client to create a stream collided with the first and was refused
    /// with `PA_ERR_INTERNAL`. Every other test here, and the whole live
    /// libpulse run, used one client — which is exactly why nothing caught it.
    #[test]
    fn two_clients_each_get_a_stream_of_their_own() {
        let (mut server, path) = server("twoclients");
        let mut first = UnixStream::connect(&path).unwrap();
        let mut second = UnixStream::connect(&path).unwrap();
        first.write_all(&auth_packet()).unwrap();
        second.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        assert_eq!(server.client_count(), 2);
        let _ = drain_socket(&mut first);
        let _ = drain_socket(&mut second);

        first.write_all(&create_request(1, false)).unwrap();
        second.write_all(&create_request(1, false)).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();

        let first_reply = drain_socket(&mut first);
        let second_reply = drain_socket(&mut second);
        assert_eq!(
            first_command(&first_reply),
            Some(command::REPLY),
            "the first client's stream"
        );
        assert_eq!(
            first_command(&second_reply),
            Some(command::REPLY),
            "and the second client's, which used to be PA_ERR_INTERNAL"
        );
        assert_ne!(
            created_sink_input(&first_reply),
            created_sink_input(&second_reply),
            "sink-input indexes are process-global, not per connection"
        );
        assert_eq!(server.stream_count(), 2, "two streams, not one");
        server.shutdown();
    }

    pub(crate) const BROWSER_UID: u32 = 65536;

    /// A deployment policy whose browser account is `BROWSER_UID`, for a
    /// daemon running as `own`.
    pub(crate) fn browser_policy(own: u32) -> Policy {
        Policy::deployment_policy(own, Ok(()), || {
            crate::app_policy::Policy::from_tables(
                "td-bus-applications-v2\t1000\nfirefox\tservice\torg.mozilla.firefox\n",
                "td-accounts-v1\napplication\tfirefox\t65536\n",
            )
            .map_err(io::Error::other)
        })
        .unwrap()
    }

    /// A connection through the production admission path, with the
    /// credentials the kernel would report for `uid` and `pid`: one test
    /// process cannot be the browser's account itself.
    pub(crate) fn admit_as(server: &mut Server<MemorySink>, uid: u32, pid: i32) -> UnixStream {
        let (ours, theirs) = UnixStream::pair().unwrap();
        theirs.set_nonblocking(true).unwrap();
        server.admit(theirs, sys::Peer { pid, uid, gid: uid }, &mut false);
        ours
    }

    fn error_code(bytes: &[u8], expected_tag: u32) -> Option<u32> {
        control_packets(bytes).into_iter().find_map(|packet| {
            let mut reader = tag::Reader::new(&packet);
            if reader.u32().ok()? != command::ERROR || reader.u32().ok()? != expected_tag {
                return None;
            }
            reader.u32().ok()
        })
    }

    /// The REPLY packet answering `expected_tag`, if one arrived.
    fn reply_packet(bytes: &[u8], expected_tag: u32) -> Option<Vec<u8>> {
        control_packets(bytes).into_iter().find(|packet| {
            let mut reader = tag::Reader::new(packet);
            reader.u32().ok() == Some(command::REPLY) && reader.u32().ok() == Some(expected_tag)
        })
    }

    /// The level and mute a `GET_SINK_INFO` reply reports.
    fn reported_output(reply: &[u8]) -> (Vec<u32>, bool) {
        let mut reader = tag::Reader::new(reply);
        // Command, tag, index, name, description, sample spec, channel map,
        // owner module: then the cvolume and the mute flag.
        for _ in 0..8 {
            reader.skip().unwrap();
        }
        (reader.cvolume().unwrap(), reader.boolean().unwrap())
    }

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len() / 2)
            .map(|at| u8::from_str_radix(&text[at * 2..at * 2 + 2], 16).unwrap())
            .collect()
    }

    /// Master volume and mute, end to end over the socket. A controller sets
    /// both with the packets the pinned libpulse 17.0 actually sends, sees
    /// them in sink info, and its fellow controller hears one sink CHANGE
    /// event per write. A player's sink writes are a command this server does
    /// not have — even malformed, because they are refused before parsing —
    /// and its view of the sink stays byte-identical: unity, unmuted, and no
    /// event.
    #[test]
    fn a_controller_sets_the_output_level_and_a_player_neither_can_nor_sees_it() {
        let (mut server, path) = server("master-volume");
        server.policy = browser_policy(own_uid());
        let mut player = admit_as(&mut server, BROWSER_UID, 7);
        let mut setter = UnixStream::connect(&path).unwrap();
        let mut watcher = UnixStream::connect(&path).unwrap();
        for socket in [&mut player, &mut setter, &mut watcher] {
            socket.write_all(&auth_packet()).unwrap();
        }
        server.pass().unwrap();
        server.pass().unwrap();
        for socket in [&mut player, &mut setter, &mut watcher] {
            let _ = drain_socket(socket);
        }
        for socket in [&mut player, &mut setter, &mut watcher] {
            socket
                .write_all(&build(command::SUBSCRIBE, 10, |writer| {
                    writer.u32(subscription::MASK_ALL);
                }))
                .unwrap();
        }
        server.pass().unwrap();
        server.pass().unwrap();
        let sink_info = build(command::GET_SINK_INFO, 11, |writer| {
            writer.u32(0).null_string();
        });
        player.write_all(&sink_info).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut watcher);
        let _ = drain_socket(&mut setter);
        let player_view_before = reply_packet(&drain_socket(&mut player), 11).unwrap();

        // The player: refused before the arguments are read.
        let half = crate::mixer::VOLUME_NORM / 2;
        let mut probes = build(command::SET_SINK_VOLUME, 20, |writer| {
            writer.u32(0).null_string().cvolume(&[half, half]);
        });
        probes.extend(build(command::SET_SINK_MUTE, 21, |writer| {
            writer.u32(0).null_string().boolean(true);
        }));
        probes.extend(build(command::SET_SINK_VOLUME, 22, |writer| {
            writer.u32(0);
        }));
        player.write_all(&probes).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let answers = drain_socket(&mut player);
        for probe in [20, 21, 22] {
            assert_eq!(
                error_code(&answers, probe),
                Some(crate::proto::error::NOTIMPLEMENTED),
                "player probe {probe}"
            );
        }
        assert_eq!(
            server.clients.len(),
            3,
            "the malformed write disconnected nobody"
        );
        assert_eq!(
            (server.mixer.master_volume(), server.mixer.master_muted()),
            (crate::mixer::VOLUME_NORM, false)
        );
        assert_eq!(subscription_events(&drain_socket(&mut watcher)), Vec::new());

        // The controller, with libpulse 17.0's own bytes, unchanged: each is
        // td-pulse's fixture, found in its source rather than retyped. Each
        // batch is one pass and its tags are distinct within it. By name at
        // 75%, then by index with uneven channels; then mute by index; then
        // pactl's mute of the sink named "0", which is already muted.
        let fixtures = include_str!("../../td-pulse-protocol/src/proto.rs");
        let batches: &[&[(&str, u32, usize)]] = &[
            &[
                (
                    "4c000000244c000000034cffffffff744044454641554c545f53494e4b400076020000c0000000c000",
                    3,
                    1,
                ),
                ("4c000000244c000000024c000000004e76020000800000004000", 2, 1),
            ],
            &[("4c000000274c000000034c000000004e31", 3, 1)],
            &[("4c000000274c000000024cffffffff74300031", 2, 0)],
        ];
        let sink_change = (subscription::EVENT_SINK | subscription::EVENT_CHANGE, 0);
        for batch in batches {
            let mut writes = Vec::new();
            for (hex, _, _) in *batch {
                assert!(fixtures.contains(hex), "{hex} is not a td-pulse capture");
                writes.extend(control(&unhex(hex)));
            }
            setter.write_all(&writes).unwrap();
            server.pass().unwrap();
            server.pass().unwrap();
            let answers = drain_socket(&mut setter);
            let mut changes = 0;
            for &(_, tag_value, changed) in *batch {
                assert!(
                    reply_packet(&answers, tag_value).is_some(),
                    "captured write tag {tag_value} was answered with a REPLY"
                );
                changes += changed;
            }
            // The writer hears its own change once, as Pulse's subscribers
            // do, every other controller hears it once, and a write that
            // changes nothing is announced to nobody.
            assert_eq!(subscription_events(&answers), vec![sink_change; changes]);
            assert_eq!(
                subscription_events(&drain_socket(&mut watcher)),
                vec![sink_change; changes]
            );
        }
        assert_eq!(
            (server.mixer.master_volume(), server.mixer.master_muted()),
            (0x8000, true),
            "the loudest channel of the last level, and muted"
        );

        // Each sees the sink as its role allows.
        setter.write_all(&sink_info).unwrap();
        player.write_all(&sink_info).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let controller_view = reply_packet(&drain_socket(&mut setter), 11).unwrap();
        assert_eq!(reported_output(&controller_view), (vec![0x8000; 2], true));
        let player_answers = drain_socket(&mut player);
        assert_eq!(subscription_events(&player_answers), Vec::new());
        assert_eq!(
            reply_packet(&player_answers, 11).unwrap(),
            player_view_before,
            "the player's sink is unchanged to the byte"
        );
        assert_eq!(
            reported_output(&player_view_before),
            (vec![crate::mixer::VOLUME_NORM; 2], false)
        );

        // A selector naming no sink is NOENTITY, and changes nothing.
        setter
            .write_all(&build(command::SET_SINK_MUTE, 30, |writer| {
                writer
                    .u32(tag::INVALID_INDEX)
                    .string("elsewhere")
                    .boolean(false);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        assert_eq!(
            error_code(&drain_socket(&mut setter), 30),
            Some(crate::proto::error::NOENTITY)
        );
        assert!(server.mixer.master_muted());
        assert_eq!(subscription_events(&drain_socket(&mut watcher)), Vec::new());

        // Malformed requests are INVALID, as Pulse answers, and change
        // nothing: no channels (no loudest one to take), PA_VOLUME_INVALID
        // (above every level), three channels on a stereo sink, and a
        // selector that names the sink both ways or neither.
        let invalid = tag::INVALID_INDEX;
        let mut probes = build(command::SET_SINK_VOLUME, 40, |writer| {
            writer.u32(0).null_string().cvolume(&[]);
        });
        probes.extend(build(command::SET_SINK_VOLUME, 41, |writer| {
            writer.u32(0).null_string().cvolume(&[0x1000, 0xFFFF_FFFF]);
        }));
        probes.extend(build(command::SET_SINK_VOLUME, 42, |writer| {
            writer.u32(0).null_string().cvolume(&[0x1000; 3]);
        }));
        probes.extend(build(command::SET_SINK_VOLUME, 43, |writer| {
            writer.u32(0).string("td-audio").cvolume(&[0x1000, 0x1000]);
        }));
        probes.extend(build(command::SET_SINK_MUTE, 44, |writer| {
            writer.u32(invalid).null_string().boolean(false);
        }));
        setter.write_all(&probes).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let answers = drain_socket(&mut setter);
        for probe in 40..=44 {
            assert_eq!(
                error_code(&answers, probe),
                Some(crate::proto::error::INVALID),
                "probe {probe}"
            );
        }
        assert_eq!(
            (server.mixer.master_volume(), server.mixer.master_muted()),
            (0x8000, true)
        );
        assert_eq!(subscription_events(&answers), Vec::new());
        assert_eq!(subscription_events(&drain_socket(&mut watcher)), Vec::new());
    }

    /// `create_request` with the stream named `name`.
    pub(crate) fn named_create_request(tag_number: u32, name: &str) -> Vec<u8> {
        build(command::CREATE_PLAYBACK_STREAM, tag_number, |writer| {
            writer
                .sample_spec(tag::SampleSpec {
                    format: crate::proto::format::SAMPLE_S16LE,
                    channels: 2,
                    rate: 48_000,
                })
                .channel_map(&crate::session::CHANNEL_MAP)
                .u32(tag::INVALID_INDEX)
                .null_string()
                .u32(tag::INVALID_INDEX)
                .boolean(false)
                .u32(tag::INVALID_INDEX)
                .u32(tag::INVALID_INDEX)
                .u32(tag::INVALID_INDEX)
                .u32(0)
                .cvolume(&[crate::mixer::VOLUME_NORM, crate::mixer::VOLUME_NORM]);
            for _ in 0..9 {
                writer.boolean(false);
            }
            writer.proplist(&[tag::text_property("media.name", name)]);
            for _ in 0..7 {
                writer.boolean(false);
            }
            writer.u8(0);
        })
    }

    pub(crate) fn client_name_packet(tag_number: u32, application: &str) -> Vec<u8> {
        build(command::SET_CLIENT_NAME, tag_number, |writer| {
            writer.proplist(&[tag::text_property("application.name", application)]);
        })
    }

    fn property_value(properties: &[tag::Property], key: &str) -> Option<String> {
        properties
            .iter()
            .find(|property| property.key == key)
            .map(|property| {
                String::from_utf8_lossy(&property.value)
                    .trim_end_matches('\0')
                    .to_string()
            })
    }

    /// One sink-input entry as a version-35 reply writes it.
    #[derive(Debug)]
    struct SinkInputEntry {
        index: u32,
        name: String,
        client: u32,
        sink: u32,
        volume: Vec<u32>,
        muted: bool,
        properties: Vec<tag::Property>,
    }

    fn sink_input_entries(reply: &[u8]) -> Vec<SinkInputEntry> {
        let mut reader = tag::Reader::new(reply);
        reader.u32().unwrap();
        reader.u32().unwrap();
        let mut entries = Vec::new();
        while reader.finish().is_err() {
            let index = reader.u32().unwrap();
            let name = reader.string().unwrap().unwrap_or_default();
            reader.skip().unwrap();
            let client = reader.u32().unwrap();
            let sink = reader.u32().unwrap();
            for _ in 0..2 {
                reader.skip().unwrap();
            }
            let volume = reader.cvolume().unwrap();
            for _ in 0..4 {
                reader.skip().unwrap();
            }
            let muted = reader.boolean().unwrap();
            let properties = reader.proplist().unwrap();
            for _ in 0..4 {
                reader.skip().unwrap();
            }
            entries.push(SinkInputEntry {
                index,
                name,
                client,
                sink,
                volume,
                muted,
                properties,
            });
        }
        entries
    }

    /// `(index, name, application.name)` per client-info entry.
    fn client_entries(reply: &[u8]) -> Vec<(u32, String, Option<String>)> {
        let mut reader = tag::Reader::new(reply);
        reader.u32().unwrap();
        reader.u32().unwrap();
        let mut entries = Vec::new();
        while reader.finish().is_err() {
            let index = reader.u32().unwrap();
            let name = reader.string().unwrap().unwrap_or_default();
            reader.skip().unwrap();
            reader.skip().unwrap();
            let properties = reader.proplist().unwrap();
            entries.push((index, name, property_value(&properties, "application.name")));
        }
        entries
    }

    /// A controller lists every stream and every connection. A player's
    /// application is named from its uid, whatever it calls itself, and the
    /// text it chose reaches the controller without control characters. A
    /// player's own view is unchanged: the three list commands are ones this
    /// server does not have, and its own stream is described exactly as
    /// before, raw name and all.
    #[test]
    fn a_controller_lists_every_stream_and_client_and_a_player_lists_nothing() {
        let (mut server, path) = server("lists");
        server.policy = browser_policy(own_uid());
        let mut player = admit_as(&mut server, BROWSER_UID, 7);
        let mut controller = UnixStream::connect(&path).unwrap();
        for socket in [&mut player, &mut controller] {
            socket.write_all(&auth_packet()).unwrap();
        }
        server.pass().unwrap();
        player
            .write_all(&client_name_packet(2, "td-update"))
            .unwrap();
        controller
            .write_all(&client_name_packet(2, "td-mixer"))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut player);
        let _ = drain_socket(&mut controller);
        let hostile = "tab\u{1b}[2J\u{7}title";
        player.write_all(&named_create_request(3, hostile)).unwrap();
        controller
            .write_all(&named_create_request(3, "a notification"))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let player_stream = created_sink_input(&drain_socket(&mut player)).unwrap();
        let controller_stream = created_sink_input(&drain_socket(&mut controller)).unwrap();

        // libpulse 17.0's own requests, as td-pulse's `captured_17` pins them
        // (each tag 2, so one per round).
        const SINK_INPUT_LIST: &str = "4c0000001e4c00000002";
        const CLIENT_LIST: &str = "4c0000001c4c00000002";
        const CLIENT_INFO_3: &str = "4c0000001b4c000000024c00000003";
        let ask = |server: &mut Server<MemorySink>, socket: &mut UnixStream, hex: &str| {
            socket.write_all(&control(&unhex(hex))).unwrap();
            server.pass().unwrap();
            server.pass().unwrap();
            drain_socket(socket)
        };
        for probe in [SINK_INPUT_LIST, CLIENT_LIST, CLIENT_INFO_3] {
            assert_eq!(
                error_code(&ask(&mut server, &mut player, probe), 2),
                Some(crate::proto::error::NOTIMPLEMENTED),
                "player list probe {probe}"
            );
        }
        player
            .write_all(&build(command::GET_SINK_INPUT_INFO, 13, |writer| {
                writer.u32(player_stream);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let own = sink_input_entries(&reply_packet(&drain_socket(&mut player), 13).unwrap());
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].name, hostile, "its own name, as it sent it");
        assert_eq!(property_value(&own[0].properties, "application.name"), None);

        let stream_list = ask(&mut server, &mut controller, SINK_INPUT_LIST);
        let client_list = ask(&mut server, &mut controller, CLIENT_LIST);
        let mut streams = sink_input_entries(&reply_packet(&stream_list, 2).unwrap());
        streams.sort_by_key(|entry| entry.index);
        let summary: Vec<(u32, &str, Option<String>)> = streams
            .iter()
            .map(|entry| {
                (
                    entry.index,
                    entry.name.as_str(),
                    property_value(&entry.properties, "application.name"),
                )
            })
            .collect();
        let mut expected = vec![
            (player_stream, "tab[2Jtitle", Some("firefox".to_string())),
            (
                controller_stream,
                "a notification",
                Some("td-mixer".to_string()),
            ),
        ];
        expected.sort_by_key(|entry| entry.0);
        assert_eq!(summary, expected);
        let player_entry = streams
            .iter()
            .find(|entry| entry.index == player_stream)
            .unwrap();
        assert_eq!(
            property_value(&player_entry.properties, "media.name").as_deref(),
            Some("tab[2Jtitle")
        );
        let mut clients = client_entries(&reply_packet(&client_list, 2).unwrap());
        clients.sort();
        let player_client = player_entry.client;
        let names: Vec<(u32, &str)> = clients
            .iter()
            .map(|(index, name, _)| (*index, name.as_str()))
            .collect();
        assert!(names.contains(&(player_client, "firefox")), "{names:?}");
        assert!(
            names.iter().any(|(_, name)| *name == "td-mixer"),
            "{names:?}"
        );
        assert_eq!(names.len(), 2);

        controller
            .write_all(&build(command::GET_CLIENT_INFO, 30, |writer| {
                writer.u32(player_client);
            }))
            .unwrap();
        controller
            .write_all(&build(command::GET_CLIENT_INFO, 31, |writer| {
                writer.u32(9_999);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let answers = drain_socket(&mut controller);
        assert_eq!(
            client_entries(&reply_packet(&answers, 30).unwrap()),
            vec![(player_client, "firefox".into(), Some("firefox".into()))]
        );
        assert_eq!(
            error_code(&answers, 31),
            Some(crate::proto::error::NOENTITY)
        );
    }

    /// The human's level for an application is the daemon's, and the
    /// application cannot undo it: not by unmuting or raising its own stream,
    /// not by opening another, and not by reconnecting. The controller sees
    /// the level it set; the player sees its own, and is told nothing.
    #[test]
    fn an_application_cannot_undo_the_humans_mute() {
        let (mut server, path) = server("app-mute");
        server.policy = browser_policy(own_uid());
        let mut player = admit_as(&mut server, BROWSER_UID, 7);
        let mut controller = UnixStream::connect(&path).unwrap();
        for socket in [&mut player, &mut controller] {
            socket.write_all(&auth_packet()).unwrap();
        }
        server.pass().unwrap();
        let _ = drain_socket(&mut player);
        let _ = drain_socket(&mut controller);
        player.write_all(&named_create_request(3, "video")).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let first = created_sink_input(&drain_socket(&mut player)).unwrap();
        player
            .write_all(&build(command::SUBSCRIBE, 4, |writer| {
                writer.u32(subscription::MASK_ALL);
            }))
            .unwrap();
        controller
            .write_all(&build(command::SUBSCRIBE, 4, |writer| {
                writer.u32(subscription::MASK_ALL);
            }))
            .unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut player);
        let _ = drain_socket(&mut controller);

        let quarter = crate::mixer::VOLUME_NORM / 4;
        let mut writes = build(command::SET_SINK_INPUT_VOLUME, 10, |writer| {
            writer.u32(first).cvolume(&[quarter, quarter]);
        });
        writes.extend(build(command::SET_SINK_INPUT_MUTE, 11, |writer| {
            writer.u32(first).boolean(true);
        }));
        controller.write_all(&writes).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let answers = drain_socket(&mut controller);
        assert_eq!(error_code(&answers, 10), None);
        assert_eq!(error_code(&answers, 11), None);
        let change = (
            subscription::EVENT_SINK_INPUT | subscription::EVENT_CHANGE,
            first,
        );
        assert_eq!(subscription_events(&answers), vec![change; 2]);
        assert_eq!(subscription_events(&drain_socket(&mut player)), Vec::new());

        let ids = |server: &Server<MemorySink>| -> Vec<crate::mixer::StreamId> {
            server
                .clients
                .iter()
                .filter(|client| client.role == Role::Player)
                .flat_map(|client| client.session.stream_ids())
                .collect()
        };
        let levels = |server: &Server<MemorySink>| -> Vec<Option<(u32, bool)>> {
            ids(server)
                .into_iter()
                .map(|id| server.mixer.app_level(id))
                .collect()
        };
        assert_eq!(levels(&server), vec![Some((quarter, true))]);

        // The application unmutes and raises its own stream, and opens
        // another: every stream still plays under the human's mute.
        let norm = crate::mixer::VOLUME_NORM;
        let mut writes = build(command::SET_SINK_INPUT_MUTE, 20, |writer| {
            writer.u32(first).boolean(false);
        });
        writes.extend(build(command::SET_SINK_INPUT_VOLUME, 21, |writer| {
            writer.u32(first).cvolume(&[norm, norm]);
        }));
        writes.extend(named_create_request(22, "another"));
        player.write_all(&writes).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut player);
        assert_eq!(levels(&server), vec![Some((quarter, true)); 2]);

        // The controller sees its level; the player sees its own.
        controller
            .write_all(&build(command::GET_SINK_INPUT_INFO, 30, |writer| {
                writer.u32(first);
            }))
            .unwrap();
        player
            .write_all(&build(command::GET_SINK_INPUT_INFO, 30, |writer| {
                writer.u32(first);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let seen = sink_input_entries(&reply_packet(&drain_socket(&mut controller), 30).unwrap());
        assert_eq!(
            (seen[0].volume.clone(), seen[0].muted),
            (vec![quarter; 2], true)
        );
        let own = sink_input_entries(&reply_packet(&drain_socket(&mut player), 30).unwrap());
        assert_eq!(
            (own[0].volume.clone(), own[0].muted),
            (vec![norm; 2], false)
        );

        // Reconnecting starts at the human's level too.
        drop(player);
        for _ in 0..3 {
            server.pass().unwrap();
        }
        assert!(ids(&server).is_empty());
        let mut player = admit_as(&mut server, BROWSER_UID, 8);
        player.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut player);
        player.write_all(&named_create_request(3, "back")).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut player);
        assert_eq!(levels(&server), vec![Some((quarter, true))]);

        // Unmuting is the human's to do, and restores the level.
        let latest = server
            .clients
            .iter()
            .find(|client| client.role == Role::Player)
            .and_then(|client| client.session.sink_input_indexes().first().copied())
            .unwrap();
        let _ = drain_socket(&mut controller);
        controller
            .write_all(&build(command::SET_SINK_INPUT_MUTE, 40, |writer| {
                writer.u32(latest).boolean(false);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        assert_eq!(levels(&server), vec![Some((quarter, false))]);
        // And setting what is already set announces nothing.
        let _ = drain_socket(&mut controller);
        controller
            .write_all(&build(command::SET_SINK_INPUT_MUTE, 41, |writer| {
                writer.u32(latest).boolean(false);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let answers = drain_socket(&mut controller);
        assert_eq!(error_code(&answers, 41), None);
        assert_eq!(subscription_events(&answers), Vec::new());
    }

    /// Every stream the mixer allows, each with the longest name the protocol
    /// carries in all three of its names, lists in one reply that fits one
    /// control frame, the most td-pulse's decoder accepts and a sixteenth of the
    /// session's output bound, so the listing controller is not dropped; and
    /// each name it is shown is cut to `DISPLAY_MAX` on a character boundary.
    #[test]
    fn a_full_table_of_maximum_length_names_lists_in_one_frame() {
        let (mut server, path) = server("full-list");
        let name: String = "é".repeat(tag::STRING_MAX / 2);
        assert_eq!(name.len(), tag::STRING_MAX);
        let per_client = crate::session::MAX_STREAMS_PER_CLIENT;
        let owners = crate::mixer::MAX_STREAMS / per_client;
        let mut sockets = Vec::new();
        for owner in 0..owners {
            let mut socket = admit_as(&mut server, own_uid(), 100 + owner as i32);
            socket.write_all(&auth_packet()).unwrap();
            socket.write_all(&client_name_packet(1, &name)).unwrap();
            sockets.push(socket);
        }
        server.pass().unwrap();
        for socket in &mut sockets {
            let _ = drain_socket(socket);
        }
        // One create per owner per pass, so no socket buffer fills.
        for stream in 0..per_client {
            for socket in &mut sockets {
                socket
                    .write_all(&named_create_request(10 + stream as u32, &name))
                    .unwrap();
            }
            server.pass().unwrap();
            server.pass().unwrap();
            for socket in &mut sockets {
                let _ = drain_socket(socket);
            }
        }
        assert_eq!(server.mixer.stream_count(), crate::mixer::MAX_STREAMS);
        let mut lister = UnixStream::connect(&path).unwrap();
        lister.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut lister);
        lister
            .write_all(&build(command::GET_SINK_INPUT_INFO_LIST, 2, |_| {}))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let reply = reply_packet(&drain_socket(&mut lister), 2).expect("a list reply");
        // One control frame: td-pulse, which the CLI and the panel read with,
        // refuses a larger one, and the session bound is sixteen of these.
        assert!(reply.len() <= wire::CONTROL_MAX, "{} bytes", reply.len());
        assert_eq!(server.clients.len(), owners + 1, "nobody was disconnected");
        let entries = sink_input_entries(&reply);
        assert_eq!(entries.len(), crate::mixer::MAX_STREAMS);
        let cut = "é".repeat(crate::session::DISPLAY_MAX / 2);
        for entry in &entries {
            assert_eq!(entry.name, cut);
            assert_eq!(
                property_value(&entry.properties, "application.name").as_deref(),
                Some(cut.as_str())
            );
        }
    }

    /// The compositor's uid is admitted only when the unit names it, and in
    /// the `Output` role alone: the browser's account and a controller uid
    /// keep their own roles if named, and nobody else is admitted by it.
    #[test]
    fn the_compositor_is_admitted_to_the_output_alone() {
        let peer = |uid| sys::Peer {
            pid: 1,
            uid,
            gid: uid,
        };
        let policy = browser_policy(994).with_output_uid(993);
        assert_eq!(policy.role(&peer(993)), Some(Role::Output));
        assert_eq!(policy.permitted(), [994, 1000, 65536, 993]);
        for uid in [0, 992, 995, 1001] {
            assert_eq!(policy.role(&peer(uid)), None, "{uid}");
        }
        let named_browser = browser_policy(994).with_output_uid(BROWSER_UID);
        assert_eq!(named_browser.role(&peer(BROWSER_UID)), Some(Role::Player));
        assert_eq!(named_browser.permitted(), [994, 1000, 65536]);
        let named_seat = browser_policy(994).with_output_uid(SEAT_UID);
        assert_eq!(named_seat.role(&peer(SEAT_UID)), Some(Role::Controller));
    }

    /// The compositor sees and sets the output's real level and mute, and
    /// hears the output change whoever changed it. It hears nothing of
    /// another connection's streams, cannot list them or their clients, an
    /// index it names that belongs to one answers as if nobody held it, and
    /// it cannot play a stream of its own. A player hears nothing of what the
    /// compositor sets and still sees the output at unity.
    #[test]
    fn the_compositor_sets_and_hears_the_output_and_nothing_else() {
        const COMPOSITOR_UID: u32 = 993;
        let (mut server, path) = server("compositor");
        server.policy = browser_policy(own_uid()).with_output_uid(COMPOSITOR_UID);
        let mut compositor = admit_as(&mut server, COMPOSITOR_UID, 8);
        let mut player = admit_as(&mut server, BROWSER_UID, 7);
        let mut controller = UnixStream::connect(&path).unwrap();
        for socket in [&mut compositor, &mut player, &mut controller] {
            socket.write_all(&auth_packet()).unwrap();
        }
        server.pass().unwrap();
        // Both subscribe to everything, so what each does not hear is the
        // fan-out's choice and not a missing subscription.
        for socket in [&mut compositor, &mut player] {
            socket
                .write_all(&build(command::SUBSCRIBE, 2, |writer| {
                    writer.u32(subscription::MASK_ALL);
                }))
                .unwrap();
        }
        server.pass().unwrap();
        for socket in [&mut compositor, &mut player, &mut controller] {
            let _ = drain_socket(socket);
        }

        // Another connection's stream: created and changed, unheard.
        player.write_all(&named_create_request(3, "a tab")).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let tab = created_sink_input(&drain_socket(&mut player)).unwrap();
        controller
            .write_all(&build(command::SET_SINK_INPUT_MUTE, 3, |writer| {
                writer.u32(tab).boolean(true);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut controller);
        assert_eq!(
            subscription_events(&drain_socket(&mut compositor)),
            Vec::new()
        );

        // The output: set by the compositor, read back, and heard when a
        // controller changes it.
        let half = crate::mixer::VOLUME_NORM / 2;
        let mut writes = build(command::SET_SINK_VOLUME, 4, |writer| {
            writer.u32(0).null_string().cvolume(&[half, half]);
        });
        writes.extend(build(command::GET_SINK_INFO, 5, |writer| {
            writer.u32(0).null_string();
        }));
        compositor.write_all(&writes).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let answers = drain_socket(&mut compositor);
        assert_eq!(error_code(&answers, 4), None);
        assert_eq!(
            reported_output(&reply_packet(&answers, 5).unwrap()),
            (vec![half, half], false)
        );
        let change = (subscription::EVENT_SINK | subscription::EVENT_CHANGE, 0);
        assert_eq!(subscription_events(&answers), vec![change]);
        assert_eq!(server.mixer.master_volume(), half);
        player
            .write_all(&build(command::GET_SINK_INFO, 20, |writer| {
                writer.u32(0).null_string();
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let seen = drain_socket(&mut player);
        assert_eq!(subscription_events(&seen), Vec::new());
        let norm = crate::mixer::VOLUME_NORM;
        assert_eq!(
            reported_output(&reply_packet(&seen, 20).unwrap()),
            (vec![norm, norm], false)
        );
        controller
            .write_all(&build(command::SET_SINK_MUTE, 6, |writer| {
                writer.u32(0).null_string().boolean(true);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        assert_eq!(
            subscription_events(&drain_socket(&mut compositor)),
            vec![change]
        );

        // Lists are commands it does not have; streams are nobody's.
        let mut probes = build(command::GET_SINK_INPUT_INFO_LIST, 10, |_| {});
        probes.extend(build(command::GET_CLIENT_INFO_LIST, 11, |_| {}));
        probes.extend(build(command::GET_SINK_INPUT_INFO, 12, |writer| {
            writer.u32(tab);
        }));
        probes.extend(build(command::SET_SINK_INPUT_MUTE, 13, |writer| {
            writer.u32(tab).boolean(false);
        }));
        probes.extend(build(command::GET_CLIENT_INFO, 14, |writer| {
            writer.u32(0);
        }));
        probes.extend(named_create_request(15, "a chime"));
        compositor.write_all(&probes).unwrap();
        // Each routed probe holds the ones behind it to the next pass.
        for _ in 0..4 {
            server.pass().unwrap();
        }
        let answers = drain_socket(&mut compositor);
        for probe in [10, 11, 14, 15] {
            assert_eq!(
                error_code(&answers, probe),
                Some(crate::proto::error::NOTIMPLEMENTED),
                "{probe}"
            );
        }
        for probe in [12, 13] {
            assert_eq!(
                error_code(&answers, probe),
                Some(crate::proto::error::NOENTITY),
                "{probe}"
            );
        }
        let app = server
            .clients
            .iter()
            .find(|client| client.role == Role::Player)
            .map(|client| client.session.app_level());
        assert_eq!(
            app,
            Some((crate::mixer::VOLUME_NORM, true)),
            "the human's mute stands"
        );
        assert_eq!(
            server.mixer.stream_count(),
            1,
            "the compositor plays nothing"
        );

        // The player's departure removes a stream the compositor never
        // heard of, so it hears nothing of that either.
        drop(player);
        server.pass().unwrap();
        server.pass().unwrap();
        assert_eq!(
            subscription_events(&drain_socket(&mut compositor)),
            Vec::new()
        );
    }

    /// A controller whose one read holds a valid sink write and then a frame
    /// that breaks its schema is dropped in that pass. The level it set
    /// outlives it, so the event announcing the level must too.
    #[test]
    fn a_dropped_controllers_last_change_is_still_announced() {
        let (mut server, path) = server("dropped-setter");
        let mut setter = UnixStream::connect(&path).unwrap();
        let mut watcher = UnixStream::connect(&path).unwrap();
        for socket in [&mut setter, &mut watcher] {
            socket.write_all(&auth_packet()).unwrap();
        }
        server.pass().unwrap();
        watcher
            .write_all(&build(command::SUBSCRIBE, 10, |writer| {
                writer.u32(subscription::MASK_ALL);
            }))
            .unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut setter);
        let _ = drain_socket(&mut watcher);
        let half = crate::mixer::VOLUME_NORM / 2;
        let mut writes = build(command::SET_SINK_VOLUME, 20, |writer| {
            writer.u32(0).null_string().cvolume(&[half, half]);
        });
        // A mute with no selector name or value: a schema failure.
        writes.extend(build(command::SET_SINK_MUTE, 21, |writer| {
            writer.u32(0);
        }));
        setter.write_all(&writes).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        assert_eq!(server.clients.len(), 1, "the setter was dropped");
        assert_eq!(server.mixer.master_volume(), half);
        assert_eq!(
            subscription_events(&drain_socket(&mut watcher)),
            vec![(subscription::EVENT_SINK | subscription::EVENT_CHANGE, 0)]
        );
    }

    /// `pactl get-sink-volume 0` names the sink `"0"` with an invalid index —
    /// libpulse 17.0's own bytes below — and a Pulse server resolves a decimal
    /// name as the index. Any role may look the sink up this way.
    #[test]
    fn a_sink_named_by_its_number_is_the_sink() {
        let (mut server, _path) = server("numeric-name");
        server.policy = browser_policy(own_uid());
        let mut player = admit_as(&mut server, BROWSER_UID, 7);
        player.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut player);
        player
            .write_all(&control(&unhex("4c000000154c000000024cffffffff743000")))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let reply = reply_packet(&drain_socket(&mut player), 2).expect("sink info");
        assert_eq!(
            reported_output(&reply),
            (vec![crate::mixer::VOLUME_NORM; 2], false)
        );
    }

    /// An application account is a player. Another connection's stream is
    /// absent to it: no subscription event, and inspection, volume and mute
    /// all answer `NOENTITY` without touching the owner's stream. Its own
    /// stream stays fully controllable, and a controller still reaches it.
    #[test]
    fn a_player_cannot_observe_or_change_another_connections_stream() {
        let (mut server, path) = server("player-isolation");
        server.policy = browser_policy(own_uid());
        let mut player = admit_as(&mut server, BROWSER_UID, 7);
        let mut owner = UnixStream::connect(&path).unwrap();
        player.write_all(&auth_packet()).unwrap();
        owner.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let roles: Vec<Role> = server.clients.iter().map(|client| client.role).collect();
        assert_eq!(
            roles,
            [Role::Player, Role::Controller],
            "admission derived both roles from the deployment policy"
        );
        let _ = drain_socket(&mut player);
        let _ = drain_socket(&mut owner);

        player
            .write_all(&build(command::SUBSCRIBE, 10, |writer| {
                writer.u32(subscription::MASK_ALL);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut player);

        owner.write_all(&create_request(20, false)).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let foreign = created_sink_input(&drain_socket(&mut owner)).expect("owner's stream");
        assert_eq!(
            subscription_events(&drain_socket(&mut player)),
            Vec::new(),
            "a player is not told another connection created a stream"
        );

        let half = crate::mixer::VOLUME_NORM / 2;
        let mut probes = build(command::GET_SINK_INPUT_INFO, 30, |writer| {
            writer.u32(foreign);
        });
        probes.extend(build(command::SET_SINK_INPUT_VOLUME, 31, |writer| {
            writer.u32(foreign).cvolume(&[half, half]);
        }));
        probes.extend(build(command::SET_SINK_INPUT_MUTE, 32, |writer| {
            writer.u32(foreign).boolean(true);
        }));
        player.write_all(&probes).unwrap();
        // Each routed probe holds the ones behind it to the next pass.
        for _ in 0..4 {
            server.pass().unwrap();
        }
        let answers = drain_socket(&mut player);
        for probe in [30, 31, 32] {
            assert_eq!(
                error_code(&answers, probe),
                Some(crate::proto::error::NOENTITY),
                "probe {probe} sees another connection's stream as absent"
            );
        }
        assert_eq!(subscription_events(&answers), Vec::new());
        // The same probes against an index nobody holds: the answers must be
        // the same bytes, or the difference enumerates live streams.
        let absent = foreign.wrapping_add(1000);
        let mut probes = build(command::GET_SINK_INPUT_INFO, 30, |writer| {
            writer.u32(absent);
        });
        probes.extend(build(command::SET_SINK_INPUT_VOLUME, 31, |writer| {
            writer.u32(absent).cvolume(&[half, half]);
        }));
        probes.extend(build(command::SET_SINK_INPUT_MUTE, 32, |writer| {
            writer.u32(absent).boolean(true);
        }));
        player.write_all(&probes).unwrap();
        for _ in 0..4 {
            server.pass().unwrap();
        }
        assert_eq!(drain_socket(&mut player), answers);

        owner
            .write_all(&build(command::GET_SINK_INPUT_INFO, 40, |writer| {
                writer.u32(foreign);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let state = sink_input_state(&drain_socket(&mut owner), 40).unwrap();
        assert_eq!(
            state.2,
            vec![crate::mixer::VOLUME_NORM, crate::mixer::VOLUME_NORM]
        );
        assert!(!state.3, "the owner's stream was not muted");

        player.write_all(&create_request(50, false)).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let own = created_sink_input(&drain_socket(&mut player)).expect("player's stream");
        player
            .write_all(&build(command::SET_SINK_INPUT_MUTE, 51, |writer| {
                writer.u32(own).boolean(true);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let mine = drain_socket(&mut player);
        assert_eq!(error_code(&mine, 51), None, "its own stream obeys it");
        assert!(subscription_events(&mine).contains(&(
            subscription::EVENT_SINK_INPUT | subscription::EVENT_CHANGE,
            own
        )));

        owner
            .write_all(&build(command::SET_SINK_INPUT_MUTE, 60, |writer| {
                writer.u32(own).boolean(false);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        assert_eq!(
            error_code(&drain_socket(&mut owner), 60),
            None,
            "a controller still reaches the player's stream"
        );
        // It reaches it as the application's level, a gain of the human's
        // that the player neither sees nor hears about: the player's own mute
        // stands, and nothing changed in its view.
        assert_eq!(
            subscription_events(&drain_socket(&mut player)),
            Vec::new(),
            "the player is not told about the human's level"
        );
        assert_eq!(
            server
                .clients
                .iter()
                .find(|client| client.role == Role::Player)
                .map(|client| client.session.app_level()),
            Some((crate::mixer::VOLUME_NORM, false))
        );

        drop(owner);
        for _ in 0..3 {
            server.pass().unwrap();
        }
        assert!(
            !subscription_events(&drain_socket(&mut player))
                .iter()
                .any(|(_, index)| *index == foreign),
            "nor is it told the stream went away"
        );
        server.shutdown();
    }

    /// Two application connections are each other's strangers, not only a
    /// player and a controller.
    #[test]
    fn two_players_do_not_see_each_other() {
        let (mut server, _path) = server("player-pair");
        server.policy = browser_policy(own_uid());
        let mut watcher = admit_as(&mut server, BROWSER_UID, 7);
        let mut other = admit_as(&mut server, BROWSER_UID, 8);
        watcher.write_all(&auth_packet()).unwrap();
        other.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        assert!(server
            .clients
            .iter()
            .all(|client| client.role == Role::Player));
        let _ = drain_socket(&mut watcher);
        let _ = drain_socket(&mut other);
        watcher
            .write_all(&build(command::SUBSCRIBE, 10, |writer| {
                writer.u32(subscription::MASK_ALL);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut watcher);

        other.write_all(&create_request(20, false)).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let index = created_sink_input(&drain_socket(&mut other)).expect("other's stream");
        watcher
            .write_all(&build(command::SET_SINK_INPUT_MUTE, 30, |writer| {
                writer.u32(index).boolean(true);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let seen = drain_socket(&mut watcher);
        assert_eq!(error_code(&seen, 30), Some(crate::proto::error::NOENTITY));
        assert_eq!(subscription_events(&seen), Vec::new());
        server.shutdown();
    }

    /// The role is decided once, at accept, from the policy then in force: a
    /// later policy change neither promotes nor demotes a live connection.
    #[test]
    fn a_connections_role_is_fixed_at_accept() {
        let (mut server, path) = server("role-at-accept");
        let mut control = UnixStream::connect(&path).unwrap();
        let mut playback = UnixStream::connect(&path).unwrap();
        control.write_all(&auth_packet()).unwrap();
        playback.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut control);
        let _ = drain_socket(&mut playback);
        playback.write_all(&create_request(20, false)).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let index = created_sink_input(&drain_socket(&mut playback)).expect("a stream");

        // A policy that would refuse both connections now. A router that
        // re-derived the role per request would refuse the controller too.
        server.policy = Policy {
            allowed_uids: Vec::new(),
            applications: None,
            output_uid: None,
        };
        let _late = UnixStream::connect(&path).unwrap();
        server.pass().unwrap();
        assert_eq!(
            server.client_count(),
            2,
            "the new policy refuses a newcomer"
        );
        control
            .write_all(&build(command::SET_SINK_INPUT_MUTE, 30, |writer| {
                writer.u32(index).boolean(true);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let reply = drain_socket(&mut control);
        assert_eq!(first_command(&reply), Some(command::REPLY));
        assert_eq!(
            error_code(&reply, 30),
            None,
            "the admitted controller still reaches another connection's stream"
        );
        server.shutdown();
    }

    /// A browser account that collides with a controller uid stays a player:
    /// sharing an account never promotes an application.
    #[test]
    fn a_browser_account_on_a_controller_uid_is_a_player() {
        let policy = browser_policy(BROWSER_UID);
        assert_eq!(policy.permitted(), [BROWSER_UID, SEAT_UID], "listed once");
        let role = |uid| {
            policy.role(&sys::Peer {
                pid: 1,
                uid,
                gid: uid,
            })
        };
        assert_eq!(role(BROWSER_UID), Some(Role::Player));
        assert_eq!(role(SEAT_UID), Some(Role::Controller));
    }

    /// Sink-input identity is daemon-global, not merely a unique number in a
    /// create reply. A separate control connection can observe, inspect, and
    /// change another client's stream, then observes its removal.
    #[test]
    fn a_control_client_routes_sink_input_operations_across_connections() {
        let (mut server, path) = server("global-control");
        let mut control = UnixStream::connect(&path).unwrap();
        let mut playback = UnixStream::connect(&path).unwrap();
        control.write_all(&auth_packet()).unwrap();
        playback.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut control);
        let _ = drain_socket(&mut playback);

        control
            .write_all(&build(command::SUBSCRIBE, 10, |writer| {
                writer.u32(subscription::MASK_SINK_INPUT);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut control);

        playback.write_all(&create_request(20, false)).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let created = drain_socket(&mut playback);
        let index = created_sink_input(&created).expect("create reply has a sink-input id");
        let new_events = subscription_events(&drain_socket(&mut control));
        assert!(new_events.contains(&(
            subscription::EVENT_SINK_INPUT | subscription::EVENT_NEW,
            index,
        )));

        control
            .write_all(&build(command::GET_SINK_INPUT_INFO, 30, |writer| {
                writer.u32(index);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let state = sink_input_state(&drain_socket(&mut control), 30).unwrap();
        assert_eq!(state.0, index);
        assert_eq!(
            state.1,
            server.clients.get(1).unwrap().session.client_index(),
            "the reply identifies the playback connection, not the requester"
        );

        let half = crate::mixer::VOLUME_NORM / 2;
        let mut changes = build(command::SET_SINK_INPUT_VOLUME, 31, |writer| {
            writer.u32(index).cvolume(&[half, half]);
        });
        changes.extend(build(command::SET_SINK_INPUT_MUTE, 32, |writer| {
            writer.u32(index).boolean(true);
        }));
        control.write_all(&changes).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let changed = drain_socket(&mut control);
        assert_eq!(
            subscription_events(&changed)
                .iter()
                .filter(|(event, event_index)| {
                    *event == (subscription::EVENT_SINK_INPUT | subscription::EVENT_CHANGE)
                        && *event_index == index
                })
                .count(),
            2,
            "both remote mutations are broadcast"
        );

        control
            .write_all(&build(command::GET_SINK_INPUT_INFO, 33, |writer| {
                writer.u32(index);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let state = sink_input_state(&drain_socket(&mut control), 33).unwrap();
        assert_eq!(state.2, vec![half, half]);
        assert!(state.3, "the remote mute reached the owning stream");

        drop(playback);
        for _ in 0..3 {
            server.pass().unwrap();
        }
        let removed = subscription_events(&drain_socket(&mut control));
        assert!(removed.contains(&(
            subscription::EVENT_SINK_INPUT | subscription::EVENT_REMOVE,
            index,
        )));
        server.shutdown();
    }

    /// Creating a stream is control traffic, not a reason to start the PCM.
    /// Initial cork state also has to reach the mixer even if a hostile client
    /// sends data without waiting for a byte grant.
    #[test]
    fn empty_and_initially_corked_streams_do_not_start_the_pcm() {
        let path = socket_path("idle-streams");
        let _ = std::fs::remove_file(&path);
        let uid = own_uid();
        let mut server = Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &path,
            MemorySink::fixed(),
            Policy::for_uid(uid),
        )
        .unwrap();
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut client);

        client.write_all(&create_request(1, false)).unwrap();
        client.write_all(&create_request(2, true)).unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut client);
        let pcm = vec![1u8; 4 * 32];
        let mut data = wire::Descriptor::encode(pcm.len() as u32, 1, 0, 0).to_vec();
        data.extend_from_slice(&pcm);
        client.write_all(&data).unwrap();
        server.pass().unwrap();

        assert_eq!(server.stream_count(), 2);
        assert_eq!(server.sink.frames_written(), 0);
        assert!(!server.sink.is_running());
        server.shutdown();
    }

    /// A client that never reads is hung up on rather than held forever.
    ///
    /// Nothing bounded the outgoing buffer: a jailed application could ask
    /// small questions and never read the answers until the daemon every other
    /// client depends on ran out of memory.
    #[test]
    fn a_client_that_never_reads_is_dropped_once_it_is_owed_too_much() {
        let (mut server, path) = server("neverreads");
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        assert_eq!(server.client_count(), 1);

        // Ask, and never read the answers. The socket buffer absorbs some; the
        // daemon holds the rest, and that is what has to be bounded.
        let mut question = Vec::new();
        for tag_number in 0..2000u32 {
            question.extend_from_slice(&build(command::GET_SINK_INFO_LIST, tag_number, |_| {}));
        }
        let _ = client.set_nonblocking(true);
        // Written with a cursor, and restarted only at a block boundary: a
        // half-written packet would be a framing error, and the daemon would
        // hang up for THAT rather than for the backlog this test is about.
        let mut sent = 0usize;
        let mut dropped = false;
        for _ in 0..400 {
            if sent >= question.len() {
                sent = 0;
            }
            if let Ok(written) = client.write(question.get(sent..).unwrap_or(&[])) {
                sent = sent.saturating_add(written);
            }
            server.pass().unwrap();
            if server.client_count() == 0 {
                dropped = true;
                break;
            }
            assert!(
                server.owed_to_clients() <= MAX_PENDING,
                "the daemon is holding {} bytes for one client",
                server.owed_to_clients()
            );
        }
        assert!(
            dropped,
            "it was never dropped, and the buffer grew unbounded"
        );
        server.shutdown();
    }

    /// Prefix compaction is bounded in memory and amortized across one whole
    /// consumed window rather than copying the owed tail after every byte.
    #[test]
    fn a_slowly_drained_client_amortizes_prefix_compaction() {
        let (stream, _peer) = UnixStream::pair().unwrap();
        let mut session = Session::new(Spec::fixed(), 0);
        let mut mixer = Mixer::new(Spec::fixed());
        session.feed(&auth_packet(), &mut mixer).unwrap();
        let _ = session.take_output();
        let mut client = Client {
            stream,
            session,
            peer: sys::Peer {
                pid: 1,
                uid: 1000,
                gid: 1000,
            },
            role: Role::Controller,
            pending: vec![0; MAX_PENDING_STORAGE - 1],
            pending_at: MAX_PENDING,
            since: Instant::now(),
            partial_since: None,
            ready_input: false,
        };

        client
            .session
            .feed(&build(command::GET_SERVER_INFO, 0, |_| {}), &mut mixer)
            .unwrap();
        client.collect();
        assert_eq!(client.pending_at, 0, "the full window compacted once");
        assert!(client.pending.len() <= MAX_PENDING_STORAGE);

        for tag_value in 1..16 {
            client.pending_at = client.pending_at.saturating_add(1);
            client
                .session
                .feed(
                    &build(command::GET_SERVER_INFO, tag_value, |_| {}),
                    &mut mixer,
                )
                .unwrap();
            client.collect();
            assert_eq!(client.pending_at, tag_value as usize);
            assert!(client.pending.len() <= MAX_PENDING_STORAGE);
        }
    }

    /// A peer that connects and says nothing does not hold a slot forever.
    #[test]
    fn an_unauthenticated_peer_is_dropped_after_the_deadline() {
        let (mut server, path) = server("silentpeer");
        let _quiet = UnixStream::connect(&path).unwrap();
        server.pass().unwrap();
        assert_eq!(server.client_count(), 1);
        // Reached by moving the client's arrival back rather than by waiting
        // ten seconds for it.
        server.age_clients_for_test(AUTH_DEADLINE + Duration::from_secs(1));
        server.pass().unwrap();
        assert_eq!(server.client_count(), 0, "it never authenticated");
        server.shutdown();
    }

    /// A framed body cannot reserve a decoder buffer and admission slot
    /// forever merely by stopping after its descriptor.
    #[test]
    fn an_abandoned_frame_is_dropped_after_its_own_deadline() {
        let (mut server, path) = server("partial-frame");
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut client);

        client
            .write_all(&wire::Descriptor::encode(1024, 0, 0, 0))
            .unwrap();
        server.pass().unwrap();
        assert!(
            server
                .clients
                .first()
                .unwrap()
                .session
                .has_incomplete_input(),
            "the incomplete descriptor is retained"
        );
        assert!(
            server.clients.first().unwrap().partial_since.is_some(),
            "reading the partial frame did not arm its deadline"
        );
        server.clients.first_mut().unwrap().partial_since =
            Instant::now().checked_sub(FRAME_DEADLINE + Duration::from_secs(1));
        server.pass().unwrap();
        assert_eq!(server.client_count(), 0);
        server.shutdown();
    }

    /// AF_UNIX reports readable data and HUP together after a peer closes.
    /// Reading the queued bytes first lets the state machine and device observe
    /// the final write; disconnect may still discard its unplayed tail.
    #[test]
    fn a_final_write_is_processed_before_peer_hangup() {
        let (mut server, path) = server("write-then-close");
        let mut client = UnixStream::connect(&path).unwrap();
        let mut conversation = auth_packet();
        conversation.extend(create_request(1, false));
        let pcm = vec![7u8; 9600 * 4];
        conversation.extend(wire::Descriptor::encode(pcm.len() as u32, 0, 0, 0));
        conversation.extend(pcm);
        client.write_all(&conversation).unwrap();
        drop(client);

        for _ in 0..4 {
            server.pass().unwrap();
        }
        assert!(
            server.sink.frames_written() > 0,
            "queued audio was discarded when POLLIN arrived with POLLHUP"
        );
        server.shutdown();
    }

    /// A client that sends a malformed packet is hung up on, and the other
    /// client keeps playing. One bad parser input must not be a service outage.
    #[test]
    fn a_protocol_error_drops_one_client_and_not_the_other() {
        let (mut server, path) = server("badpacket");
        let mut good = UnixStream::connect(&path).unwrap();
        let mut bad = UnixStream::connect(&path).unwrap();
        good.write_all(&auth_packet()).unwrap();
        bad.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        assert_eq!(server.client_count(), 2);

        // GET_SERVER_INFO with an argument it does not take.
        bad.write_all(&build(command::GET_SERVER_INFO, 3, |writer| {
            writer.u32(1);
        }))
        .unwrap();
        for _ in 0..3 {
            server.pass().unwrap();
        }
        assert_eq!(server.client_count(), 1, "the bad client is gone");
        assert_eq!(server.disconnected, 1);

        // The survivor is still answered.
        good.write_all(&build(command::GET_SINK_INFO_LIST, 4, |_| {}))
            .unwrap();
        server.pass().unwrap();
        assert_eq!(
            first_command(&drain_socket(&mut good)),
            Some(command::REPLY)
        );
        server.shutdown();
    }

    /// A client that never reads is not allowed to stall the daemon.
    ///
    /// The daemon holds its unwritten bytes and keeps serving everyone else,
    /// because a blocking write to one socket would stop the audio for every
    /// other client on the machine.
    #[test]
    fn a_client_that_never_reads_does_not_stall_the_daemon() {
        let (mut server, path) = server("silent");
        let mut silent = UnixStream::connect(&path).unwrap();
        let mut talker = UnixStream::connect(&path).unwrap();
        silent.write_all(&auth_packet()).unwrap();
        talker.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();

        // Ask for a lot and never read any of it.
        for tag_value in 0..200u32 {
            let _ = silent.write_all(&build(command::GET_SINK_INFO_LIST, tag_value, |_| {}));
        }
        for _ in 0..20 {
            server.pass().unwrap();
        }
        // The talker is still served.
        talker
            .write_all(&build(command::GET_SERVER_INFO, 1, |_| {}))
            .unwrap();
        server.pass().unwrap();
        assert_eq!(
            first_command(&drain_socket(&mut talker)),
            Some(command::REPLY),
            "a client that never reads stalled the daemon"
        );
        server.shutdown();
    }

    #[test]
    fn deployment_audio_admits_only_the_assigned_browser_and_fails_closed() {
        const LEDGER: &str = "td-accounts-v1\napplication\tfirefox\t65536\napplication\tmail\t65537\napplication\tnews\t65538\n";
        let installed = || {
            crate::app_policy::Policy::from_tables(
                "td-bus-applications-v2\t1000\nfirefox\tservice\torg.mozilla.firefox\nmail\tservice\t\nnews\tservice\t\n",
                LEDGER,
            )
            .map_err(io::Error::other)
        };
        let policy = Policy::deployment_policy(994, Ok(()), installed).unwrap();
        assert_eq!(policy.permitted(), [994, 1000, 65536]);
        let role = |uid| {
            policy.role(&sys::Peer {
                pid: 1,
                uid,
                gid: uid,
            })
        };
        assert_eq!(role(994), Some(Role::Controller), "the daemon's own uid");
        assert_eq!(role(1000), Some(Role::Controller), "the seat user");
        assert_eq!(role(65536), Some(Role::Player), "the browser account");
        assert_eq!(role(65537), None, "an application without audio");
        assert_eq!(role(993), None, "the compositor, unless the unit names it");
        for uid in [994, 1000, 65536] {
            assert!(admits(
                &policy,
                &sys::Peer {
                    pid: 1,
                    uid,
                    gid: uid
                }
            ));
        }
        for uid in [0, 991, 993, 1001, 65537, 65538, 65539] {
            assert!(!admits(
                &policy,
                &sys::Peer {
                    pid: 1,
                    uid,
                    gid: uid
                }
            ));
        }
        let fallback = Policy::deployment_policy(994, Err(io::ErrorKind::NotFound.into()), || {
            panic!("missing deployment must not call loader")
        })
        .unwrap();
        assert_eq!(fallback.allowed_uids, [994, 1000]);
        assert!(Policy::deployment_policy(
            994,
            Err(io::ErrorKind::PermissionDenied.into()),
            installed
        )
        .is_err());
        assert!(
            Policy::deployment_policy(994, Ok(()), || Err(io::Error::other("invalid policy")))
                .is_err()
        );
        let no_browser = Policy::deployment_policy(994, Ok(()), || {
            crate::app_policy::Policy::from_tables(
                "td-bus-applications-v2\t1000\nmail\tservice\t\n",
                LEDGER,
            )
            .map_err(io::Error::other)
        })
        .unwrap();
        assert_eq!(no_browser.permitted(), [994, 1000]);
        assert!(!admits(
            &no_browser,
            &sys::Peer {
                pid: 1,
                uid: 65536,
                gid: 65536
            }
        ));
        // A declared browser without a ledger account is admitted nowhere.
        let unallocated = Policy::deployment_policy(994, Ok(()), || {
            crate::app_policy::Policy::from_tables(
                "td-bus-applications-v2\t1000\nfirefox\tservice\torg.mozilla.firefox\n",
                "td-accounts-v1\napplication\tmail\t65537\n",
            )
            .map_err(io::Error::other)
        })
        .unwrap();
        assert_eq!(unallocated.permitted(), [994, 1000]);
    }

    /// The policy accepts the daemon's own uid and the seat user, and nothing
    /// else — including uid 0, which is the one a mistake would most likely
    /// let through.
    #[test]
    fn the_policy_admits_exactly_two_uids() {
        let policy = Policy::for_uid(994);
        let peer = |uid| sys::Peer {
            pid: 1,
            uid,
            gid: uid,
        };
        assert!(admits(&policy, &peer(994)), "the daemon's own uid");
        assert!(admits(&policy, &peer(SEAT_UID)), "the seat user");
        assert!(!admits(&policy, &peer(0)), "root is not on the list");
        assert!(!admits(&policy, &peer(1001)), "another user");
        assert!(!admits(&policy, &peer(65534)), "nobody");
        assert_eq!(policy.allowed_uids.len(), 2);
        // And a refusal says why, with the uid in it.
        let refusal = policy.refusal(&peer(1001), policy.browser()).to_string();
        assert!(refusal.contains("1001"), "{refusal}");
        assert!(refusal.contains("not one of"), "{refusal}");
        // A daemon that happens to run AS the seat user does not list it twice.
        let same = Policy::for_uid(SEAT_UID);
        assert_eq!(same.allowed_uids, vec![SEAT_UID]);
    }

    /// The credentials come from the kernel, and they are this process's own
    /// over a socket it connected to itself. A daemon that read them wrong
    /// would refuse everyone or admit everyone.
    #[test]
    fn peer_credentials_are_the_kernels_answer_not_the_clients() {
        let (mut server, path) = server("cred");
        let client = UnixStream::connect(&path).unwrap();
        server.pass().unwrap();
        assert_eq!(server.client_count(), 1);
        let peer = server.clients.first().map(|client| client.peer).unwrap();
        assert_eq!(peer.uid, own_uid(), "the connecting process's real uid");
        assert_eq!(peer.pid, std::process::id() as i32, "and its real pid");
        assert!(peer.pid > 0);
        drop(client);
        server.shutdown();
    }

    /// One kernel-authenticated process cannot reserve the whole daemon table.
    #[test]
    fn one_pid_has_its_own_client_limit() {
        let (mut server, path) = server("per-pid-bound");
        let mut held = Vec::new();
        for _ in 0..MAX_CLIENTS_PER_PID + 4 {
            match UnixStream::connect(&path) {
                Ok(mut stream) => {
                    stream.write_all(&auth_packet()).unwrap();
                    held.push(stream);
                }
                Err(_) => break,
            }
        }
        for _ in 0..4 {
            server.pass().unwrap();
        }
        assert_eq!(server.client_count(), MAX_CLIENTS_PER_PID);
        assert!(
            server
                .clients
                .iter()
                .all(|client| client.session.version().is_some()),
            "the admitted contexts reached authenticated idle state"
        );
        assert!(server.refused >= 4, "the surplus was refused, not queued");
        server.shutdown();
    }

    /// The global ceiling still bounds descriptors, while one genuinely idle
    /// context is evictable per pass so a full table cannot exclude newcomers
    /// or churn the whole table in one listener wake.
    #[test]
    fn the_full_client_table_admits_a_newcomer_by_evicting_idle() {
        let (mut server, path) = server("global-bound");
        let mut held = Vec::new();
        for batch in 0..(MAX_CLIENTS / MAX_CLIENTS_PER_PID) {
            let before = server.client_count();
            for _ in 0..MAX_CLIENTS_PER_PID {
                let mut stream = UnixStream::connect(&path).unwrap();
                stream.write_all(&auth_packet()).unwrap();
                held.push(stream);
            }
            server.pass().unwrap();
            for client in server.clients.iter_mut().skip(before) {
                client.peer.pid = 10_000 + batch as i32;
            }
            server.pass().unwrap();
        }
        assert_eq!(server.client_count(), MAX_CLIENTS);
        assert!(
            server
                .clients
                .iter()
                .all(|client| client.session.version().is_some()),
            "the full table consists of authenticated idle contexts"
        );
        let existing = server.clients.first().unwrap().session.client_index();
        held.first_mut()
            .unwrap()
            .write_all(&build(command::GET_SINK_INPUT_INFO, 1, |writer| {
                writer.u32(tag::INVALID_INDEX - 1);
            }))
            .unwrap();
        let disconnected = server.disconnected;
        let mut newcomer = UnixStream::connect(&path).unwrap();
        newcomer.write_all(&auth_packet()).unwrap();
        let mut surplus = UnixStream::connect(&path).unwrap();
        surplus.write_all(&auth_packet()).unwrap();
        held.push(newcomer);
        held.push(surplus);
        let refused = server.refused;
        server.pass().unwrap();
        server.pass().unwrap();
        assert_eq!(server.client_count(), MAX_CLIENTS);
        assert_eq!(server.disconnected, disconnected + 1);
        assert_eq!(
            server.refused,
            refused + 1,
            "one listener wake replaces no more than one old idle context"
        );
        assert!(
            server
                .clients
                .iter()
                .any(|client| client.session.client_index() == existing),
            "the readable client's unrouted request was mistaken for idleness"
        );
        server.shutdown();
    }

    /// A streamless subscriber is a live control connection, not an idle
    /// decoder slot that admission pressure may silently discard.
    #[test]
    fn a_subscribed_control_connection_is_not_idle_eviction_fodder() {
        let (mut server, path) = server("subscribed-global-bound");
        let mut held = Vec::new();
        for batch in 0..(MAX_CLIENTS / MAX_CLIENTS_PER_PID) {
            let before = server.client_count();
            for _ in 0..MAX_CLIENTS_PER_PID {
                let mut stream = UnixStream::connect(&path).unwrap();
                stream.write_all(&auth_packet()).unwrap();
                held.push(stream);
            }
            server.pass().unwrap();
            for client in server.clients.iter_mut().skip(before) {
                client.peer.pid = 20_000 + batch as i32;
            }
            server.pass().unwrap();
        }
        let protected = server.clients.first().unwrap().session.client_index();
        held.first_mut()
            .unwrap()
            .write_all(&build(command::SUBSCRIBE, 40, |writer| {
                writer.u32(subscription::MASK_SINK_INPUT);
            }))
            .unwrap();
        server.pass().unwrap();
        server.pass().unwrap();
        let _ = drain_socket(held.first_mut().unwrap());

        let mut newcomer = UnixStream::connect(&path).unwrap();
        newcomer.write_all(&auth_packet()).unwrap();
        held.push(newcomer);
        server.pass().unwrap();
        server.pass().unwrap();
        assert!(
            server
                .clients
                .iter()
                .any(|client| client.session.client_index() == protected),
            "the streamless subscriber was treated as disposable idleness"
        );
        assert_eq!(server.client_count(), MAX_CLIENTS);
        server.shutdown();
    }

    /// Client indexes stop before Pulse's reserved INVALID value rather than
    /// reusing an identity after counter exhaustion.
    #[test]
    fn client_indexes_exhaust_before_the_reserved_value() {
        let (mut server, path) = server("client-index-wrap");
        server.next_client_index = u64::from(u32::MAX - 1);
        let first = UnixStream::connect(&path).unwrap();
        server.pass().unwrap();
        assert_eq!(
            server.clients.first().unwrap().session.client_index(),
            u32::MAX - 1
        );

        let second = UnixStream::connect(&path).unwrap();
        server.pass().unwrap();
        assert_eq!(server.client_count(), 1);
        assert_eq!(server.refused, 1, "the exhausted admission was refused");
        drop(first);
        drop(second);
        server.shutdown();
    }

    /// Refused reconnects remain observable, but only the daemon-global first
    /// few are written to stderr. A per-connection budget would reset on each
    /// attempt and let an untrusted local uid block the audio thread on logs.
    #[test]
    fn reconnect_floods_share_one_diagnostic_budget() {
        let path = socket_path("diagnostic-budget");
        let _ = std::fs::remove_file(&path);
        let mut server = Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &path,
            MemorySink::fixed(),
            Policy {
                allowed_uids: Vec::new(),
                applications: None,
                output_uid: None,
            },
        )
        .unwrap();
        let attempts = MAX_DAEMON_DIAGNOSTICS + 8;
        for _ in 0..attempts {
            let connection = UnixStream::connect(&path).unwrap();
            server.pass().unwrap();
            drop(connection);
        }
        assert_eq!(server.refused, attempts as u32);
        assert_eq!(server.diagnostics.len(), MAX_DAEMON_DIAGNOSTICS);
        server.shutdown();
    }

    #[test]
    fn diagnostic_formatting_spends_only_the_daemons_allowance() {
        let mut lines = Vec::new();
        diagnostic(
            &crate::allocation::Alloc::new(1),
            &mut lines,
            format_args!("first"),
        );
        assert!(lines.is_empty());
        diagnostic(
            &crate::allocation::Alloc::new(1),
            &mut lines,
            format_args!("second"),
        );
        assert_eq!(lines, ["second"]);
    }

    /// Losing the device tells every client its streams are gone rather than
    /// letting the connection go quiet.
    #[test]
    fn losing_the_device_tells_the_clients() {
        let (mut server, path) = server("unplug");
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        server.pass().unwrap();
        let _ = drain_socket(&mut client);
        server.sink.unplug();
        let stopped = server.run(Some(4)).unwrap();
        assert_eq!(stopped, Stopped::DeviceGone);
        assert_eq!(server.client_count(), 0);
        server.shutdown();
    }

    /// The run limit is what makes this loop testable and what stops a wedged
    /// device from spinning forever.
    #[test]
    fn the_run_limit_ends_the_loop() {
        let (mut server, path) = server("limit");
        assert_eq!(server.run(Some(3)).unwrap(), Stopped::Finished);
        assert!(path.exists());
        server.shutdown();
    }

    /// The test opener: card 7 refuses as a node still being handed to
    /// audio would, card 8 offers a smaller ring than the daemon drives,
    /// card 9 the ring at another rate, card 10 a device that is gone as it
    /// opens, card 11 a device that counts its opens for the one test that
    /// uses it, and any other opens the production geometry, stopped, as a
    /// fresh PCM is.
    static CARD_11_OPENS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    pub(crate) fn memory_output(playback: &crate::device::Playback) -> io::Result<MemorySink> {
        match playback.card {
            7 => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            8 => Ok(MemorySink::new(Spec::fixed(), 4_096, 1_024)),
            11 => {
                CARD_11_OPENS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(MemorySink::new(Spec::fixed(), 8_192, 1_024))
            }
            10 => {
                let mut gone = MemorySink::new(Spec::fixed(), 8_192, 1_024);
                gone.unplug();
                Ok(gone)
            }
            9 => Ok(MemorySink::new(
                Spec {
                    rate: 44_100,
                    ..Spec::fixed()
                },
                8_192,
                1_024,
            )),
            _ => Ok(MemorySink::new(Spec::fixed(), 8_192, 1_024)),
        }
    }

    /// Offer `outputs` from a daemon already bound, as `with_outputs` does,
    /// opening them with `memory_output`.
    pub(crate) fn offer_outputs(server: &mut Server<MemorySink>, outputs: &[(u32, &str, &str)]) {
        server.offer(output_set(outputs), memory_output);
    }

    fn output_set(outputs: &[(u32, &str, &str)]) -> OutputSet {
        let found = outputs
            .iter()
            .map(|(card, name, description)| crate::device::Output {
                playback: crate::device::Playback {
                    card: *card,
                    device: 0,
                    id: (*description).to_owned(),
                    name: (*description).to_owned(),
                    subdevices: 1,
                },
                key: format!("C{card}:0"),
                name: (*name).to_owned(),
            })
            .collect();
        OutputSet::discovered(&crate::UNLIMITED, found, 0).unwrap()
    }

    fn idle_server(dir: &td_fs::TempDir, card: u32) -> Server<MemorySink> {
        Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &dir.path().join("socket"),
            MemorySink::new(Spec::fixed(), 8_192, 1_024),
            Policy::for_uid(own_uid()),
        )
        .unwrap()
        .with_outputs(
            output_set(&[(card, "analog", "ALC257 Analog"), (6, "display", "HDMI 0")]),
            memory_output,
        )
        .with_idle_release(true)
    }

    #[test]
    fn idle_pcm_waits_for_quiet_and_reopens_before_playback() {
        let dir = td_fs::TempDir::new("audio-idle").unwrap();
        let mut server = idle_server(&dir, 2);
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        assert!(!server.idle_playback(start).unwrap());
        assert!(!server.idle_playback(at(4)).unwrap());
        let id = server.mixer.open(4096).unwrap();
        assert!(!server.idle_playback(at(5)).unwrap());
        server.mixer.remove(id);
        assert!(!server.idle_playback(at(10)).unwrap());
        assert!(server.idle_playback(at(15)).unwrap());
        assert_eq!(server.sink.wait(0).unwrap(), crate::sink::Wait::Gone);
        assert!(!server.drive_device().unwrap());
        server.mixer.set_master_mute(true);
        let id = server.mixer.open(4096).unwrap();
        server.mixer.write(id, &[17; 4096]).unwrap();
        assert!(!server.drive_device().unwrap());
        assert_eq!(server.sink.followed(), &[true]);
        assert_eq!(server.sink.frames_written(), 1024);
        server.mixer.remove(id);
        assert!(!server.idle_playback(at(20)).unwrap());
        assert!(!server.idle_playback(at(30)).unwrap());
        server.shutdown();
    }

    #[test]
    fn idle_reopen_retries_once_with_queued_audio() {
        let dir = td_fs::TempDir::new("audio-idle-retry").unwrap();
        let mut server = idle_server(&dir, 2);
        let now = Instant::now();
        assert!(!server.idle_playback(now).unwrap());
        assert!(server.idle_playback(now + Duration::from_secs(5)).unwrap());
        let id = server.mixer.open(4096).unwrap();
        server.mixer.write(id, &[17; 4096]).unwrap();
        server.open = Some(|_| Err(io::ErrorKind::PermissionDenied.into()));
        let first = now + Duration::from_secs(6);
        assert!(server.idle_playback(first).unwrap());
        server.open = Some(memory_output);
        assert!(!server.observe_device().unwrap());
        assert!(server.idle_playback(first).unwrap());
        assert!(!server.idle_playback(first + SWITCH_SETTLE).unwrap());
        assert!(!server.drive_device().unwrap());
        assert_eq!(server.sink.frames_written(), 1024);
        assert_eq!(server.mixer.outputs().active_position(), 0);
        server.shutdown();
    }

    #[test]
    fn closing_the_last_stream_cancels_its_reopen_retry() {
        let dir = td_fs::TempDir::new("audio-idle-cancel").unwrap();
        let mut server = idle_server(&dir, 7);
        let at = Instant::now();
        assert!(!server.idle_playback(at).unwrap());
        assert!(server.idle_playback(at + Duration::from_secs(5)).unwrap());
        let id = server.mixer.open(4096).unwrap();
        let first = at + Duration::from_secs(6);
        assert!(server.idle_playback(first).unwrap());
        server.mixer.remove(id);
        assert!(server.idle_playback(first).unwrap());
        let _next = server.mixer.open(4096).unwrap();
        assert!(server.idle_playback(first + SWITCH_SETTLE).unwrap());
        assert_eq!(
            server.idle_playback(first + SWITCH_SETTLE * 2),
            Err(error::ACCESS)
        );
        server.shutdown();
    }

    #[test]
    fn idle_release_waits_for_recording_and_allows_shutdown() {
        let dir = td_fs::TempDir::new("audio-idle-record").unwrap();
        let mut server = idle_server(&dir, 2);
        let start = Instant::now();
        let (cancel, _peer) = UnixStream::pair().unwrap();
        server.recorder = Some((cancel, std::thread::spawn(|| {})));
        assert!(!server.idle_playback(start).unwrap());
        server.recorder.take().unwrap().1.join().unwrap();
        assert!(!server
            .idle_playback(start + Duration::from_secs(6))
            .unwrap());
        assert!(server
            .idle_playback(start + Duration::from_secs(12))
            .unwrap());
        server.shutdown();
    }

    #[test]
    fn failed_idle_reopen_uses_normal_fallback_and_leaves_hdmi_open() {
        let dir = td_fs::TempDir::new("audio-idle-fallback").unwrap();
        let mut server = idle_server(&dir, 8);
        let start = Instant::now();
        assert!(!server.idle_playback(start).unwrap());
        assert!(server
            .idle_playback(start + Duration::from_secs(6))
            .unwrap());
        let id = server.mixer.open(4096).unwrap();
        // Card 8 reopens with the wrong buffer geometry.
        assert!(server.idle_playback(start).unwrap());
        server.idle_pcm = IdlePcm::Released {
            failed_at: Some(Instant::now() - SWITCH_SETTLE),
        };
        assert!(server.drive_device().unwrap());
        assert!(server.fall_back());
        assert!(matches!(server.idle_pcm, IdlePcm::Open));
        assert_eq!(server.mixer.outputs().active_position(), 1);
        server.mixer.remove(id);
        assert!(!server.idle_playback(start).unwrap());
        assert!(!server
            .idle_playback(start + Duration::from_secs(6))
            .unwrap());
        server.shutdown();
    }

    /// A daemon offering `outputs`, `(card, sink name, description)`, the
    /// first of which is the device `server` bound.
    fn server_with_outputs(
        name: &str,
        outputs: &[(u32, &str, &str)],
    ) -> (Server<MemorySink>, PathBuf) {
        let (server, path) = server(name);
        let set = output_set(outputs);
        (server.with_outputs(set, memory_output), path)
    }

    /// Each sink in a sink-info reply: index, name, description, level,
    /// mute and state, after which the reply must be exhausted.
    fn sinks_in(reply: &[u8], count: usize) -> Vec<(u32, String, String, u32, bool, u32)> {
        let mut reader = tag::Reader::new(reply);
        reader.u32().unwrap();
        reader.u32().unwrap();
        let mut sinks = Vec::new();
        for _ in 0..count {
            let index = reader.u32().unwrap();
            let name = reader.string().unwrap().unwrap();
            let description = reader.string().unwrap().unwrap();
            reader.sample_spec().unwrap();
            reader.channel_map().unwrap();
            reader.u32().unwrap();
            let volume = reader.cvolume().unwrap()[0];
            let muted = reader.boolean().unwrap();
            reader.u32().unwrap();
            reader.string().unwrap();
            reader.usec().unwrap();
            reader.string().unwrap();
            reader.u32().unwrap();
            let properties = reader.proplist().unwrap();
            assert_eq!(
                property_value(&properties, "device.description").as_deref(),
                Some(description.as_str())
            );
            reader.usec().unwrap();
            reader.volume().unwrap();
            let state = reader.u32().unwrap();
            reader.u32().unwrap();
            reader.u32().unwrap();
            reader.u32().unwrap();
            reader.string().unwrap();
            reader.u8().unwrap();
            reader.format_info().unwrap();
            sinks.push((index, name, description, volume, muted, state));
        }
        reader.finish().unwrap();
        sinks
    }

    /// The default sink a server-info reply names.
    fn default_sink_in(reply: &[u8]) -> String {
        let mut reader = tag::Reader::new(reply);
        for _ in 0..7 {
            reader.skip().unwrap();
        }
        reader.string().unwrap().unwrap()
    }

    fn set_default(tag_number: u32, name: Option<&str>) -> Vec<u8> {
        build(command::SET_DEFAULT_SINK, tag_number, |writer| match name {
            Some(name) => {
                writer.string(name);
            }
            None => {
                writer.null_string();
            }
        })
    }

    fn passes(server: &mut Server<MemorySink>, count: usize) {
        for _ in 0..count {
            server.pass().unwrap();
        }
    }

    /// Interleaved stereo at one level: `frames` frames of `level`, on the
    /// stream channel `channel`.
    fn audio(channel: u32, frames: usize, level: i16) -> Vec<u8> {
        let mut pcm = Vec::new();
        for _ in 0..frames * 2 {
            pcm.extend_from_slice(&level.to_le_bytes());
        }
        let mut framed = wire::Descriptor::encode(pcm.len() as u32, channel, 0, 0).to_vec();
        framed.extend_from_slice(&pcm);
        framed
    }

    /// A controller is shown every output, the active one in the mixer's
    /// state and the rest suspended, each at its own level, and the active
    /// one as the server's default; a player is shown its one sink and
    /// nothing of the outputs. A level set on an output that does not play
    /// is that output's, announced under its index, and leaves the mix alone.
    #[test]
    fn a_controller_sees_every_output_and_a_player_one_sink() {
        let (mut server, path) = server_with_outputs(
            "outputs-view",
            &[(0, "pch-0", "ALC892 Analog"), (1, "device-0", "USB Audio")],
        );
        server.policy = browser_policy(own_uid());
        let mut player = admit_as(&mut server, BROWSER_UID, 7);
        let mut controller = UnixStream::connect(&path).unwrap();
        for socket in [&mut player, &mut controller] {
            socket.write_all(&auth_packet()).unwrap();
            socket
                .write_all(&build(command::SUBSCRIBE, 2, |writer| {
                    writer.u32(subscription::MASK_ALL);
                }))
                .unwrap();
        }
        passes(&mut server, 2);
        for socket in [&mut player, &mut controller] {
            let _ = drain_socket(socket);
        }
        let mut asks = build(command::GET_SINK_INFO_LIST, 3, |_| {});
        asks.extend(build(command::GET_SERVER_INFO, 4, |_| {}));
        asks.extend(build(command::GET_SINK_INFO, 5, |writer| {
            writer.u32(tag::INVALID_INDEX).string("device-0");
        }));
        for socket in [&mut player, &mut controller] {
            socket.write_all(&asks).unwrap();
        }
        passes(&mut server, 2);
        let norm = crate::mixer::VOLUME_NORM;
        let idle = crate::session::SINK_STATE_IDLE;
        let suspended = crate::session::SINK_STATE_SUSPENDED;
        let seen = drain_socket(&mut controller);
        assert_eq!(
            sinks_in(&reply_packet(&seen, 3).unwrap(), 2),
            [
                (0, "pch-0".into(), "ALC892 Analog".into(), norm, false, idle),
                (
                    1,
                    "device-0".into(),
                    "USB Audio".into(),
                    norm,
                    false,
                    suspended
                ),
            ]
        );
        assert_eq!(default_sink_in(&reply_packet(&seen, 4).unwrap()), "pch-0");
        assert_eq!(sinks_in(&reply_packet(&seen, 5).unwrap(), 1)[0].0, 1);
        let seen = drain_socket(&mut player);
        assert_eq!(
            sinks_in(&reply_packet(&seen, 3).unwrap(), 1),
            [(0, "td-audio".into(), "td audio".into(), norm, false, idle)]
        );
        assert_eq!(
            default_sink_in(&reply_packet(&seen, 4).unwrap()),
            "td-audio"
        );
        assert_eq!(error_code(&seen, 5), Some(crate::proto::error::NOENTITY));

        let half = norm / 2;
        controller
            .write_all(&build(command::SET_SINK_VOLUME, 6, |writer| {
                writer.u32(1).null_string().cvolume(&[half, half]);
            }))
            .unwrap();
        passes(&mut server, 2);
        let seen = drain_socket(&mut controller);
        assert_eq!(error_code(&seen, 6), None);
        assert_eq!(
            subscription_events(&seen),
            [(subscription::EVENT_SINK | subscription::EVENT_CHANGE, 1)]
        );
        assert_eq!(
            server.mixer.master_volume(),
            norm,
            "the mix plays at pch-0's"
        );
        assert_eq!(server.mixer.outputs().entries()[1].volume, half);
        assert_eq!(subscription_events(&drain_socket(&mut player)), []);
        server.shutdown();
    }

    /// Switching opens the new output, keeps every connection and stream,
    /// plays the stream on at the new output's level, and is announced to a
    /// controller as the server's default and both outputs changing; a
    /// player hears nothing and its one sink is the same sink.
    #[test]
    fn a_controller_switches_outputs_and_every_stream_plays_on() {
        const COMPOSITOR_UID: u32 = 993;
        let (mut server, path) = server_with_outputs(
            "outputs-switch",
            &[(0, "pch-0", "ALC892 Analog"), (1, "device-0", "USB Audio")],
        );
        server.policy = browser_policy(own_uid()).with_output_uid(COMPOSITOR_UID);
        let mut player = admit_as(&mut server, BROWSER_UID, 7);
        let mut compositor = admit_as(&mut server, COMPOSITOR_UID, 8);
        let mut controller = UnixStream::connect(&path).unwrap();
        for socket in [&mut player, &mut compositor, &mut controller] {
            socket.write_all(&auth_packet()).unwrap();
            socket
                .write_all(&build(command::SUBSCRIBE, 2, |writer| {
                    writer.u32(subscription::MASK_ALL);
                }))
                .unwrap();
        }
        passes(&mut server, 2);
        player.write_all(&create_request(3, false)).unwrap();
        passes(&mut server, 2);
        player.write_all(&audio(0, 19_200, 900)).unwrap();
        passes(&mut server, 4);
        assert!(server.sink.frames_written() > 0, "pch-0 played first");
        for socket in [&mut player, &mut compositor, &mut controller] {
            let _ = drain_socket(socket);
        }
        let half = crate::mixer::VOLUME_NORM / 2;
        let mut asks = build(command::SET_SINK_VOLUME, 4, |writer| {
            writer.u32(1).null_string().cvolume(&[half, half]);
        });
        asks.extend(set_default(5, Some("device-0")));
        asks.extend(build(command::GET_SERVER_INFO, 6, |_| {}));
        controller.write_all(&asks).unwrap();
        passes(&mut server, 4);
        let seen = drain_socket(&mut controller);
        assert_eq!(error_code(&seen, 5), None);
        assert!(reply_packet(&seen, 5).is_some());
        assert_eq!(
            default_sink_in(&reply_packet(&seen, 6).unwrap()),
            "device-0"
        );
        let change = subscription::EVENT_CHANGE;
        assert_eq!(
            subscription_events(&seen),
            [
                (subscription::EVENT_SINK | change, 1),
                (subscription::EVENT_SERVER | change, tag::INVALID_INDEX),
                (subscription::EVENT_SINK | change, 0),
                (subscription::EVENT_SINK | change, 1),
                (subscription::EVENT_SINK_INPUT | change, 0),
            ]
        );
        assert_eq!(
            subscription_events(&drain_socket(&mut compositor)),
            [
                (subscription::EVENT_SINK | change, 0),
                (subscription::EVENT_SINK | change, 1),
                (subscription::EVENT_SINK | change, 1),
            ],
            "the compositor hears its outputs, the switch before the level the \
             controller's session raised in the same pass, and no server event"
        );
        assert_eq!(server.mixer.outputs().active().name, "device-0");
        assert_eq!(server.mixer.master_volume(), half, "the new output's level");
        assert_eq!(server.stream_count(), 1);
        let mut heard = drain_socket(&mut player);
        assert_eq!(subscription_events(&heard), []);

        player.write_all(&audio(0, 19_200, 900)).unwrap();
        // The fresh device starts only on a ring the stream primed again:
        // the old ring's priming was the old device's, and is gone with it.
        let mut started_with = None;
        for _ in 0..12 {
            server.pass().unwrap();
            if server.sink.is_running() {
                started_with.get_or_insert(server.sink.frames_written());
            }
        }
        assert_eq!(started_with, Some(8_192), "started on a full ring");
        // Across the switch the player was told nothing about its stream:
        // not killed, not starved, not started again.
        // Its queue is far above target, so it is owed nothing else either;
        // a_short_queue_across_a_switch_still_primes_the_new_ring is where a
        // player that is asked for audio is checked.
        heard.extend(drain_socket(&mut player));
        let told_now = commands_in(&heard);
        for told in [
            command::PLAYBACK_STREAM_KILLED,
            command::UNDERFLOW,
            command::STARTED,
        ] {
            assert!(!told_now.contains(&told), "the player was sent {told}");
        }
        assert!(
            server.sink.frames_written() > 0,
            "device-0 plays the stream"
        );
        let samples = server.sink.samples();
        assert!(
            samples
                .iter()
                .take(64)
                .all(|sample| *sample > 0 && *sample < 900),
            "at device-0's level: {:?}",
            &samples[..8.min(samples.len())]
        );
        player
            .write_all(&build(command::GET_SINK_INFO, 7, |writer| {
                writer.u32(0).null_string();
            }))
            .unwrap();
        passes(&mut server, 2);
        let norm = crate::mixer::VOLUME_NORM;
        let shown = sinks_in(&reply_packet(&drain_socket(&mut player), 7).unwrap(), 1);
        assert_eq!(
            (shown[0].0, shown[0].1.as_str(), shown[0].3),
            (0, "td-audio", norm)
        );

        // A controller is told the stream plays on device-0, and may place
        // a stream there but not on an output that is not playing.
        let mut asks = build(command::GET_SINK_INPUT_INFO_LIST, 8, |_| {});
        asks.extend(named_sink_create(9, "pch-0"));
        asks.extend(named_sink_create(10, "device-0"));
        controller.write_all(&asks).unwrap();
        passes(&mut server, 4);
        let seen = drain_socket(&mut controller);
        let streams = sink_input_entries(&reply_packet(&seen, 8).unwrap());
        assert_eq!(
            streams.iter().map(|entry| entry.sink).collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(
            error_code(&seen, 9),
            Some(crate::proto::error::NOTSUPPORTED)
        );
        assert_eq!(error_code(&seen, 10), None);
        assert!(reply_packet(&seen, 10).is_some());
        server.shutdown();
    }

    /// A create naming its sink by name.
    fn named_sink_create(tag_number: u32, sink: &str) -> Vec<u8> {
        build(command::CREATE_PLAYBACK_STREAM, tag_number, |writer| {
            writer
                .sample_spec(tag::SampleSpec {
                    format: crate::proto::format::SAMPLE_S16LE,
                    channels: 2,
                    rate: 48_000,
                })
                .channel_map(&crate::session::CHANNEL_MAP)
                .u32(tag::INVALID_INDEX)
                .string(sink)
                .u32(tag::INVALID_INDEX)
                .boolean(true)
                .u32(tag::INVALID_INDEX)
                .u32(tag::INVALID_INDEX)
                .u32(tag::INVALID_INDEX)
                .u32(0)
                .cvolume(&[crate::mixer::VOLUME_NORM, crate::mixer::VOLUME_NORM]);
            for _ in 0..9 {
                writer.boolean(false);
            }
            writer.proplist(&[]);
            for _ in 0..7 {
                writer.boolean(false);
            }
            writer.u8(0);
        })
    }

    /// The playing device's own output stage is told the active output's
    /// mute on the first pass, again on each change, and never twice over;
    /// another output's mute is not its business; a device switched to is
    /// told afresh, its own output's mute.
    #[test]
    fn the_devices_output_stage_follows_the_active_outputs_mute() {
        let (mut server, path) = server_with_outputs(
            "hardware-mute",
            &[(0, "pch-0", "ALC257 Analog"), (12, "device-0", "USB Audio")],
        );
        passes(&mut server, 2);
        assert_eq!(server.sink.followed(), [false]);
        server.mixer.outputs_mut().set_muted(0, true);
        passes(&mut server, 2);
        assert_eq!(server.sink.followed(), [false, true]);
        server.mixer.outputs_mut().set_muted(1, true);
        server.mixer.outputs_mut().set_muted(0, false);
        passes(&mut server, 1);
        assert_eq!(server.sink.followed(), [false, true, false]);
        server.switch_to(1).unwrap();
        passes(&mut server, 1);
        assert_eq!(server.sink.followed(), [true]);
        server.shutdown();
        assert!(!path.exists());
    }

    /// The microphone mute each card with a microphone was told, in
    /// order; cards 20 to 22 are this file's microphone test's alone.
    static INPUT_WRITES: std::sync::Mutex<Vec<(u32, bool)>> = std::sync::Mutex::new(Vec::new());

    /// Card 23 refuses while this is set.
    static CARD_23_REFUSES: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    fn record_input(card: u32, muted: bool) -> io::Result<()> {
        INPUT_WRITES.lock().unwrap().push((card, muted));
        if card == 23 && CARD_23_REFUSES.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        Ok(())
    }

    /// A card that will not take the microphone mute is tried again after
    /// a rescan period, then twice that, and not between; a change of the
    /// mute asked for is tried at once; once it takes, nothing is retried.
    #[test]
    fn a_card_refusing_the_microphone_mute_backs_off() {
        let (server, path) = server("input-retry");
        let found = vec![crate::device::Output {
            playback: crate::device::Playback {
                card: 23,
                device: 0,
                id: "C23D0".to_owned(),
                name: "C23D0".to_owned(),
                subdevices: 1,
            },
            key: "C23:0".to_owned(),
            name: "c23-0".to_owned(),
        }];
        let set = OutputSet::discovered(&crate::UNLIMITED, found, 0).unwrap();
        let mut server = server
            .with_outputs(set, memory_output)
            .with_input(microphones(&[(23, 0)]), record_input);
        let tries = || {
            INPUT_WRITES
                .lock()
                .unwrap()
                .iter()
                .filter(|(card, _)| *card == 23)
                .count()
        };
        CARD_23_REFUSES.store(true, std::sync::atomic::Ordering::SeqCst);
        passes(&mut server, 3);
        assert_eq!(tries(), 1, "once, not each pass");
        assert_eq!(server.input_failed.unwrap().wait, RESCAN_PERIOD);
        let elapse = |server: &mut Server<MemorySink>| {
            let failed = server.input_failed.as_mut().unwrap();
            failed.at = Instant::now().checked_sub(failed.wait).unwrap_or(failed.at);
        };
        elapse(&mut server);
        passes(&mut server, 2);
        assert_eq!(tries(), 2);
        assert_eq!(server.input_failed.unwrap().wait, RESCAN_PERIOD * 2);
        CARD_23_REFUSES.store(false, std::sync::atomic::Ordering::SeqCst);
        server.mixer.set_input_muted(true);
        passes(&mut server, 2);
        assert_eq!(tries(), 3, "a changed mute is tried at once");
        assert!(server.input_failed.is_none());
        assert_eq!(server.input_applied, Some(true));
        server.shutdown();
        assert!(!path.exists());
    }

    /// The playing device's ports are read on the first pass and once a
    /// rescan period after, recorded on its output, and a change is a sink
    /// change; an output switched away from keeps none.
    #[test]
    fn the_playing_outputs_ports_follow_its_jack() {
        use crate::sink::Ports;
        let (mut server, path) = server_with_outputs(
            "ports",
            &[(0, "pch-0", "ALC257 Analog"), (13, "device-0", "USB Audio")],
        );
        let plugged = Ports {
            speakers: true,
            headphones: true,
        };
        server.sink.reported_ports = Some(plugged);
        passes(&mut server, 1);
        assert_eq!(server.mixer.outputs().active().ports, Some(plugged));
        server.sink.reported_ports = None;
        passes(&mut server, 1);
        assert_eq!(
            server.mixer.outputs().active().ports,
            Some(plugged),
            "not read again before a rescan period"
        );
        server.ports_read = Instant::now().checked_sub(RESCAN_PERIOD);
        passes(&mut server, 1);
        assert_eq!(server.mixer.outputs().active().ports, None);
        server.sink.reported_ports = Some(plugged);
        server.ports_read = None;
        passes(&mut server, 1);
        server.switch_to(1).unwrap();
        assert_eq!(server.mixer.outputs().entries()[0].ports, None);
        server.shutdown();
        assert!(!path.exists());
    }

    /// The compositor hears another connection's output and microphone-mute
    /// changes and no stream's; a player hears none.
    #[test]
    fn the_compositor_hears_the_microphone_mute_and_a_player_does_not() {
        let change = subscription::EVENT_CHANGE;
        for (facility, output, player) in [
            (subscription::EVENT_SINK, true, false),
            (subscription::EVENT_SOURCE, true, false),
            (subscription::EVENT_SINK_INPUT, false, false),
            (subscription::EVENT_SERVER, false, false),
        ] {
            assert_eq!(Role::Output.hears(facility | change), output);
            assert_eq!(Role::Player.hears(facility | change), player);
            assert!(Role::Controller.hears(facility | change));
        }
    }

    /// Each card with a microphone is told the microphone mute once on the
    /// first pass, one that is no output included, and an output with none is
    /// not; again on a change, and not twice over.
    #[test]
    fn each_capture_card_follows_the_microphone_mute_once() {
        let (server, path) = server("input-mute");
        let found = [(20, 0), (20, 1), (22, 3)]
            .iter()
            .map(|(card, device)| crate::device::Output {
                playback: crate::device::Playback {
                    card: *card,
                    device: *device,
                    id: format!("C{card}D{device}"),
                    name: format!("C{card}D{device}"),
                    subdevices: 1,
                },
                key: format!("C{card}:{device}"),
                name: format!("c{card}-{device}"),
            })
            .collect();
        let set = OutputSet::discovered(&crate::UNLIMITED, found, 0).unwrap();
        let mut server = server
            .with_outputs(set, memory_output)
            .with_input(microphones(&[(20, 0), (21, 0)]), record_input);
        let mine = || {
            INPUT_WRITES
                .lock()
                .unwrap()
                .iter()
                .copied()
                .filter(|(card, _)| (20..=22).contains(card))
                .collect::<Vec<_>>()
        };
        passes(&mut server, 2);
        assert_eq!(mine(), [(20, false), (21, false)]);
        server.mixer.set_input_muted(true);
        passes(&mut server, 2);
        assert_eq!(mine(), [(20, false), (21, false), (20, true), (21, true)]);
        server.shutdown();
        assert!(!path.exists());
    }

    /// A stage that will not follow, a control node td-seatd is still
    /// handing over say, is not left behind until the next mute change: it
    /// is tried again once a rescan period has passed, and not before.
    #[test]
    fn a_stage_that_would_not_follow_is_tried_again() {
        let (mut server, path) = server("hardware-retry");
        server.sink.follow_fails = true;
        passes(&mut server, 3);
        assert_eq!(
            server.sink.followed(),
            [false],
            "tried once, not every pass"
        );
        server.sink.follow_fails = false;
        passes(&mut server, 1);
        assert_eq!(server.sink.followed(), [false], "not before the period");
        server.hardware_failed = Instant::now().checked_sub(RESCAN_PERIOD);
        passes(&mut server, 2);
        assert_eq!(server.sink.followed(), [false, false]);
        assert!(server.hardware_failed.is_none());
        server.shutdown();
        assert!(!path.exists());
    }

    /// Two controllers asking for one output in one pass: one switch, both
    /// answered, one announcement, and the playing device not reopened.
    #[test]
    fn two_asks_for_one_output_are_one_switch() {
        let (mut server, path) = server_with_outputs(
            "outputs-twice",
            &[(0, "pch-0", "ALC892 Analog"), (11, "device-0", "USB Audio")],
        );
        let mut first = UnixStream::connect(&path).unwrap();
        let mut second = UnixStream::connect(&path).unwrap();
        for socket in [&mut first, &mut second] {
            socket.write_all(&auth_packet()).unwrap();
            socket
                .write_all(&build(command::SUBSCRIBE, 2, |writer| {
                    writer.u32(subscription::MASK_ALL);
                }))
                .unwrap();
        }
        passes(&mut server, 2);
        for socket in [&mut first, &mut second] {
            let _ = drain_socket(socket);
        }
        for socket in [&mut first, &mut second] {
            socket.write_all(&set_default(3, Some("device-0"))).unwrap();
        }
        passes(&mut server, 3);
        assert_eq!(server.mixer.outputs().active_position(), 1);
        assert_eq!(
            CARD_11_OPENS.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the playing device was opened again"
        );
        let change = subscription::EVENT_CHANGE;
        for socket in [&mut first, &mut second] {
            let seen = drain_socket(socket);
            assert!(reply_packet(&seen, 3).is_some());
            assert_eq!(
                subscription_events(&seen),
                [
                    (subscription::EVENT_SERVER | change, tag::INVALID_INDEX),
                    (subscription::EVENT_SINK | change, 0),
                    (subscription::EVENT_SINK | change, 1),
                ]
            );
        }
        server.shutdown();
    }

    /// A stream's DRAIN, outstanding when a switch throws the old ring's
    /// audio away, completes once the new device plays what the stream had
    /// left, rather than waiting on frames no device will play.
    #[test]
    fn a_drain_outstanding_across_a_switch_completes() {
        let (mut server, path) = server_with_outputs(
            "outputs-drain",
            &[(0, "pch-0", "ALC892 Analog"), (1, "device-0", "USB Audio")],
        );
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        passes(&mut server, 2);
        client.write_all(&create_request(2, false)).unwrap();
        passes(&mut server, 2);
        let _ = drain_socket(&mut client);
        client.write_all(&audio(0, 9_600, 900)).unwrap();
        passes(&mut server, 10);
        client
            .write_all(&build(command::DRAIN_PLAYBACK_STREAM, 3, |writer| {
                writer.u32(0);
            }))
            .unwrap();
        passes(&mut server, 2);
        assert!(reply_packet(&drain_socket(&mut client), 3).is_none());

        assert_eq!(server.switch_to(1), Ok(()));
        passes(&mut server, 4);
        assert!(
            server.sink.is_running(),
            "the drained tail started device-0"
        );
        let written = server.sink.frames_written();
        assert!(written > 0);
        server.sink.advance(written);
        passes(&mut server, 2);
        assert!(
            reply_packet(&drain_socket(&mut client), 3).is_some(),
            "the drain waits on a ring that is gone"
        );
        server.shutdown();
    }

    /// An underrun during a DRAIN, on a device whose DELAY keeps its FIFO
    /// across PREPARE: the ring runs dry as the tail ends, and the drain is
    /// answered from the epoch that ended rather than held on frames the
    /// stopped device will never play.
    #[test]
    fn an_underrun_during_a_drain_answers_it() {
        let path = socket_path("drain-underrun");
        let _ = std::fs::remove_file(&path);
        let mut sink = MemorySink::new(crate::sink::Spec::fixed(), 8_192, 1_024);
        sink.fifo_frames = 64;
        let mut server = Server::bind(
            crate::allocation::Alloc::UNLIMITED,
            &path,
            sink,
            Policy::for_uid(own_uid()),
        )
        .unwrap();
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        passes(&mut server, 2);
        client.write_all(&create_request(2, false)).unwrap();
        passes(&mut server, 2);
        client.write_all(&audio(0, 9_600, 900)).unwrap();
        client
            .write_all(&build(command::DRAIN_PLAYBACK_STREAM, 3, |writer| {
                writer.u32(0);
            }))
            .unwrap();
        passes(&mut server, 10);
        assert!(server.sink.is_running());
        assert!(reply_packet(&drain_socket(&mut client), 3).is_none());

        // The whole tail plays and the ring runs dry.
        for _ in 0..20 {
            server.sink.advance(1_024);
            passes(&mut server, 1);
        }
        assert!(server.sink.underruns > 0);
        assert_eq!(server.sink.frames_written(), 9_600);
        assert!(!server.sink.is_running());
        assert!(
            reply_packet(&drain_socket(&mut client), 3).is_some(),
            "the drain waits on a stopped, empty ring"
        );
        assert_eq!(server.mixer.ring_frames(), 0);
        assert!(!server.mixer.sink_is_running(), "an empty sink runs");
        server.shutdown();
    }

    /// A stream's last periods, still queued when a switch takes the old
    /// ring, are not stranded in a new one that never starts: once nothing
    /// more has come from the stream for `SWITCH_SETTLE`, device-0 starts
    /// on what it had.
    #[test]
    fn a_tail_queued_across_a_switch_plays_on_the_new_device() {
        let (mut server, path) = server_with_outputs(
            "outputs-stranded",
            &[(0, "pch-0", "ALC892 Analog"), (1, "device-0", "USB Audio")],
        );
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        passes(&mut server, 2);
        client.write_all(&create_request(2, false)).unwrap();
        passes(&mut server, 2);
        client.write_all(&audio(0, 8_192 + 4_096, 900)).unwrap();
        passes(&mut server, 12);
        assert!(server.sink.is_running(), "pch-0 plays");

        assert_eq!(server.switch_to(1), Ok(()));
        // A period a pass until the tail is in. Idle passes each wait out a
        // poll, so the settle may already pass here; the sleep makes sure.
        passes(&mut server, 6);
        assert_eq!(server.sink.frames_written(), 4_096);
        std::thread::sleep(SWITCH_SETTLE + Duration::from_millis(20));
        passes(&mut server, 2);
        assert!(
            server.sink.is_running(),
            "the tail is stranded in device-0's ring"
        );
        server.shutdown();
    }

    /// A stream with little queued when the switch comes, whose client is
    /// merely between writes, primes device-0's ring as ever: the device
    /// does not start on the one period it had, underrun before the next
    /// write, and send the player an UNDERFLOW.
    #[test]
    fn a_short_queue_across_a_switch_still_primes_the_new_ring() {
        let (mut server, path) = server_with_outputs(
            "outputs-short",
            &[(0, "pch-0", "ALC892 Analog"), (1, "device-0", "USB Audio")],
        );
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        passes(&mut server, 2);
        client.write_all(&create_request(2, false)).unwrap();
        passes(&mut server, 2);
        client.write_all(&audio(0, 8_192 + 1_024, 900)).unwrap();
        passes(&mut server, 12);
        assert!(server.sink.is_running(), "pch-0 plays");

        assert_eq!(server.switch_to(1), Ok(()));
        server.pass().unwrap();
        assert!(!server.sink.is_running(), "started on its one period");
        client.write_all(&audio(0, 9_216, 900)).unwrap();
        let mut started_with = None;
        for _ in 0..12 {
            server.pass().unwrap();
            if server.sink.is_running() {
                started_with.get_or_insert(server.sink.frames_written());
            }
        }
        assert_eq!(started_with, Some(8_192), "started on a primed ring");
        let told = commands_in(&drain_socket(&mut client));
        assert!(told.contains(&command::REQUEST), "{told:?}");
        assert_eq!(
            told.iter()
                .filter(|told| **told == command::STARTED)
                .count(),
            1,
            "pch-0's STARTED, and none for device-0: {told:?}"
        );
        assert!(
            !told.contains(&command::UNDERFLOW),
            "the player was told of an underrun: {told:?}"
        );
        server.shutdown();
    }

    /// A second switch before the first's device has started keeps the
    /// resumption: the tail is still the one the playing device was cut off
    /// from, and the third device starts on it.
    #[test]
    fn a_switch_before_the_new_device_starts_keeps_the_resumption() {
        let (mut server, path) = server_with_outputs(
            "outputs-twice-over",
            &[
                (0, "pch-0", "ALC892 Analog"),
                (1, "device-0", "USB Audio"),
                (2, "hdmi-3", "HDMI 0"),
            ],
        );
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        passes(&mut server, 2);
        client.write_all(&create_request(2, false)).unwrap();
        passes(&mut server, 2);
        client.write_all(&audio(0, 8_192 + 4_096, 900)).unwrap();
        passes(&mut server, 12);
        assert!(server.sink.is_running(), "pch-0 plays");

        assert_eq!(server.switch_to(1), Ok(()));
        server.pass().unwrap();
        assert!(!server.sink.is_running(), "device-0 has not started");
        assert_eq!(server.switch_to(2), Ok(()));
        passes(&mut server, 6);
        std::thread::sleep(SWITCH_SETTLE + Duration::from_millis(20));
        passes(&mut server, 2);
        assert!(server.sink.frames_written() > 0);
        assert!(
            server.sink.is_running(),
            "the tail is stranded in hdmi-3's ring"
        );
        server.shutdown();
    }

    /// An ioctl that finds the node gone, not only a poll that does, is the
    /// active output lost: the daemon falls back rather than failing.
    #[test]
    fn a_vanished_node_answering_an_ioctl_is_a_lost_output() {
        let (mut server, path) = server_with_outputs(
            "outputs-enodev",
            &[(0, "pch-0", "ALC892 Analog"), (1, "device-0", "USB Audio")],
        );
        let mut client = UnixStream::connect(&path).unwrap();
        client.write_all(&auth_packet()).unwrap();
        passes(&mut server, 2);
        client.write_all(&create_request(2, false)).unwrap();
        passes(&mut server, 2);
        client.write_all(&audio(0, 19_200, 900)).unwrap();
        passes(&mut server, 10);
        assert!(server.sink.is_running());
        server.sink.fail_delay_with(Some(19));
        assert!(!server.pass().unwrap(), "the daemon plays on");
        assert_eq!(server.mixer.outputs().active().name, "device-0");
        server.shutdown();
    }

    /// Outputs that open and are lost before they take a frame are not
    /// switched between forever: once each has had its turn, the daemon
    /// ends and its supervisor hears of it.
    #[test]
    fn outputs_lost_as_they_open_end_the_daemon() {
        let (mut server, _path) = server_with_outputs(
            "outputs-flapping",
            &[
                (10, "a-0", "Gone"),
                (10, "b-0", "Gone"),
                (10, "c-0", "Gone"),
            ],
        );
        // The bound device, a-0's, is lost; every device opened after it is
        // lost as it opens.
        server.sink.unplug();
        let mut ended = None;
        for pass in 0..12 {
            if server.pass().unwrap() {
                ended = Some(pass);
                break;
            }
        }
        assert_eq!(ended, Some(3), "a fallback per output, then the end");
        server.shutdown();
    }

    /// An output that will not open, or will not take the ring every session
    /// was negotiated against, is refused with the old output still playing
    /// and nothing announced; so is a name no output has, and a NULL one.
    /// The active output answers at once. Only a controller may switch: the
    /// compositor and a player are answered as for a command they lack.
    #[test]
    fn a_refused_switch_leaves_the_old_output_playing() {
        const COMPOSITOR_UID: u32 = 993;
        let (mut server, path) = server_with_outputs(
            "outputs-refused",
            &[
                (0, "pch-0", "ALC892 Analog"),
                (7, "locked-0", "Locked"),
                (8, "small-0", "Small Ring"),
                (9, "cd-0", "CD Rate"),
            ],
        );
        server.policy = browser_policy(own_uid()).with_output_uid(COMPOSITOR_UID);
        let mut player = admit_as(&mut server, BROWSER_UID, 7);
        let mut compositor = admit_as(&mut server, COMPOSITOR_UID, 8);
        let mut controller = UnixStream::connect(&path).unwrap();
        for socket in [&mut player, &mut compositor, &mut controller] {
            socket.write_all(&auth_packet()).unwrap();
        }
        controller
            .write_all(&build(command::SUBSCRIBE, 2, |writer| {
                writer.u32(subscription::MASK_ALL);
            }))
            .unwrap();
        passes(&mut server, 2);
        for socket in [&mut player, &mut compositor, &mut controller] {
            let _ = drain_socket(socket);
        }
        server.sink.advance(0);
        let mut asks = set_default(3, Some("locked-0"));
        asks.extend(set_default(4, Some("small-0")));
        asks.extend(set_default(5, Some("hdmi-3")));
        asks.extend(set_default(10, Some("cd-0")));
        asks.extend(set_default(6, None));
        asks.extend(set_default(7, Some("pch-0")));
        asks.extend(set_default(8, Some("@DEFAULT_SINK@")));
        controller.write_all(&asks).unwrap();
        for socket in [&mut player, &mut compositor] {
            socket.write_all(&set_default(9, Some("small-0"))).unwrap();
        }
        passes(&mut server, 8);
        let error = crate::proto::error::ACCESS;
        let seen = drain_socket(&mut controller);
        assert_eq!(error_code(&seen, 3), Some(error));
        assert_eq!(
            error_code(&seen, 4),
            Some(crate::proto::error::NOTSUPPORTED)
        );
        assert_eq!(error_code(&seen, 5), Some(crate::proto::error::NOENTITY));
        assert_eq!(error_code(&seen, 6), Some(crate::proto::error::INVALID));
        assert_eq!(
            error_code(&seen, 10),
            Some(crate::proto::error::NOTSUPPORTED)
        );
        for tag_number in [7, 8] {
            assert!(reply_packet(&seen, tag_number).is_some(), "{tag_number}");
        }
        assert_eq!(subscription_events(&seen), []);
        for socket in [&mut player, &mut compositor] {
            assert_eq!(
                error_code(&drain_socket(socket), 9),
                Some(crate::proto::error::NOTIMPLEMENTED)
            );
        }
        assert_eq!(server.mixer.outputs().active_position(), 0);
        assert_eq!(server.sink.buffer_frames(), 8_192, "still pch-0's device");
        assert!(server.sink.is_running(), "and still started");
        assert!(server
            .diagnostics
            .iter()
            .any(|line| line.contains("would not open")));
        assert!(server
            .diagnostics
            .iter()
            .any(|line| line.contains("would not take the 8192-frame ring")));
        server.shutdown();
    }

    /// A switch rebases the mixer onto the new device. A released short
    /// tail the old ring accepted was what let the old device start; it
    /// went with that ring, so the new device, empty, does not start on it.
    #[test]
    fn a_switch_does_not_start_the_new_device_on_the_old_rings_tail() {
        let (mut server, _path) = server_with_outputs(
            "outputs-tail",
            &[(0, "pch-0", "ALC892 Analog"), (1, "device-0", "USB Audio")],
        );
        let id = server.mixer.open(4096).unwrap();
        server.mixer.write(id, &[0u8; 4 * 512]).unwrap();
        server.mixer.set_prebuffer(id, 0, false).unwrap();
        server.pass().unwrap();
        assert!(server.sink.is_running(), "the released tail started pch-0");

        assert_eq!(server.switch_to(1), Ok(()));
        server.pass().unwrap();
        assert!(
            !server.sink.is_running(),
            "device-0 started on a ring nothing was written to"
        );
        server.shutdown();
    }

    #[test]
    fn a_refused_controller_choice_keeps_the_current_output() {
        let (mut server, path) = server_with_outputs(
            "choice-memory",
            &[(0, "pch-0", "Analog"), (1, "device-0", "USB")],
        );
        let mut controller = UnixStream::connect(&path).unwrap();
        controller.write_all(&auth_packet()).unwrap();
        passes(&mut server, 2);
        drain_socket(&mut controller);
        {
            server.admission = crate::allocation::Alloc::new(0);
            controller
                .write_all(&set_default(4, Some("device-0")))
                .unwrap();
            passes(&mut server, 2);
            assert_eq!(server.mixer.outputs().active_position(), 0);
            let reply = drain_socket(&mut controller);
            assert_eq!(error_code(&reply, 4), Some(error::INTERNAL));
            server.admission = crate::allocation::Alloc::new(1);
            controller
                .write_all(&set_default(5, Some("device-0")))
                .unwrap();
            passes(&mut server, 2);
            assert!(reply_packet(&drain_socket(&mut controller), 5).is_some());
            assert_eq!(server.mixer.outputs().active_position(), 1);
        }
        server.shutdown();
    }

    /// The packets pactl 17.0 sends for `set-default-sink pch-3` and
    /// `set-default-sink 2`, captured off the wire: a controller's switch by
    /// name, and by the number, which libpulse sends as a name.
    #[test]
    fn the_captured_set_default_sink_switches_by_name_and_by_number() {
        let (mut server, path) = server_with_outputs(
            "outputs-captured",
            &[
                (0, "pch-0", "ALC892 Analog"),
                (1, "device-0", "USB Audio"),
                (2, "pch-3", "HDMI 0"),
            ],
        );
        let mut controller = UnixStream::connect(&path).unwrap();
        controller.write_all(&auth_packet()).unwrap();
        passes(&mut server, 2);
        let _ = drain_socket(&mut controller);
        for (hex, label) in [
            ("4c0000002c4c00000002747063682d3300", "by name"),
            ("4c0000002c4c00000002743200", "by number"),
        ] {
            controller
                .write_all(&set_default(1, Some("pch-0")))
                .unwrap();
            passes(&mut server, 2);
            assert_eq!(server.mixer.outputs().active_position(), 0, "{label}");
            controller.write_all(&control(&unhex(hex))).unwrap();
            passes(&mut server, 2);
            let seen = drain_socket(&mut controller);
            assert!(reply_packet(&seen, 2).is_some(), "{label}");
            assert_eq!(server.mixer.outputs().active().name, "pch-3", "{label}");
        }
        server.shutdown();
    }

    /// Losing the active output plays on the next that opens, with the
    /// stream still there and the change announced; losing it with none
    /// that opens ends the daemon, as losing its only device always has.
    #[test]
    fn losing_the_active_output_falls_back_until_none_is_left() {
        let (mut server, path) = server_with_outputs(
            "outputs-lost",
            &[
                (0, "pch-0", "ALC892 Analog"),
                (7, "locked-0", "Locked"),
                (1, "device-0", "USB Audio"),
            ],
        );
        let mut controller = UnixStream::connect(&path).unwrap();
        controller.write_all(&auth_packet()).unwrap();
        controller
            .write_all(&build(command::SUBSCRIBE, 2, |writer| {
                writer.u32(subscription::MASK_ALL);
            }))
            .unwrap();
        passes(&mut server, 2);
        controller.write_all(&create_request(3, false)).unwrap();
        passes(&mut server, 2);
        let _ = drain_socket(&mut controller);
        controller.write_all(&audio(0, 19_200, 900)).unwrap();
        passes(&mut server, 4);
        assert!(server.sink.frames_written() > 0);

        server.sink.unplug();
        assert!(!server.pass().unwrap(), "the daemon plays on");
        assert_eq!(server.mixer.outputs().active().name, "device-0");
        assert_eq!(server.stream_count(), 1);
        passes(&mut server, 1);
        let change = subscription::EVENT_CHANGE;
        assert_eq!(
            subscription_events(&drain_socket(&mut controller)),
            [
                (subscription::EVENT_SERVER | change, tag::INVALID_INDEX),
                (subscription::EVENT_SINK | change, 0),
                (subscription::EVENT_SINK | change, 2),
                (subscription::EVENT_SINK_INPUT | change, 0),
            ]
        );
        controller.write_all(&audio(0, 19_200, 900)).unwrap();
        passes(&mut server, 6);
        assert!(
            server.sink.frames_written() > 0,
            "device-0 plays the stream"
        );

        // pch-0 is gone and locked-0 will not open: memory_output opens card
        // 0 again, so this fixture's last loss is the bound one's alone.
        let (mut alone, _path) = server_with_outputs(
            "outputs-last",
            &[(0, "pch-0", "ALC892 Analog"), (7, "locked-0", "Locked")],
        );
        alone.sink.unplug();
        assert!(alone.pass().unwrap(), "no output is left");
        alone.shutdown();
        server.shutdown();
    }

    /// A `/proc/asound` listing one playback PCM, device 0, per `(card,
    /// id)`, each described as `<id> Audio`.
    fn write_proc(dir: &Path, cards: &[(u32, &str)]) {
        let mut table = String::new();
        for (card, id) in cards {
            table.push_str(&format!("{card:02}-00: {id} : {id} Audio : playback 1\n"));
            let card = dir.join(format!("card{card}"));
            let _ = std::fs::create_dir(&card);
            std::fs::write(card.join("id"), format!("{id}\n")).unwrap();
        }
        std::fs::write(dir.join("pcm"), table).unwrap();
    }

    /// A daemon on the first of `cards`, offering every one and rescanning
    /// the table `write_proc` keeps in the returned directory.
    fn hotplug_server(
        name: &str,
        cards: &[(u32, &str)],
    ) -> (Server<MemorySink>, PathBuf, td_fs::TempDir) {
        let proc = td_fs::TempDir::new(name).unwrap();
        write_proc(proc.path(), cards);
        let pcm = proc.path().join("pcm");
        let found = crate::device::outputs(&crate::UNLIMITED, &pcm, None).unwrap();
        let (server, path) = server(name);
        let server = server
            .with_outputs(
                OutputSet::discovered(&crate::UNLIMITED, found, 0).unwrap(),
                memory_output,
            )
            .rescanning(pcm, None);
        (server, path, proc)
    }

    #[test]
    fn hotplug_discovery_and_registration_share_the_daemon_allowance() {
        let (mut server, _, proc) = hotplug_server("hotplug-admit", &[(0, "Intel")]);
        write_proc(proc.path(), &[(0, "Intel"), (1, "USB")]);
        let mut registered = false;
        for attempts in 0..96 {
            server.admission = crate::allocation::Alloc::new(attempts);
            assert!(!server.rescan_outputs());
            let outputs = server.mixer.outputs();
            assert_eq!(outputs.active().name, "intel-0");
            if outputs.entries().len() == 2 {
                assert!(attempts > 0);
                assert_eq!(
                    (
                        outputs.entries()[1].index,
                        outputs.entries()[1].description()
                    ),
                    (1, "USB Audio")
                );
                registered = true;
                break;
            }
            assert_eq!(outputs.entries().len(), 1);
        }
        assert!(registered);
        server.shutdown();
    }

    #[test]
    fn a_returning_active_card_retries_without_stopping_on_refusal() {
        let (mut server, _, proc) = hotplug_server("hotplug-heir-memory", &[(0, "Intel")]);
        write_proc(proc.path(), &[(1, "Intel")]);
        server.rescan.as_mut().unwrap().retry = Some(0);
        for attempts in 0..96 {
            server.admission = crate::allocation::Alloc::new(attempts);
            assert!(!server.rescan_outputs());
            let active = server.mixer.outputs().active();
            if active.index == 1 {
                assert_eq!(active.playback.as_ref().unwrap().card, 1);
                server.shutdown();
                return;
            }
            assert_eq!(active.index, 0);
            assert_eq!(server.rescan.as_ref().unwrap().retry, Some(0));
        }
        panic!("returning card was never admitted");
    }

    fn names(server: &Server<MemorySink>) -> Vec<(u32, String)> {
        server
            .mixer
            .outputs()
            .entries()
            .iter()
            .map(|entry| (entry.index, entry.name.to_string()))
            .collect()
    }

    /// An output plugged in is offered under a new index and announced, and
    /// does not take over; one unplugged is dropped and announced; the
    /// playing one unplugged moves the streams to the next and goes; and
    /// the output the human chose last, plugged back in, plays again at
    /// the level it left with.
    #[test]
    fn outputs_come_and_go_and_a_chosen_one_comes_back() {
        let (mut server, path, proc) = hotplug_server("hotplug-follow", &[(0, "Intel")]);
        server.policy = browser_policy(own_uid());
        let mut player = admit_as(&mut server, BROWSER_UID, 7);
        let mut controller = UnixStream::connect(&path).unwrap();
        for socket in [&mut player, &mut controller] {
            socket.write_all(&auth_packet()).unwrap();
            socket
                .write_all(&build(command::SUBSCRIBE, 2, |writer| {
                    writer.u32(subscription::MASK_ALL);
                }))
                .unwrap();
        }
        passes(&mut server, 2);
        let _ = drain_socket(&mut controller);
        let _ = drain_socket(&mut player);
        let (new, change, remove) = (
            subscription::EVENT_NEW,
            subscription::EVENT_CHANGE,
            subscription::EVENT_REMOVE,
        );
        let sink = subscription::EVENT_SINK;
        let server_change = (subscription::EVENT_SERVER | change, tag::INVALID_INDEX);

        // Plugged in: offered, announced, and the old output plays on.
        write_proc(proc.path(), &[(0, "Intel"), (1, "Device")]);
        assert!(!server.rescan_outputs());
        passes(&mut server, 1);
        assert_eq!(
            subscription_events(&drain_socket(&mut controller)),
            [(sink | new, 1)]
        );
        assert_eq!(
            names(&server),
            [(0, "intel-0".into()), (1, "device-0".into())]
        );
        assert_eq!(server.mixer.outputs().active().name, "intel-0");

        // Chosen at half its level, then unplugged while it plays: the
        // stream moves to the next and the output goes.
        let half = crate::mixer::VOLUME_NORM / 2;
        let mut asks = set_default(3, Some("device-0"));
        asks.extend(build(command::SET_SINK_VOLUME, 4, |writer| {
            writer.u32(1).null_string().cvolume(&[half, half]);
        }));
        controller.write_all(&asks).unwrap();
        passes(&mut server, 2);
        assert_eq!(server.mixer.outputs().active().name, "device-0");
        let _ = drain_socket(&mut controller);
        write_proc(proc.path(), &[(0, "Intel")]);
        assert!(!server.rescan_outputs());
        passes(&mut server, 1);
        assert_eq!(
            subscription_events(&drain_socket(&mut controller)),
            [
                server_change,
                (sink | change, 1),
                (sink | change, 0),
                (sink | remove, 1)
            ]
        );
        assert_eq!(names(&server), [(0, "intel-0".into())]);
        assert_eq!(server.mixer.outputs().active().name, "intel-0");

        // Back: a new index, the level it left with, and it plays again.
        write_proc(proc.path(), &[(0, "Intel"), (1, "Device")]);
        assert!(!server.rescan_outputs());
        passes(&mut server, 1);
        assert_eq!(
            subscription_events(&drain_socket(&mut controller)),
            [
                (sink | new, 2),
                server_change,
                (sink | change, 0),
                (sink | change, 2)
            ]
        );
        let outputs = server.mixer.outputs();
        assert_eq!(outputs.active().name, "device-0");
        assert_eq!((outputs.active().index, outputs.active().volume), (2, half));

        // Unplugged again, then the human chooses the output that plays:
        // that is a choice all the same, so the other, back, stays off.
        write_proc(proc.path(), &[(0, "Intel")]);
        assert!(!server.rescan_outputs());
        assert_eq!(server.mixer.outputs().active().name, "intel-0");
        passes(&mut server, 1);
        let _ = drain_socket(&mut controller);
        controller
            .write_all(&set_default(5, Some("intel-0")))
            .unwrap();
        passes(&mut server, 2);
        let seen = drain_socket(&mut controller);
        assert!(
            reply_packet(&seen, 5).is_some(),
            "choosing what plays is no error"
        );
        assert_eq!(subscription_events(&seen), [], "and no switch");
        // Back with another never chosen: neither takes over.
        write_proc(proc.path(), &[(0, "Intel"), (1, "Device"), (2, "Other")]);
        assert!(!server.rescan_outputs());
        assert_eq!(server.mixer.outputs().active().name, "intel-0");
        assert_eq!(server.mixer.outputs().entries().len(), 3);
        // The playing one lost: the fallback takes the human's choices,
        // most recent first, before discovery order, so Other, chosen
        // after Device, plays though Device comes first in discovery.
        controller
            .write_all(&set_default(6, Some("other-0")))
            .unwrap();
        passes(&mut server, 2);
        controller
            .write_all(&set_default(7, Some("intel-0")))
            .unwrap();
        passes(&mut server, 2);
        write_proc(proc.path(), &[(1, "Device"), (2, "Other")]);
        assert!(!server.rescan_outputs());
        assert_eq!(server.mixer.outputs().active().name, "other-0");
        passes(&mut server, 1);
        assert_eq!(
            subscription_events(&drain_socket(&mut player)),
            [],
            "a player hears nothing of outputs coming, going or switching"
        );
        server.shutdown();
    }

    /// A returning output whose node is still being handed to audio is
    /// tried again each rescan while it stays; one that cannot take the
    /// ring is not, until it is plugged in again.
    #[test]
    fn a_refused_return_is_retried_only_while_the_node_is_not_yet_audios() {
        let (mut server, _path, proc) = hotplug_server("hotplug-retry", &[(0, "Intel")]);
        let attempts = |server: &Server<MemorySink>| server.diagnostics.len();
        for (card, id, retried) in [(7, "Slow", true), (8, "Small", false)] {
            write_proc(proc.path(), &[(0, "Intel"), (card, id)]);
            assert!(!server.rescan_outputs());
            server
                .mixer
                .outputs_mut()
                .chosen(&server.admission, 1)
                .unwrap();
            write_proc(proc.path(), &[(0, "Intel")]);
            assert!(!server.rescan_outputs());
            write_proc(proc.path(), &[(0, "Intel"), (card, id)]);
            let before = attempts(&server);
            assert!(!server.rescan_outputs());
            assert_eq!(attempts(&server), before + 1, "{id}: tried as it returned");
            assert!(!server.rescan_outputs());
            let again = usize::from(retried);
            assert_eq!(
                attempts(&server),
                before + 1 + again,
                "{id}: retried {retried}"
            );
            assert_eq!(server.mixer.outputs().active().name, "intel-0");
            write_proc(proc.path(), &[(0, "Intel")]);
            assert!(!server.rescan_outputs());
        }
        server.shutdown();
    }

    /// A table that cannot be read keeps the outputs as they were, and
    /// every output gone ends the daemon as losing its one device does.
    #[test]
    fn an_unreadable_table_keeps_the_outputs_and_none_left_ends_the_daemon() {
        let (mut server, _path, proc) =
            hotplug_server("hotplug-unreadable", &[(0, "Intel"), (1, "Device")]);
        std::fs::write(proc.path().join("pcm"), "garbage\n").unwrap();
        assert!(!server.rescan_outputs());
        assert!(!server.rescan_outputs());
        assert_eq!(names(&server).len(), 2);
        assert!(server.rescan.as_ref().unwrap().failing);
        write_proc(proc.path(), &[(0, "Intel"), (1, "Device")]);
        assert!(!server.rescan_outputs());
        assert!(!server.rescan.as_ref().unwrap().failing);
        // Rescanned on the pass, once its period is up.
        write_proc(proc.path(), &[(0, "Intel")]);
        assert!(!server.pass().unwrap());
        assert_eq!(names(&server).len(), 2, "not before its period");
        server.rescan.as_mut().unwrap().last -= RESCAN_PERIOD;
        assert!(!server.pass().unwrap());
        assert_eq!(names(&server).len(), 1);
        std::fs::write(proc.path().join("pcm"), "").unwrap();
        server.rescan.as_mut().unwrap().last -= RESCAN_PERIOD;
        assert!(server.pass().unwrap(), "no output is left");
        server.shutdown();
    }

    /// A chosen headset unplugged and replugged while nothing plays: the
    /// device finds the loss first and falls back, the table then drops it,
    /// and it comes back. However often, the daemon plays on, as the
    /// table's drop resets the count of fallbacks without a frame.
    #[test]
    fn replugging_an_idle_chosen_output_never_runs_the_fallbacks_down() {
        let (mut server, path, proc) =
            hotplug_server("hotplug-replug", &[(0, "Intel"), (1, "Device")]);
        let mut controller = UnixStream::connect(&path).unwrap();
        controller.write_all(&auth_packet()).unwrap();
        controller
            .write_all(&set_default(2, Some("device-0")))
            .unwrap();
        passes(&mut server, 2);
        assert_eq!(server.mixer.outputs().active().name, "device-0");
        for round in 0..4 {
            assert!(
                server.fall_back(),
                "round {round}: the device finds the loss"
            );
            assert_eq!(server.mixer.outputs().active().name, "intel-0");
            write_proc(proc.path(), &[(0, "Intel")]);
            assert!(!server.rescan_outputs());
            write_proc(proc.path(), &[(0, "Intel"), (1, "Device")]);
            assert!(!server.rescan_outputs());
            assert_eq!(
                server.mixer.outputs().active().name,
                "device-0",
                "round {round}: chosen, it came back"
            );
        }
        server.shutdown();
    }

    #[test]
    fn shutdown_refusal_preserves_the_last_saved_state() {
        let dir = td_fs::TempDir::new("audio-shutdown-memory").unwrap();
        let path = dir.path().join("state");
        let (server, _) = server_with_outputs("shutdown-memory", &[(0, "pch-0", "Analog")]);
        let previous = server
            .mixer
            .outputs()
            .state_text(&crate::UNLIMITED)
            .unwrap();
        std::fs::write(&path, &previous).unwrap();
        let saver = crate::state::Saver::spawn(&crate::UNLIMITED, path.clone()).unwrap();
        let mut server = server.keeping_state(saver);
        server.mixer.outputs_mut().set_volume(0, 7);
        server.admission = crate::allocation::Alloc::new(0);
        server.shutdown();
        assert_eq!(std::fs::read_to_string(path).unwrap(), previous);
    }

    /// A change is written once it is two seconds old, not before, and
    /// whatever is unwritten as the daemon stops is written then.
    #[test]
    fn what_the_human_sets_is_written_after_a_pause_and_at_the_end() {
        let dir = td_fs::TempDir::new("td-audio-keeping").unwrap();
        let path = dir.path().join("state");
        let (server, _socket) = server_with_outputs(
            "keeping",
            &[(0, "pch-0", "ALC892 Analog"), (1, "device-0", "USB Audio")],
        );
        let saver = crate::state::Saver::spawn(&crate::UNLIMITED, path.clone()).unwrap();
        let mut server = server.keeping_state(saver);
        let unsaved = |server: &Server<MemorySink>| server.state.as_ref().unwrap().unsaved;
        let age = |server: &mut Server<MemorySink>, first: Duration, last: Duration| {
            if let Some(keeping) = server.state.as_mut() {
                keeping.unsaved = keeping
                    .unsaved
                    .map(|(a, b)| (a.checked_sub(first).unwrap(), b.checked_sub(last).unwrap()));
            }
        };
        passes(&mut server, 1);
        assert!(unsaved(&server).is_none());
        server.mixer.outputs_mut().set_volume(1, 100);
        passes(&mut server, 2);
        assert!(unsaved(&server).is_some());
        std::thread::sleep(Duration::from_millis(50));
        assert!(!path.exists(), "not before the pause");
        age(&mut server, Duration::ZERO, crate::state::SAVE_AFTER);
        server.admission = crate::allocation::Alloc::new(0);
        server.keep_state();
        server.admission = crate::allocation::Alloc::UNLIMITED;
        assert!(unsaved(&server).is_some());
        assert!(!path.exists());
        // Another change restarts the pause, but not the clock on the first.
        let (first, last) = unsaved(&server).unwrap();
        server.mixer.outputs_mut().set_muted(1, true);
        passes(&mut server, 1);
        let (still_first, later) = unsaved(&server).unwrap();
        assert!(still_first == first && later > last);
        // Changes that never pause are written once the first is old.
        age(&mut server, crate::state::SAVE_AT_MOST, Duration::ZERO);
        server.mixer.outputs_mut().set_volume(1, 101);
        passes(&mut server, 1);
        assert!(unsaved(&server).is_none(), "written at the most");
        server.mixer.outputs_mut().set_volume(1, 100);
        passes(&mut server, 1);
        age(&mut server, Duration::ZERO, crate::state::SAVE_AFTER);
        passes(&mut server, 1);
        // Taken, or, were the writer still on the last, held for it.
        let generation = server.mixer.outputs().generation();
        let keeping = server.state.as_ref().unwrap();
        assert!(
            keeping.unsaved.is_none()
                || keeping
                    .pending
                    .as_ref()
                    .is_some_and(|(of, _)| *of == generation),
            "taken or held"
        );
        let written = server
            .mixer
            .outputs()
            .state_text(&crate::UNLIMITED)
            .unwrap();
        // The next change, inside its pause, waits for the end.
        server.mixer.outputs_mut().set_volume(0, 7);
        passes(&mut server, 1);
        let last = server
            .mixer
            .outputs()
            .state_text(&crate::UNLIMITED)
            .unwrap();
        assert_ne!(last, written);
        server.shutdown();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), last);
        assert_eq!(
            crate::state::load(&crate::UNLIMITED, &path)
                .unwrap()
                .unwrap()
                .levels
                .len(),
            2,
            "both outputs' levels"
        );
    }
}
