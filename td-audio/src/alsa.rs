//! The ALSA PCM back end: one device, opened, configured, and written to.
//!
//! applications/audio.md#reaching-the-hardware's shape, in order. Discovery has already turned
//! `/proc/asound/pcm` into a card and device number; this module opens the node those name, asks
//! `SNDRV_PCM_IOCTL_INFO` whether the kernel agrees about what was opened, refines a hardware
//! configuration instead of asserting one, commits it, READS BACK what was actually chosen, and
//! refuses to serve a stream the device did not take.
//!
//! The last step is the one that is easy to skip and expensive to skip: nothing
//! observable distinguishes a mask the kernel narrowed from one it honoured
//! until the pitch is wrong. A card that quietly gives 44100 where 48000 was
//! asked plays everything 8.8% sharp and reports success.

use crate::card::Card;
use crate::device::{Kind, Microphone, Microphones, Playback};
use crate::pcm::{
    boundary_for, Format, HwParamsExt, Identity, Interval, Mask, PcmInfoExt, Range, SwParamsExt,
    ACCESS_RW_INTERLEAVED, STREAM_CAPTURE, STREAM_PLAYBACK, SUBFORMAT_STD,
};
use crate::sink::{AudioSink, Spec, Wait};
use crate::sys::{self, HwParams, PcmInfo, Ready, SwParams};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

/// `O_NONBLOCK`. The daemon has clients to serve, so it never parks inside a
/// transfer: `poll(2)` is the wait, and `WRITEI_FRAMES` returns what fit.
const O_NONBLOCK: i32 = 0o4000;

/// `SNDRV_PROTOCOL_MAJOR` of the PCM interface this crate is written against.
///
/// The minor and subminor are deliberately NOT pinned: the kernel bumps them for
/// additive changes, and refusing those would make every kernel bump an audio
/// outage. A major bump is a different interface, and this daemon is not written
/// for it.
const PCM_PROTOCOL_MAJOR: u32 = 2;

/// What to ask the device for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub format: Format,
    pub rate: u32,
    pub channels: u32,
    /// The transfer granularity to aim for. The device gets the final say and
    /// the result is read back.
    pub period_frames: u32,
    /// How many periods the ring should hold. Two is the minimum that can play
    /// while the writer fills; eight is the default, which at 1024-frame
    /// periods is about 170 ms of slack at 48 kHz. That exceeds the event
    /// loop's 100 ms timer backstop, so one timer-length scheduling pause does
    /// not consume the complete ring.
    pub periods: u32,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            format: Format::S16,
            rate: crate::sink::RATE,
            channels: crate::sink::CHANNELS,
            period_frames: 1024,
            periods: 8,
        }
    }
}

/// What a microphone delivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shape {
    pub format: Format,
    pub channels: u32,
    pub rate: u32,
}

/// The rates a microphone is asked for, in order. 48 kHz leads because a
/// clip's 16 kHz divides it.
const CAPTURE_RATES: &[u32] = &[48_000, 96_000, 44_100, 32_000, 16_000];
const CAPTURE_FORMATS: &[Format] = &[Format::S16, Format::S32, Format::S24Packed];
const CAPTURE_CHANNELS: &[u32] = &[2, 1];
/// A recording's ring: as long as playback's, in four periods, which is the
/// one count AMD's digital microphones take.
const CAPTURE_PERIOD_FRAMES: u32 = 2048;
const CAPTURE_PERIODS: u32 = 4;

/// The first shape a recording can use that `offers` accepts. An error is a
/// device that did not answer, not one that offers something else.
fn choose_shape(mut offers: impl FnMut(Request) -> io::Result<bool>) -> io::Result<Request> {
    for &rate in CAPTURE_RATES {
        for &format in CAPTURE_FORMATS {
            for &channels in CAPTURE_CHANNELS {
                let request = Request {
                    format,
                    rate,
                    channels,
                    period_frames: CAPTURE_PERIOD_FRAMES,
                    periods: CAPTURE_PERIODS,
                };
                if offers(request)? {
                    return Ok(request);
                }
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the microphone offers no format this daemon records",
    ))
}

/// Open the first of `found` that opens, in the order a recording prefers
/// them (applications/audio.md#reaching-the-hardware, "Which microphone").
/// Opening one powers it; dropping the file stops it.
pub(crate) fn microphone(found: &Microphones, playing: Option<u32>) -> io::Result<(File, Shape)> {
    let order = found.preferred(playing, |card| {
        crate::card::microphone_plugged(card).unwrap_or(false)
    });
    first_microphone(&order, open_microphone, &mut io::stderr())
}

fn first_microphone<T>(
    order: &Microphones,
    open: impl Fn(Microphone) -> io::Result<T>,
    err: &mut dyn Write,
) -> io::Result<T> {
    let mut failed = io::Error::from(io::ErrorKind::NotFound);
    for microphone in order.iter() {
        match open(microphone) {
            Ok(opened) => {
                let _ = writeln!(err, "td-audio: recording from {microphone}");
                return Ok(opened);
            }
            Err(error) => {
                let _ = writeln!(err, "td-audio: {microphone} would not open: {error}");
                failed = error;
            }
        }
    }
    Err(failed)
}

/// Open only the capture half of a card, in a shape it offers, recording.
fn open_microphone(microphone: Microphone) -> io::Result<(File, Shape)> {
    let Microphone { card, device, kind } = microphone;
    let mut buffer = [0; 64];
    let path =
        crate::allocation::format_into(&mut buffer, format_args!("/dev/snd/pcmC{card}D{device}c"))
            .map_err(|_| io::ErrorKind::InvalidInput)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)?;
    let fd = file.as_raw_fd();
    let mut info = PcmInfo::zeroed();
    sys::info(fd, &mut info)?;
    let id = info.identity()?;
    if sys::pversion(fd)? >> 16 != PCM_PROTOCOL_MAJOR
        || id.stream != STREAM_CAPTURE
        || u32::try_from(id.card) != Ok(card)
        || id.device != device
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let request = choose_shape(|request| {
        let mut params = HwParams::zeroed();
        constrain(&mut params, request)?;
        match sys::hw_refine(fd, &mut params) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(false),
            Err(e) => Err(e),
        }
    })?;
    let chosen = configure(fd, request)?;
    // A codec boots its capture gain at the bottom, as it does its output
    // gain, and nobody else sets it. A USB microphone starts at its maker's
    // level, which is left alone.
    if kind != Kind::Usb {
        if let Err(error) = crate::card::set_capture_unity(card) {
            let _ = writeln!(
                io::stderr(),
                "td-audio: card {card} kept its capture gain: {error}"
            );
        }
    }
    sys::prepare(fd)?;
    sys::start(fd)?;
    Ok((
        file,
        Shape {
            format: request.format,
            channels: chosen.channels,
            rate: chosen.rate,
        },
    ))
}

/// A configured playback PCM.
pub struct AlsaSink {
    file: Option<File>,
    spec: Spec,
    identity: Identity,
    period_frames: u64,
    buffer_frames: u64,
    boundary: u64,
    fifo_frames: u64,
    started: bool,
    batch: bool,
    period_offset: u64,
    /// The frame size the DEVICE confirmed, not the one the spec repeats. This
    /// is what bounds every transfer.
    frame_bytes: sys::FrameBytes,
    /// The card the node is on, whose mixer `follow_mute` opens.
    card: u32,
    /// That mixer, once opened and set to unity.
    mixer: Option<Card>,
    /// The node is a display link's, whose card's jack is not its own.
    display: bool,
    /// The ports last read, kept when a read fails.
    ports: Option<crate::sink::Ports>,
}

impl AlsaSink {
    /// Open, verify, configure and prepare the device `playback` names.
    pub fn open(playback: &Playback, request: Request) -> io::Result<Self> {
        let node = playback.node();
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open(&node)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", node.display())))?;
        let fd = file.as_raw_fd();

        let version = sys::pversion(fd)?;
        let major = version >> 16;
        if major != PCM_PROTOCOL_MAJOR {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "{}: PCM protocol {}.{}.{} — this daemon is written for major {PCM_PROTOCOL_MAJOR}",
                    node.display(),
                    major,
                    (version >> 8) & 0xff,
                    version & 0xff
                ),
            ));
        }

        let identity = confirm_identity(fd, playback)?;
        let chosen = configure(fd, request)?;
        let spec = Spec {
            rate: chosen.rate,
            channels: chosen.channels,
            frame_bytes: chosen.frame_bytes.get(),
        };

        let boundary = boundary_for(chosen.buffer_frames);
        let mut sw = SwParams::zeroed();
        sw.set_playback(
            version,
            chosen.period_frames,
            chosen.buffer_frames,
            boundary,
        )?;
        sys::sw_params(fd, &mut sw)?;
        let kernel_boundary = sw.boundary()?;
        if kernel_boundary != boundary {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{}: the kernel's ring boundary is {kernel_boundary}, not the {boundary} \
                     this daemon computed for a {}-frame buffer — start_threshold would not \
                     mean 'never start by yourself'",
                    node.display(),
                    chosen.buffer_frames
                ),
            ));
        }

        sys::prepare(fd)?;
        Ok(Self {
            file: Some(file),
            spec,
            identity,
            period_frames: chosen.period_frames,
            buffer_frames: chosen.buffer_frames,
            boundary,
            fifo_frames: chosen.fifo_frames,
            started: false,
            batch: chosen.batch,
            period_offset: 0,
            frame_bytes: chosen.frame_bytes,
            card: playback.card,
            mixer: None,
            display: crate::device::is_display_link(playback),
            ports: None,
        })
    }

    fn fd(&self) -> io::Result<RawFd> {
        self.raw_fd()
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    /// What the kernel said this node is.
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The ring wrap point the kernel computed.
    ///
    /// Kept because `SwParams::set_playback` puts `start_threshold` here, which
    /// is what stops the device starting itself. Nothing in this daemon wraps
    /// an index at it: the mixer's positions are `u64` frame counts that never
    /// reach a wrap, and the Pulse indexes are derived from those.
    pub fn boundary(&self) -> u64 {
        self.boundary
    }

    /// The device's own FIFO depth in frames, as `hw_params` reported it.
    ///
    /// This is the configured capacity, useful in the diagnostic printed by
    /// `play`; it is not added to `SNDRV_PCM_IOCTL_DELAY`, whose ALSA contract
    /// already reports the overall frames until playback reaches the DAC.
    pub fn fifo_frames(&self) -> u64 {
        self.fifo_frames
    }
}

/// Ask the kernel what it just opened, and refuse if it is not what discovery
/// promised.
///
/// applications/audio.md#reaching-the-hardware: `INFO` is not optional once discovery reads
/// `/proc/asound/pcm`, because a daemon that skips it is trusting a path string on a real machine.
fn confirm_identity(fd: RawFd, playback: &Playback) -> io::Result<Identity> {
    let mut info = PcmInfo::zeroed();
    sys::info(fd, &mut info)?;
    let identity = info.identity()?;
    if identity.stream != STREAM_PLAYBACK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "card {} device {} opened as stream {} — not playback",
                playback.card, playback.device, identity.stream
            ),
        ));
    }
    if identity.card != i32::try_from(playback.card).unwrap_or(i32::MAX)
        || identity.device != playback.device
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is card {} device {}, but /proc/asound/pcm named card {} device {}",
                playback.node().display(),
                identity.card,
                identity.device,
                playback.card,
                playback.device
            ),
        ));
    }
    Ok(identity)
}

/// What the device settled on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Chosen {
    rate: u32,
    channels: u32,
    frame_bytes: sys::FrameBytes,
    period_frames: u64,
    buffer_frames: u64,
    fifo_frames: u64,
    batch: bool,
}

/// Fill a parameter block with the constraints that are not negotiable.
///
/// Access, format, subformat, channels and rate: a device that cannot do these
/// is a device this daemon declines, because resampling and format conversion
/// belong in the mixer where every stream shares one code path, not in a
/// per-card special case.
fn constrain(params: &mut HwParams, request: Request) -> io::Result<()> {
    params.set_any()?;
    params.set_mask(Mask::Access, ACCESS_RW_INTERLEAVED)?;
    params.set_mask(Mask::Format, request.format.code())?;
    params.set_mask(Mask::Subformat, SUBFORMAT_STD)?;
    params.set_interval(Interval::Channels, request.channels)?;
    params.set_interval(Interval::Rate, request.rate)?;
    Ok(())
}

/// Pick a period and buffer size out of what the device said it can do.
///
/// Separated from the ioctls because this is where an arithmetic mistake hides:
/// a buffer that is not a whole number of periods gives a short final transfer
/// every wrap, and a buffer of one period cannot play while the writer fills.
fn choose_sizes(
    period_range: Range,
    buffer_range: Range,
    request: Request,
) -> io::Result<(u32, u32)> {
    let unsatisfiable = |what: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the device admits no {what} at all"),
        )
    };
    let period_low = period_range
        .lowest()
        .ok_or_else(|| unsatisfiable("period size"))?;
    let period_high = period_range
        .highest()
        .ok_or_else(|| unsatisfiable("period size"))?;
    let buffer_low = buffer_range
        .lowest()
        .ok_or_else(|| unsatisfiable("buffer size"))?;
    let buffer_high = buffer_range
        .highest()
        .ok_or_else(|| unsatisfiable("buffer size"))?;

    let periods = request.periods.max(2);
    // The period must also be small enough that `periods` of them fit.
    let period_ceiling = period_high.min(buffer_high / periods.max(1));

    if period_ceiling < period_low {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "no period size in [{period_low}, {period_high}] leaves room for {periods} \
                 periods inside a buffer of at most {buffer_high} frames"
            ),
        ));
    }
    let period = request.period_frames.clamp(period_low, period_ceiling);
    // A ZERO period is not caught by the range check above: a refined interval
    // whose minimum is 0 makes `period_low` 0 too, so `period_ceiling <
    // period_low` is `0 < 0` and false, and `clamp` then answers 0. Both bounds
    // are ioctl readback, which is exactly the untrusted input AGENTS.md means,
    // and the division below is where it lands.
    if period == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the device refined the period size to a range starting at zero                  ([{period_low}, {period_high}] against a buffer of at most                  {buffer_high} frames), and a zero-frame period is not a transfer size"
            ),
        ));
    }

    // Whole periods only, never fewer than two, and inside what the device
    // admits at both ends.
    let wanted = period.saturating_mul(periods);
    let capped = wanted.min(buffer_high);
    let whole = (capped / period).max(2);
    let buffer = period.saturating_mul(whole);
    if buffer < buffer_low || buffer > buffer_high {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "a whole number of {period}-frame periods cannot land inside the device's \
                 buffer range [{buffer_low}, {buffer_high}]"
            ),
        ));
    }
    Ok((period, buffer))
}

/// Refine, commit, and read back.
fn configure(fd: RawFd, request: Request) -> io::Result<Chosen> {
    let mut params = HwParams::zeroed();
    constrain(&mut params, request)?;
    sys::hw_refine(fd, &mut params).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "the device cannot do {} Hz {}-channel {} interleaved: {e}",
                request.rate,
                request.channels,
                request.format.name()
            ),
        )
    })?;
    let sizes = choose_sizes(
        params.interval(Interval::PeriodSize)?,
        params.interval(Interval::BufferSize)?,
        request,
    );

    // Two attempts, each from a fresh block: the sizes this daemon chose, then
    // the period alone. The refined ranges are a per-parameter answer, so a pair
    // drawn from them can still be jointly unsatisfiable on a card with a
    // coupled constraint — which is a reason to fall back, not a reason to fail.
    // When `sizes` could not be chosen at all there is nothing to drop, so the
    // second attempt repeats the first; the retry costs one ioctl and keeps the
    // no-sizes path from needing a shape of its own.
    //
    // There is deliberately no third rung leaving the sizes entirely open.
    // `snd_pcm_hw_params_choose` narrows ACCESS, FORMAT, SUBFORMAT, CHANNELS,
    // RATE, PERIOD_TIME, BUFFER_SIZE and TICK_TIME to single values in place —
    // but NOT PERIOD_SIZE. A rung that left it a two-value interval would have
    // its configuration COMMITTED by the kernel and then rejected by
    // `require_exact` here, which is the worst of both: the device configured,
    // and this daemon saying it is not. So the period is pinned on every rung
    // that has one, and a rung that pinned nothing else would be a repeat of
    // the one above it.
    let mut last = None;
    for attempt in 0..2 {
        let mut params = HwParams::zeroed();
        constrain(&mut params, request)?;
        match (attempt, &sizes) {
            (0, Ok((period, buffer))) => {
                params.set_interval(Interval::PeriodSize, *period)?;
                params.set_interval(Interval::BufferSize, *buffer)?;
            }
            (1, Ok((period, _))) => {
                params.set_interval(Interval::PeriodSize, *period)?;
            }
            _ => {}
        }
        match sys::hw_params(fd, &mut params) {
            Ok(()) => return readback(&params, request),
            Err(e) => last = Some(e),
        }
    }
    let reason = match last {
        Some(e) => e,
        None => io::Error::other("no configuration was attempted"),
    };
    Err(io::Error::new(
        reason.kind(),
        match sizes {
            Ok((period, buffer)) => format!(
                "the device refused every configuration, last {period}-frame periods in a \
                 {buffer}-frame buffer: {reason}"
            ),
            Err(why) => format!("the device refused every configuration ({why}): {reason}"),
        },
    ))
}

/// What applications/audio.md#reaching-the-hardware calls "then read back".
fn readback(params: &HwParams, request: Request) -> io::Result<Chosen> {
    let refused = |what: String| io::Error::new(io::ErrorKind::InvalidData, what);

    let access = params.mask_exact(Mask::Access)?;
    if access != Some(ACCESS_RW_INTERLEAVED) {
        return Err(refused(format!(
            "the device chose access mode {access:?}, not RW_INTERLEAVED — every transfer \
             below assumes interleaved write ioctls"
        )));
    }
    let format = params.mask_exact(Mask::Format)?;
    if format != Some(request.format.code()) {
        return Err(refused(format!(
            "the device chose sample format {format:?}, not {}",
            request.format.name()
        )));
    }
    let subformat = params.mask_exact(Mask::Subformat)?;
    if subformat != Some(SUBFORMAT_STD) {
        return Err(refused(format!(
            "the device chose sample subformat {subformat:?}, not STD"
        )));
    }
    let channels = params.require_exact(Interval::Channels)?;
    if channels != request.channels {
        return Err(refused(format!(
            "the device chose {channels} channels, not the {} asked for",
            request.channels
        )));
    }
    let rate = params.require_exact(Interval::Rate)?;
    if rate != request.rate {
        return Err(refused(format!(
            "the device chose {rate} Hz, not the {} Hz asked for — everything would play at \
             the wrong pitch",
            request.rate
        )));
    }
    let frame_bits = params.require_exact(Interval::FrameBits)?;
    let sample_bits = params.require_exact(Interval::SampleBits)?;
    let wanted_bits = request.format.bytes() as u32 * 8;
    if sample_bits != wanted_bits || frame_bits != channels.saturating_mul(wanted_bits) {
        return Err(refused(format!(
            "the device chose {sample_bits}-bit samples in {frame_bits}-bit frames, which is \
             not {channels}-channel {}",
            request.format.name()
        )));
    }
    let frame_bytes = sys::FrameBytes::from_frame_bits(frame_bits).ok_or_else(|| {
        refused(format!(
            "the device chose {frame_bits}-bit frames, which is not a whole number of bytes"
        ))
    })?;
    let period_frames = u64::from(params.require_exact(Interval::PeriodSize)?);
    let buffer_frames = u64::from(params.require_exact(Interval::BufferSize)?);
    if period_frames == 0 || buffer_frames < period_frames.saturating_mul(2) {
        return Err(refused(format!(
            "the device chose a {buffer_frames}-frame buffer for {period_frames}-frame \
             periods, which cannot play one period while the writer fills another"
        )));
    }
    let max_buffer_frames = u64::from(rate).saturating_mul(MAX_BUFFER_MS) / 1_000;
    if buffer_frames > max_buffer_frames {
        return Err(refused(format!(
            "the device chose a {buffer_frames}-frame buffer, exceeding the bounded \
             {MAX_BUFFER_MS} ms drain window ({max_buffer_frames} frames at {rate} Hz)"
        )));
    }
    Ok(Chosen {
        rate,
        channels,
        frame_bytes,
        period_frames,
        buffer_frames,
        fifo_frames: params.fifo_size()?,
        batch: params.batch()?,
    })
}

/// Largest device ring admitted by readback. The fixed drain deadline below is
/// deliberately longer, so every accepted ring gets one complete playback
/// interval plus scheduler margin before the daemon reports a wedged device.
const MAX_BUFFER_MS: u64 = 1_000;

/// Absolute monotonic device-drain deadline, longer than `MAX_BUFFER_MS`.
const DRAIN_TIMEOUT_MS: u64 = 1_280;

/// How long one of those waits blocks.
const DRAIN_WAIT_MS: i32 = 20;

/// ALSA's signed delay is zero once a driver reports playback past its data.
fn playback_delay(frames: i64) -> u64 {
    u64::try_from(frames).unwrap_or(0)
}

/// Wait for an asynchronous nonblocking drain, with a hard deadline.
fn wait_for_drain(
    delay: impl FnMut() -> io::Result<u64>,
    wait: impl FnMut(i32) -> io::Result<sys::Ready>,
) -> io::Result<()> {
    wait_for_drain_bounded(
        Duration::from_millis(DRAIN_TIMEOUT_MS),
        Duration::from_millis(DRAIN_WAIT_MS as u64),
        delay,
        wait,
    )
}

fn wait_for_drain_bounded(
    timeout: Duration,
    cadence: Duration,
    mut delay: impl FnMut() -> io::Result<u64>,
    mut wait: impl FnMut(i32) -> io::Result<sys::Ready>,
) -> io::Result<()> {
    let began = Instant::now();
    loop {
        // A failed DELAY is not an empty device. Poll still has the chance to
        // report that an asynchronous drain stopped or the node disappeared.
        if let Ok(0) = delay() {
            return Ok(());
        }
        let remaining = timeout.saturating_sub(began.elapsed());
        if remaining.is_zero() {
            break;
        }
        let slice = remaining.min(cadence);
        let wait_ms = i32::try_from(slice.as_millis().max(1)).unwrap_or(i32::MAX);
        let wait_began = Instant::now();
        match wait(wait_ms)? {
            sys::Ready::Broken => match delay() {
                Ok(0) => return Ok(()),
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "the playback device underrun while draining",
                    ));
                }
                Err(error) => return Err(error),
            },
            sys::Ready::Gone => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "the playback device disappeared while draining",
                ));
            }
            sys::Ready::Writable | sys::Ready::Timeout => {}
        }
        // A draining PCM may remain level-writable while its playhead advances.
        // An immediate POLLOUT therefore is not a progress clock. Pace that
        // case to the same monotonic cadence instead of spending the whole
        // deadline as a tight loop and dropping a still-playing ring.
        let spent = wait_began.elapsed();
        if spent < slice {
            std::thread::sleep(slice - spent);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "the playback device did not drain within the bounded wait",
    ))
}

// After nonblocking DRAIN, SETUP makes DELAY return EBADFD. Confirm
// SETUP with DROP: it succeeds there and refuses OPEN and DISCONNECTED.
// XRUN and SUSPENDED have distinct DELAY errors which must be preserved.
fn completed_drain(waited: io::Result<()>, dropped: io::Result<()>) -> io::Result<()> {
    const EBADFD: i32 = 77;
    match waited {
        Err(e) if e.raw_os_error() == Some(EBADFD) => dropped,
        other => other.and(dropped),
    }
}

impl AudioSink for AlsaSink {
    fn release_pcm(&mut self) {
        self.file = None;
        self.started = false;
        self.period_offset = 0;
    }

    fn retain_controls(&mut self, previous: &mut Self) {
        if self.card == previous.card {
            self.mixer = previous.mixer.take();
            self.ports = previous.ports;
        }
    }

    fn spec(&self) -> Spec {
        self.spec
    }

    fn device_delay(&mut self) -> io::Result<u64> {
        let frames = sys::delay(self.fd()?)?;
        // A negative delay is what some drivers report once a stream has run
        // past its own data. It is not a count of anything that is still to be
        // heard, so it contributes zero rather than being reinterpreted as a
        // large unsigned number. DELAY already includes the hardware path;
        // adding the configured FIFO capacity would count it twice and would
        // claim a full FIFO even when it is empty.
        Ok(playback_delay(frames))
    }

    fn wait(&mut self, timeout_ms: i32) -> io::Result<Wait> {
        Ok(match sys::poll_writable(self.fd()?, timeout_ms)? {
            Ready::Timeout => Wait::Timeout,
            Ready::Writable => Wait::Writable,
            Ready::Broken => Wait::Underrun,
            Ready::Gone => Wait::Gone,
        })
    }

    fn write(&mut self, pcm: &[u8]) -> io::Result<usize> {
        let frames = pcm.len() / self.spec.frame_bytes.max(1);
        if frames == 0 {
            return Ok(0);
        }
        match sys::writei(self.fd()?, self.frame_bytes, pcm, frames) {
            Ok(accepted) => {
                self.period_offset = (self.period_offset + accepted as u64) % self.period_frames;
                Ok(accepted)
            }
            // A non-blocking transfer with a full ring is backpressure, not an
            // error: the caller keeps the frames and offers them again.
            Err(e) if e.raw_os_error() == Some(sys::EAGAIN) => Ok(0),
            Err(e) => Err(e),
        }
    }

    fn is_running(&self) -> bool {
        self.started
    }

    /// The card's mixer is opened the first time, and its gains set to unity
    /// then; a gain that will not take does not keep the switches from
    /// following. A card that will not open is opened again on the next call.
    fn follow_mute(&mut self, muted: bool) -> io::Result<()> {
        let primed = match self.mixer {
            Some(_) => Ok(()),
            None => {
                let mut card = Card::open(self.card)?;
                let primed = card.unity();
                self.mixer = Some(card);
                primed
            }
        };
        let switched = match self.mixer.as_mut() {
            Some(card) => card.set_muted(muted),
            None => Ok(()),
        };
        primed.and(switched)
    }

    /// The open card's jacks, for an output that is not a display link: an
    /// HDMI PCM on a card that also holds the analog codec does not play on
    /// its jack. A read that fails keeps the last ports, so a passing
    /// failure is no change.
    fn ports(&mut self) -> Option<crate::sink::Ports> {
        if self.display {
            return None;
        }
        if let Ok(read) = self.mixer.as_ref()?.ports() {
            self.ports = read;
        }
        self.ports
    }

    /// The PCM's own descriptor, so the daemon can wait on the device and its
    /// clients in one `poll(2)`.
    fn raw_fd(&self) -> Option<RawFd> {
        self.file.as_ref().map(AsRawFd::as_raw_fd)
    }

    fn start(&mut self) -> io::Result<()> {
        sys::start(self.fd()?)?;
        self.started = true;
        Ok(())
    }

    fn stop(&mut self) -> io::Result<()> {
        if self.file.is_none() {
            return Ok(());
        }
        sys::drop_pcm(self.fd()?)?;
        self.period_offset = 0;
        self.started = false;
        Ok(())
    }

    /// Play out what is queued, then stop.
    ///
    /// On a non-blocking descriptor the ioctl starts the drain and returns
    /// `EAGAIN`; the wait is ours. `DELAY` reaching zero proves completion.
    /// `POLLERR` gets one final delay read but remains an underrun otherwise,
    /// and `POLLHUP` is device loss. The absolute deadline stops a card that
    /// no longer consumes from hanging shutdown.
    fn drain(&mut self) -> io::Result<()> {
        match sys::drain(self.fd()?)? {
            sys::Draining::Finished => {}
            sys::Draining::Started => {
                let fd = self.fd()?;
                let waited = wait_for_drain(
                    || sys::delay(fd).map(playback_delay),
                    |timeout| sys::poll_writable(fd, timeout),
                );
                // DROP is cleanup, not success: a timeout still discards the
                // wedged tail, but it remains a timeout to the caller.
                let dropped = sys::drop_pcm(fd);
                completed_drain(waited, dropped)?;
            }
        }
        self.period_offset = 0;
        self.started = false;
        Ok(())
    }

    fn recover(&mut self) -> io::Result<()> {
        sys::prepare(self.fd()?)?;
        self.period_offset = 0;
        self.started = false;
        Ok(())
    }

    fn buffer_frames(&self) -> u64 {
        self.buffer_frames
    }

    fn frames_to_period_end(&self) -> u64 {
        if self.batch && self.period_offset > 0 {
            self.period_frames - self.period_offset
        } else {
            0
        }
    }

    fn period_frames(&self) -> u64 {
        self.period_frames
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::pcm::HwParamsExt;

    /// A microphone is taken in what it offers: AMD's PDM only 32-bit
    /// stereo at 48 kHz, a simple USB one 16-bit mono at 44.1 kHz.
    #[test]
    fn a_microphone_is_taken_in_the_shape_it_offers() {
        let of = |r: Request| (r.format, r.channels, r.rate);
        for only in [
            (Format::S32, 2, 48_000),
            (Format::S16, 1, 44_100),
            (Format::S24Packed, 1, 96_000),
        ] {
            let chosen = choose_shape(|request| Ok(of(request) == only)).unwrap();
            assert_eq!(of(chosen), only);
        }
        let any = choose_shape(|_| Ok(true)).unwrap();
        assert_eq!(of(any), (Format::S16, 2, 48_000));
        let none = choose_shape(|_| Ok(false)).unwrap_err();
        assert_eq!(none.kind(), io::ErrorKind::Unsupported);
        // A device that went away is not asked again.
        let mut asked = 0;
        let gone = choose_shape(|_| {
            asked += 1;
            Err(io::Error::from_raw_os_error(19))
        });
        assert_eq!(gone.unwrap_err().raw_os_error(), Some(19));
        assert_eq!(asked, 1);
    }

    /// AMD's PDM takes exactly four periods of 512 to 1024 frames
    /// (`acp63_pdm_hardware_capture`): the longest ring it has is asked for,
    /// and a codec's stays playback's.
    #[test]
    fn a_microphone_gets_the_longest_ring_it_offers() {
        let request = choose_shape(|_| Ok(true)).unwrap();
        let sizes = choose_sizes(open(512, 1024), open(2048, 4096), request).unwrap();
        assert_eq!(sizes, (1024, 4096));
        let sizes = choose_sizes(open(64, 8192), open(128, 65536), request).unwrap();
        assert_eq!(sizes, (2048, 8192));
    }

    /// A preferred microphone that will not open gives way to the next, and
    /// says so; with none left its error is the answer.
    #[test]
    fn the_first_microphone_that_opens_records() {
        let found = Microphones::of([3, 4].map(|card| Microphone {
            card,
            device: 0,
            kind: Kind::Internal,
        }));
        let mut err = Vec::new();
        let busy = |microphone: Microphone| match microphone.card {
            3 => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            card => Ok(card),
        };
        assert_eq!(first_microphone(&found, busy, &mut err).unwrap(), 4);
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("card 3 device 0 (internal microphone) would not open"));
        assert!(err.contains("recording from card 4 device 0"), "{err}");
        let none: io::Result<()> = first_microphone(
            &found,
            |_| Err(io::ErrorKind::PermissionDenied.into()),
            &mut Vec::new(),
        );
        assert_eq!(none.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let empty = first_microphone(&Microphones::default(), busy, &mut Vec::new());
        assert_eq!(empty.unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn idle_release_drops_the_poll_fd_and_keeps_jack_state_on_reopen() {
        let root = td_fs::TempDir::new("audio-pcm").unwrap();
        let sink = || AlsaSink {
            file: Some(File::open(root.path()).unwrap()),
            spec: Spec::fixed(),
            identity: Identity {
                card: 2,
                device: 0,
                subdevice: 0,
                stream: 0,
                id: "ALC257 Analog".into(),
                name: "ALC257 Analog".into(),
            },
            period_frames: 1024,
            buffer_frames: 8192,
            boundary: boundary_for(8192),
            fifo_frames: 0,
            started: false,
            batch: false,
            period_offset: 0,
            frame_bytes: sys::FrameBytes::from_frame_bits(32).unwrap(),
            card: 2,
            mixer: None,
            display: false,
            ports: None,
        };
        let mut old = sink();
        let ports = Some(crate::sink::Ports {
            speakers: true,
            headphones: false,
        });
        old.ports = ports;
        assert!(old.raw_fd().is_some());
        old.release_pcm();
        assert!(old.raw_fd().is_none());
        assert!(old.stop().is_ok());
        let mut new = sink();
        new.retain_controls(&mut old);
        assert_eq!(new.ports, ports);
        assert!(new.raw_fd().is_some());
    }

    #[test]
    fn setup_after_async_drain_requires_a_successful_drop() {
        let bad_state = || io::Error::from_raw_os_error(77);
        assert!(completed_drain(Err(bad_state()), Ok(())).is_ok());
        assert!(completed_drain(Err(bad_state()), Err(bad_state())).is_err());
        assert!(completed_drain(Err(io::Error::from_raw_os_error(sys::EPIPE)), Ok(())).is_err());
    }

    #[test]
    fn a_negative_device_delay_is_zero_not_an_unsigned_latency() {
        assert_eq!(playback_delay(1024), 1024);
        assert_eq!(playback_delay(-1), 0);
    }

    #[test]
    fn a_wedged_drain_is_cleaned_up_but_not_reported_as_success() {
        let mut passes = 0u32;
        let error = wait_for_drain_bounded(
            Duration::from_millis(5),
            Duration::from_millis(1),
            || Ok(1),
            |_| {
                passes = passes.saturating_add(1);
                Ok(sys::Ready::Timeout)
            },
        )
        .unwrap_err();
        assert!(passes > 0);
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn immediate_writable_readiness_cannot_spend_the_deadline_early() {
        use std::cell::Cell;

        let reads = Cell::new(0u32);
        let began = Instant::now();
        wait_for_drain_bounded(
            Duration::from_millis(20),
            Duration::from_millis(2),
            || {
                let read = reads.get().saturating_add(1);
                reads.set(read);
                Ok(u64::from(read < 4))
            },
            |_| Ok(sys::Ready::Writable),
        )
        .unwrap();
        assert!(began.elapsed() >= Duration::from_millis(4));
    }

    #[test]
    fn an_underrun_or_lost_device_is_not_a_successful_drain() {
        let mut delay_reads = [1u64, 1].into_iter();
        let broken = wait_for_drain(
            || Ok(delay_reads.next().unwrap_or(1)),
            |_| Ok(sys::Ready::Broken),
        )
        .unwrap_err();
        assert_eq!(broken.kind(), io::ErrorKind::BrokenPipe);

        let gone = wait_for_drain(|| Ok(1), |_| Ok(sys::Ready::Gone)).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::BrokenPipe);
    }

    fn open(min: u32, max: u32) -> Range {
        Range {
            min,
            max,
            openmin: false,
            openmax: false,
            integer: true,
            empty: false,
        }
    }

    #[test]
    fn the_constraints_narrow_exactly_the_non_negotiable_parameters() {
        let mut params = HwParams::zeroed();
        constrain(&mut params, Request::default()).unwrap();
        assert_eq!(
            params.mask_exact(Mask::Access).unwrap(),
            Some(ACCESS_RW_INTERLEAVED)
        );
        assert_eq!(
            params.mask_exact(Mask::Format).unwrap(),
            Some(Format::S16.code())
        );
        assert_eq!(
            params.mask_exact(Mask::Subformat).unwrap(),
            Some(SUBFORMAT_STD)
        );
        assert_eq!(params.require_exact(Interval::Rate).unwrap(), 48000);
        assert_eq!(params.require_exact(Interval::Channels).unwrap(), 2);
        // Sizes are deliberately left open here: they come from the refinement.
        assert!(params.require_exact(Interval::PeriodSize).is_err());
        assert!(params.require_exact(Interval::BufferSize).is_err());
    }

    #[test]
    fn the_requested_sizes_survive_a_generous_device() {
        assert_eq!(Request::default().periods, 8);
        let (period, buffer) =
            choose_sizes(open(64, 8192), open(128, 65536), Request::default()).unwrap();
        assert_eq!(period, 1024);
        assert_eq!(buffer, 8192);
        assert_eq!(buffer % period, 0);
        assert!(
            u64::from(buffer).saturating_mul(1_000) / u64::from(crate::sink::RATE)
                > crate::serve::WAIT_MS as u64,
            "the default ring must outlast one event-loop timer backstop"
        );
    }

    /// A card that will not go as small as the request gets the request clamped
    /// up, and the buffer follows — this is the case that used to produce a
    /// buffer that was not a whole number of periods.
    #[test]
    fn a_coarse_device_still_gets_whole_periods() {
        let (period, buffer) =
            choose_sizes(open(2048, 8192), open(4096, 65536), Request::default()).unwrap();
        assert_eq!(period, 2048);
        assert_eq!(buffer, 16384);
        assert_eq!(buffer % period, 0);
        assert!(buffer / period >= 2);
    }

    /// A card with a small maximum buffer gets fewer periods rather than a
    /// buffer it cannot hold.
    #[test]
    fn a_small_buffer_reduces_the_period_count_not_the_alignment() {
        let (period, buffer) =
            choose_sizes(open(64, 8192), open(64, 2048), Request::default()).unwrap();
        assert!(buffer <= 2048);
        assert_eq!(buffer % period, 0);
        assert!(
            buffer / period >= 2,
            "one period cannot play while the writer fills"
        );
    }

    #[test]
    fn at_least_two_periods_even_when_one_was_asked_for() {
        let request = Request {
            periods: 1,
            ..Request::default()
        };
        let (period, buffer) = choose_sizes(open(64, 8192), open(64, 65536), request).unwrap();
        assert_eq!(buffer / period, 2);
    }

    #[test]
    fn an_unsatisfiable_device_is_refused_by_name() {
        let empty = Range {
            min: 0,
            max: 0,
            openmin: false,
            openmax: false,
            integer: true,
            empty: true,
        };
        let err = choose_sizes(empty, open(64, 65536), Request::default()).unwrap_err();
        assert!(err.to_string().contains("no period size"), "{err}");
        let err = choose_sizes(open(64, 8192), empty, Request::default()).unwrap_err();
        assert!(err.to_string().contains("no buffer size"), "{err}");
        // A device whose smallest period cannot fit twice into its largest
        // buffer is refused rather than served with a one-period ring.
        let err = choose_sizes(open(4096, 8192), open(64, 4096), Request::default()).unwrap_err();
        assert!(err.to_string().contains("leaves room for"), "{err}");
    }

    /// The readback is what applications/audio.md#reaching-the-hardware says it is: a device that
    /// narrowed a parameter to something other than what was asked is refused, and the diagnostic
    /// says which parameter and to what.
    #[test]
    fn a_device_that_changed_the_rate_is_refused() {
        let mut params = HwParams::zeroed();
        constrain(&mut params, Request::default()).unwrap();
        params.set_interval(Interval::Rate, 44100).unwrap();
        params.set_interval(Interval::SampleBits, 16).unwrap();
        params.set_interval(Interval::FrameBits, 32).unwrap();
        params.set_interval(Interval::PeriodSize, 1024).unwrap();
        params.set_interval(Interval::BufferSize, 4096).unwrap();
        let err = readback(&params, Request::default()).unwrap_err();
        assert!(err.to_string().contains("44100 Hz, not the 48000"), "{err}");
        assert!(err.to_string().contains("wrong pitch"), "{err}");
    }

    #[test]
    fn a_device_that_changed_the_format_or_access_is_refused() {
        let base = |f: fn(&mut HwParams)| {
            let mut params = HwParams::zeroed();
            constrain(&mut params, Request::default()).unwrap();
            params.set_interval(Interval::SampleBits, 16).unwrap();
            params.set_interval(Interval::FrameBits, 32).unwrap();
            params.set_interval(Interval::PeriodSize, 1024).unwrap();
            params.set_interval(Interval::BufferSize, 4096).unwrap();
            f(&mut params);
            params
        };
        let params = base(|p| p.set_mask(Mask::Format, 10).unwrap());
        assert!(readback(&params, Request::default())
            .unwrap_err()
            .to_string()
            .contains("not S16_LE"));
        let params = base(|p| p.set_mask(Mask::Access, 0).unwrap());
        assert!(readback(&params, Request::default())
            .unwrap_err()
            .to_string()
            .contains("not RW_INTERLEAVED"));
        let params = base(|p| p.set_mask(Mask::Subformat, 1).unwrap());
        assert!(readback(&params, Request::default())
            .unwrap_err()
            .to_string()
            .contains("not STD"));
        // A frame size that is not channels * 16 bits would make every transfer
        // length wrong, so it is caught here rather than in the mixer.
        let params = base(|p| p.set_interval(Interval::FrameBits, 48).unwrap());
        assert!(readback(&params, Request::default())
            .unwrap_err()
            .to_string()
            .contains("not 2-channel S16_LE"));
    }

    #[test]
    fn a_one_period_ring_is_refused() {
        let mut params = HwParams::zeroed();
        constrain(&mut params, Request::default()).unwrap();
        params.set_interval(Interval::SampleBits, 16).unwrap();
        params.set_interval(Interval::FrameBits, 32).unwrap();
        params.set_interval(Interval::PeriodSize, 1024).unwrap();
        params.set_interval(Interval::BufferSize, 1024).unwrap();
        let err = readback(&params, Request::default()).unwrap_err();
        assert!(err.to_string().contains("cannot play one period"), "{err}");
    }

    #[test]
    fn readback_keeps_every_admitted_ring_inside_the_drain_deadline() {
        let params = |buffer: u32| {
            let mut params = HwParams::zeroed();
            constrain(&mut params, Request::default()).unwrap();
            params.set_interval(Interval::SampleBits, 16).unwrap();
            params.set_interval(Interval::FrameBits, 32).unwrap();
            params.set_interval(Interval::PeriodSize, 24000).unwrap();
            params.set_interval(Interval::BufferSize, buffer).unwrap();
            params
        };
        let accepted = readback(&params(48000), Request::default()).unwrap();
        assert_eq!(accepted.buffer_frames, 48000);
        let error = readback(&params(48001), Request::default()).unwrap_err();
        assert!(error.to_string().contains("bounded 1000 ms drain window"));
        assert!(std::hint::black_box(DRAIN_TIMEOUT_MS) > MAX_BUFFER_MS);
    }

    #[test]
    fn a_good_readback_reports_what_the_device_chose() {
        let mut params = HwParams::zeroed();
        constrain(&mut params, Request::default()).unwrap();
        params.set_interval(Interval::SampleBits, 16).unwrap();
        params.set_interval(Interval::FrameBits, 32).unwrap();
        params.set_interval(Interval::PeriodSize, 940).unwrap();
        params.set_interval(Interval::BufferSize, 3760).unwrap();
        let chosen = readback(&params, Request::default()).unwrap();
        assert_eq!(chosen.rate, 48000);
        assert_eq!(chosen.frame_bytes.get(), 4);
        // Not the requested 1024: the point of the readback is to carry what the
        // device actually took, so the mixer sizes its transfers to that.
        assert_eq!(chosen.period_frames, 940);
        assert_eq!(chosen.buffer_frames, 3760);
    }
}
