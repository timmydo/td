//! Private snapshots of client dmabufs: the compositor's side of the copy
//! helper (td-dmabuf-copy/DESIGN.md; applications/hardware-rendering.md,
//! "CPU composition of GPU buffers").
//!
//! The compositor never maps client memory. A dmabuf surface's copy is a
//! job the runtime queues (`Runtime::dmabuf_contents`) and a per-client
//! worker thread runs: it takes the job under the runtime lock, has a
//! `Copier` copy the damaged rows into the surface's sealed memfd with no
//! lock held, and delivers the result under the lock
//! (`Runtime::finish_copy`), which reads the copied rows into the surface's
//! snapshot by position. In production the copier is `ProcessCopier`: one
//! `td-dmabuf-copy` process per client, spawned when its first copy is
//! asked for, bounded by `COPY_BOUND`, and killed, reaped and spawned again
//! after a copy it did not finish.

use crate::buffer::{DamageRect, DamageRegion, DmabufBuffer, Surface, SHM_BYTES_PER_PIXEL};
use crate::copy_wire::{CopyRect, Refusal, Request, MAX_RECTS, REPLY_GPU, REPLY_OK, REQUEST_BYTES};
use crate::ledger::{LeaseToken, Room};
use crate::runtime::Runtime;
use crate::scene::SurfaceKey;
use crate::sys;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// A damage region's rectangles are a request's, one for one.
const _: () = assert!(crate::buffer::MAX_DAMAGE_RECTS == MAX_RECTS);

/// How long one copy may take, from its request to the helper's reply. A
/// copy past it ends the client's helper; it is a hang's bound, not a
/// frame budget.
pub(crate) const COPY_BOUND: Duration = Duration::from_secs(1);

/// Copies of one surface in a row the helper did not finish for the
/// client's buffer, after which the client is disconnected, as other
/// budget violations are.
pub(crate) const MAX_COPY_FAILURES: u8 = 3;

/// The helper's file name, beside the compositor's own executable.
const HELPER: &str = "td-dmabuf-copy";

/// Starts a client's copy worker: the client, and the wake the runtime
/// signals when it queues a copy. The worker ends when the wake's sender
/// goes, with the client's registration.
pub(crate) type CopyWorkers = Box<dyn FnMut(u64, Receiver<()>) -> Result<(), &'static str> + Send>;

/// Why a copy did not finish. `Copy` and without text, so a failure on a
/// worker allocates nothing (td-alloc/DESIGN.md).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CopyFailure {
    /// The job's geometry does not fit the request, or its dmabuf has no
    /// plane.
    Request,
    /// The helper could not be started.
    Spawn(ErrorKind),
    /// The request could not be sent: the helper is gone or not reading.
    Send(ErrorKind),
    /// The helper ended before it answered.
    Ended,
    /// No answer within the bound.
    Bound,
    /// The answer could not be read.
    Read(ErrorKind),
    /// The helper refused, with its reply byte.
    Refused(u8),
    /// A submitted GPU read might outlive the helper.
    Unretired,
}

impl fmt::Display for CopyFailure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CopyFailure::Unretired => out.write_str("GPU copy retirement unknown"),
            CopyFailure::Request => out.write_str("the job does not describe its dmabuf"),
            CopyFailure::Spawn(kind) => write!(out, "spawn the copy helper: {kind}"),
            CopyFailure::Send(kind) => write!(out, "send the copy request: {kind}"),
            CopyFailure::Ended => out.write_str("the copy helper ended"),
            CopyFailure::Bound => out.write_str("the copy helper did not answer in time"),
            CopyFailure::Read(kind) => write!(out, "read the copy reply: {kind}"),
            CopyFailure::Refused(reply) => {
                write!(out, "the copy helper refused: {}", describe(*reply))
            }
        }
    }
}

impl CopyFailure {
    /// Whether the client's buffer is at fault: a helper that did not
    /// answer in its bound, ended, stopped reading or refused, which a
    /// client's dmabuf can cause. A helper td could not start (another
    /// client can exhaust descriptors or processes) and a job td could not
    /// encode are td's, and count against nobody.
    pub(crate) fn is_clients(self) -> bool {
        match self {
            CopyFailure::Unretired
            | CopyFailure::Send(_)
            | CopyFailure::Ended
            | CopyFailure::Bound
            | CopyFailure::Read(_)
            | CopyFailure::Refused(_) => true,
            CopyFailure::Request | CopyFailure::Spawn(_) => false,
        }
    }
}

/// One copy a worker runs: the dmabuf the surface showed when the job was
/// taken, under a clone of its lease, so the lease outlives the copy
/// (applications/hardware-rendering.md, "Leases"), the surface's memfd,
/// and the rectangles to copy, clipped to the buffer.
pub(crate) struct CopyJob {
    pub(crate) key: SurfaceKey,
    /// The surface's copy stream when the job was taken; a landing for an
    /// older one is dropped (`Runtime::finish_copy`).
    pub(crate) ticket: u64,
    pub(crate) buffer: Arc<DmabufBuffer>,
    pub(crate) lease: Option<Arc<LeaseToken>>,
    pub(crate) destination: Arc<File>,
    /// The memory its rows are written to.
    pub(crate) writing: Room,
    /// Its destination is past the budget (`Runtime::destination_room`).
    pub(crate) reserved: bool,
    pub(crate) target: Option<DirectTarget>,
    pub(crate) region: DamageRegion,
    pub(crate) whole: bool,
    pub(crate) gpu_allowed: bool,
}

pub(crate) struct DirectTarget {
    image: crate::drm::Snapshot,
    repair: Option<Repair>,
}

struct Repair {
    source: crate::drm::SnapshotReader,
    version: u64,
    rect: CopyRect,
}

fn copy_rect(rect: DamageRect) -> Option<CopyRect> {
    Some(CopyRect {
        x0: rect.x0.try_into().ok()?,
        y0: rect.y0.try_into().ok()?,
        x1: rect.x1.try_into().ok()?,
        y1: rect.y1.try_into().ok()?,
    })
}

impl DirectTarget {
    pub(crate) fn prepare(
        image: crate::drm::Snapshot,
        surface: &Surface,
        region: &DamageRegion,
    ) -> Self {
        let plan = || {
            let [crop] = region.rects() else { return None };
            let rect = surface.snapshot_repair(image.version, *crop)?;
            let front = surface.gpu_snapshot()?;
            Some(Repair {
                source: front.reader()?,
                version: front.version?,
                rect: copy_rect(rect)?,
            })
        };
        let repair = plan();
        Self { image, repair }
    }

    /// Only a successful direct reply certifies both writes.
    pub(crate) fn completed(mut self) -> (crate::drm::Snapshot, bool) {
        if let Some(repair) = self.repair {
            self.image.version = Some(repair.version);
            (self.image, true)
        } else {
            (self.image, false)
        }
    }
}

impl CopyJob {
    /// The helper's request for this job: the plane's layout and the
    /// region's rectangles, at most `MAX_RECTS`, which is the damage
    /// region's own bound.
    pub(crate) fn request(&self) -> Result<Request, CopyFailure> {
        let (_, offset, stride) = self.buffer.linear_plane().ok_or(CopyFailure::Request)?;
        let word = |value: usize| u32::try_from(value).map_err(|_| CopyFailure::Request);
        if self.region.rects().len() > MAX_RECTS {
            return Err(CopyFailure::Request);
        }
        let mut rects = [CopyRect::default(); MAX_RECTS];
        let mut count = 0u32;
        for (slot, rect) in rects.iter_mut().zip(self.region.rects()) {
            *slot = copy_rect(*rect).ok_or(CopyFailure::Request)?;
            count = count.saturating_add(1);
        }
        Ok(Request {
            gpu: false,
            direct: false,
            width: word(self.buffer.width())?,
            height: word(self.buffer.height())?,
            offset,
            stride,
            count,
            rects,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CopyPath {
    /// Damaged rows at their positions in a packed full image.
    Cpu,
    /// A packed crop at zero, or a completed direct target including repairs.
    Gpu,
}

/// What a worker asks of a copy: `job`'s rectangles of its dmabuf, written
/// into its destination, with the layout of the successful reply.
pub(crate) trait Copier: Send {
    fn spare_size(&self, _job: &CopyJob) -> Option<u64> {
        None
    }
    fn copy(&mut self, job: &CopyJob) -> Result<CopyPath, CopyFailure>;
}

/// A surface's copy destination: a memfd of `width * 4 * height` bytes,
/// sealed against shrinking and growing (`sys::sealed_memfd`). It lives as
/// long as the surface keeps that geometry; td reads it only by position,
/// since the helper's `lseek` moves the shared offset.
pub(crate) fn destination(width: usize, height: usize) -> Result<File, String> {
    let bytes = width
        .checked_mul(SHM_BYTES_PER_PIXEL)
        .and_then(|row| row.checked_mul(height))
        .and_then(|bytes| u64::try_from(bytes).ok())
        .ok_or("copy destination size overflow")?;
    sys::sealed_memfd(bytes)
}

/// The runtime's copy state for one client (`Runtime::take_copy_job`).
#[derive(Default)]
pub(crate) struct ClientCopies {
    /// The worker's wake, once its worker is started.
    pub(crate) wake: Option<SyncSender<()>>,
    pub(crate) surfaces: BTreeMap<SurfaceKey, SurfaceCopy>,
    /// The surface last given a job, so the next is taken after it in
    /// turn and no surface's stream of copies starves another's.
    pub(crate) last: Option<SurfaceKey>,
    /// Failed copies of destroyed surfaces whose runs were open, which a
    /// copy the helper completed for any surface of the client ends:
    /// destroying a failing surface does not start its count over.
    pub(crate) orphaned_failures: u8,
    /// Held until disconnect, even if the surface was already replaced.
    pub(crate) unretired: Option<Arc<LeaseToken>>,
}

/// One surface's copies: at most one in flight and one pending. The entry
/// lives as long as the `wl_surface`; its memfd and pending copy only while
/// the surface shows a dmabuf (`Runtime::prune_copies`).
pub(crate) struct SurfaceCopy {
    pub(crate) ticket: u64,
    pub(crate) destination: Option<Destination>,
    /// Copies of this surface in a row the helper did not finish for the
    /// client's buffer (`CopyFailure::is_clients`); a copy of this surface
    /// the helper completed ends the run, landed or not, and nothing else
    /// does.
    pub(crate) failures: u8,
    /// A run of td's own failures for this surface is under way, already
    /// logged.
    pub(crate) td_failing: bool,
    /// The damage the next copy reads, the union of every commit since
    /// the last copy was taken.
    pub(crate) pending: Option<DamageRegion>,
    /// The next copy reads the whole buffer: a fence expired, a copy
    /// failed, or the snapshot does not hold the frame the damage was
    /// drawn against.
    pub(crate) whole: bool,
    pub(crate) in_flight: bool,
}

impl SurfaceCopy {
    pub(crate) fn new(ticket: u64) -> SurfaceCopy {
        SurfaceCopy {
            ticket,
            destination: None,
            failures: 0,
            td_failing: false,
            pending: None,
            whole: true,
            in_flight: false,
        }
    }
}

pub(crate) struct Destination {
    pub(crate) spare: Option<crate::drm::Snapshot>,
    pub(crate) file: Arc<File>,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

impl Destination {
    pub(crate) fn bytes(&self) -> usize {
        self.width
            .saturating_mul(self.height)
            .saturating_mul(SHM_BYTES_PER_PIXEL)
    }
}

/// What a worker's turn found. It lives on the stack for one turn, so the
/// job is held by value.
#[allow(clippy::large_enum_variant)]
pub(crate) enum CopyTake {
    Job(CopyJob),
    /// Nothing to copy until the runtime wakes the worker.
    Idle,
    /// The client is gone: the worker ends.
    Gone,
}

/// A worker's life: take a job, copy it with no lock held, deliver it;
/// wait for a wake when there is none. Ends with the client, or with a
/// poisoned runtime lock.
pub(crate) fn run_worker(
    runtime: &Mutex<Runtime>,
    client: u64,
    wake: &Receiver<()>,
    copier: &mut dyn Copier,
) -> Result<(), &'static str> {
    loop {
        match copy_once(runtime, client, copier)? {
            Turn::Copied => {}
            Turn::Idle => {
                if wake.recv().is_err() {
                    return Ok(());
                }
            }
            Turn::Gone => return Ok(()),
        }
    }
}

/// What one turn of a worker did.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Turn {
    Copied,
    Idle,
    Gone,
}

/// One turn: the next job, copied and delivered.
pub(crate) fn copy_once(
    runtime: &Mutex<Runtime>,
    client: u64,
    copier: &mut dyn Copier,
) -> Result<Turn, &'static str> {
    let taken = runtime
        .lock()
        .map_err(|_| "runtime lock poisoned")?
        .take_copy_job(client);
    let mut job = match taken {
        CopyTake::Job(job) => job,
        CopyTake::Idle => return Ok(Turn::Idle),
        CopyTake::Gone => return Ok(Turn::Gone),
    };
    if let Some(bytes) = copier.spare_size(&job) {
        job.target = runtime
            .lock()
            .map_err(|_| "runtime lock poisoned")?
            .copy_spare(&job, bytes);
    }
    let start = Instant::now();
    let copied = copier.copy(&job);
    let done = Instant::now();
    let mut runtime = runtime.lock().map_err(|_| "runtime lock poisoned")?;
    runtime.record_copy_time(
        done.saturating_duration_since(start),
        done.elapsed(),
        copied == Ok(CopyPath::Gpu),
    );
    runtime.finish_copy(client, job, copied);
    Ok(Turn::Copied)
}

/// The production workers: one thread per client running a
/// `ProcessCopier` over the helper beside this executable. The thread
/// holds the runtime until the client is gone.
pub(crate) fn process_workers(
    runtime: &Arc<Mutex<Runtime>>,
    render: Option<u8>,
) -> Result<CopyWorkers, String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("locate the compositor's executable: {error}"))?;
    let helper = executable
        .parent()
        .ok_or("the compositor's executable has no directory")?
        .join(HELPER);
    let weak = Arc::downgrade(runtime);
    Ok(Box::new(move |client, wake| {
        let runtime = weak.upgrade().ok_or("the runtime is gone")?;
        let mut copier = ProcessCopier::new(Executable(helper.clone()), COPY_BOUND);
        copier.render = render;
        std::thread::Builder::new()
            .name(format!("td-dmabuf-copy-{client}"))
            .spawn(move || {
                if let Err(error) = run_worker(&runtime, client, &wake, &mut copier) {
                    eprintln!("td-compositor: client {client} copy worker: {error}");
                }
            })
            .map(drop)
            .map_err(|_| "the copy worker's thread could not start")
    }))
}

/// How a `ProcessCopier` starts and ends its helper: the seam host tests
/// stand a peer of their own in, with no host program.
pub(crate) trait Launcher: Send {
    type Process: Send;
    /// Start a helper whose standard input is `socket`.
    fn launch(&mut self, socket: OwnedFd, render: Option<u8>) -> std::io::Result<Self::Process>;
    /// Kill and reap it, after its socket was closed.
    fn end(process: Self::Process);
}

/// The helper program at a path, run as the design runs it: a process of
/// the compositor's own account with a cleared environment, standard input
/// its socket, standard output `/dev/null` and standard error the
/// compositor's.
pub(crate) struct Executable(PathBuf);

impl Launcher for Executable {
    type Process = Child;

    fn launch(&mut self, socket: OwnedFd, render: Option<u8>) -> std::io::Result<Child> {
        let mut command = Command::new(&self.0);
        if let Some(minor) = render {
            let mut path = *b"/dev/dri/renderD000";
            let digits = path.last_chunk_mut::<3>().ok_or(ErrorKind::InvalidInput)?;
            *digits = [
                b'0' + minor / 100,
                b'0' + minor / 10 % 10,
                b'0' + minor % 10,
            ];
            command.arg(std::str::from_utf8(&path).map_err(|_| ErrorKind::InvalidInput)?);
        }
        command
            .env_clear()
            .stdin(Stdio::from(socket))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
    }

    fn end(mut child: Child) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

// At most two private outputs (32 MiB each) across all client workers.
static GPU_WORKERS: AtomicUsize = AtomicUsize::new(0);
struct GpuSlot(u8);
impl GpuSlot {
    fn acquire(minor: u8) -> Option<Self> {
        GPU_WORKERS
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < 2).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(minor))
    }
}
impl Drop for GpuSlot {
    fn drop(&mut self) {
        GPU_WORKERS.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One client's helper process and the bound on each of its copies.
pub(crate) struct ProcessCopier<L: Launcher> {
    launcher: L,
    bound: Duration,
    render: Option<u8>,
    gpu: Option<GpuSlot>,
    helper: Option<(L::Process, UnixStream)>,
}

impl<L: Launcher> ProcessCopier<L> {
    pub(crate) fn new(launcher: L, bound: Duration) -> ProcessCopier<L> {
        ProcessCopier {
            launcher,
            bound,
            render: None,
            gpu: None,
            helper: None,
        }
    }

    /// Kill and reap the helper; the next copy spawns another.
    fn end(&mut self) {
        if let Some((process, socket)) = self.helper.take() {
            drop(socket);
            L::end(process);
        }
    }

    /// The time left before `deadline`, or `Bound` once none is.
    fn left(deadline: Instant) -> Result<Duration, CopyFailure> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(CopyFailure::Bound);
        }
        Ok(left)
    }

    /// One request and its reply, all within the bound: the sends and the
    /// read each wait at most what is left of it, and an interrupted read
    /// does not start it again.
    fn request(
        &mut self,
        job: &CopyJob,
        plane: &impl AsRawFd,
        request: &Request,
        deadline: Instant,
    ) -> Result<CopyPath, CopyFailure> {
        Self::left(deadline)?;
        if self.helper.is_none() {
            let spawn = |error: std::io::Error| CopyFailure::Spawn(error.kind());
            let (ours, theirs) = UnixStream::pair().map_err(spawn)?;
            let process = self
                .launcher
                .launch(OwnedFd::from(theirs), self.gpu.as_ref().map(|slot| slot.0))
                .map_err(spawn)?;
            self.helper = Some((process, ours));
        }
        let (_, socket) = self.helper.as_ref().ok_or(CopyFailure::Ended)?;
        let record = request.encode();
        // Two sends, each with one descriptor, in the request's order: the
        // helper fills one record across reads and takes descriptors in
        // the order they arrive.
        let (head, tail) = record.split_at(REQUEST_BYTES / 2);
        let destination = if request.direct {
            &job.target
                .as_ref()
                .ok_or(CopyFailure::Request)?
                .image
                .export
        } else {
            &*job.destination
        };
        for (part, descriptor) in [(head, plane.as_raw_fd()), (tail, destination.as_raw_fd())] {
            socket
                .set_write_timeout(Some(Self::left(deadline)?))
                .map_err(|error| CopyFailure::Send(error.kind()))?;
            sys::send_with_fd(socket, part, descriptor)
                .map_err(|error| CopyFailure::Send(error.kind()))?;
        }
        let reply = Self::reply(socket, deadline);
        if request.gpu {
            // Once the full record has been sent, loss of the reply
            // cannot prove that the GPU has finished sampling the plane.
            return match reply {
                Ok(REPLY_GPU) => Ok(CopyPath::Gpu),
                Ok(code)
                    if [Refusal::Gpu, Refusal::Size, Refusal::Request]
                        .iter()
                        .any(|r| *r as u8 == code) =>
                {
                    Err(CopyFailure::Refused(code))
                }
                _ => Err(CopyFailure::Unretired),
            };
        }
        match reply? {
            REPLY_OK => Ok(CopyPath::Cpu),
            refusal => Err(CopyFailure::Refused(refusal)),
        }
    }
    fn reply(socket: &UnixStream, deadline: Instant) -> Result<u8, CopyFailure> {
        let mut reply = [0u8; 1];
        loop {
            socket
                .set_read_timeout(Some(Self::left(deadline)?))
                .map_err(|error| CopyFailure::Read(error.kind()))?;
            match (&*socket).read(&mut reply) {
                Ok(0) => return Err(CopyFailure::Ended),
                Ok(_) => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return Err(CopyFailure::Bound);
                }
                Err(error) => return Err(CopyFailure::Read(error.kind())),
            }
        }
        let [byte] = reply;
        Ok(byte)
    }
}

/// A reply byte, named.
fn describe(reply: u8) -> &'static str {
    const NAMED: &[(Refusal, &str)] = &[
        (Refusal::Request, "request"),
        (Refusal::Size, "size"),
        (Refusal::Map, "map"),
        (Refusal::Sync, "sync"),
        (Refusal::Write, "write"),
        (Refusal::Gpu, "GPU snapshot"),
        (Refusal::Unretired, "GPU completion unknown"),
    ];
    NAMED
        .iter()
        .find(|(refusal, _)| *refusal as u8 == reply)
        .map_or("unknown", |(_, name)| name)
}

impl<L: Launcher> ProcessCopier<L> {
    fn repair(
        &mut self,
        job: &CopyJob,
        request: &mut Request,
        deadline: Instant,
    ) -> Result<(), CopyFailure> {
        if !request.direct {
            return Ok(());
        }
        let Some(repair) = job.target.as_ref().and_then(|t| t.repair.as_ref()) else {
            return Ok(());
        };
        // Refresh the spare before overwriting the overlap with fresh pixels.
        let mut previous = *request;
        previous.offset = 0;
        previous.stride = request.width.checked_mul(4).ok_or(CopyFailure::Request)?;
        *previous.rects.first_mut().ok_or(CopyFailure::Request)? = repair.rect;
        self.request(job, &repair.source.export, &previous, deadline)?;
        // Only the private source was read. Check the producer again.
        if !self.eligible(job, request) {
            request.gpu = false;
            request.direct = false;
        }
        Ok(())
    }

    fn eligible(&self, job: &CopyJob, request: &Request) -> bool {
        job.gpu_allowed
            && self.render.is_some()
            && job.lease.is_some()
            && request
                .gpu_crop(job.buffer.charge().device_bytes() as u64)
                .is_some()
            && job
                .buffer
                .linear_plane()
                .is_some_and(|(image, _, _)| crate::fence::ready_for_read(image))
    }
}

impl<L: Launcher> Copier for ProcessCopier<L> {
    // The first packed job qualifies the helper. Never allocate a spare
    // for a CPU worker. Recheck the producer fence before sending.
    fn spare_size(&self, job: &CopyJob) -> Option<u64> {
        self.gpu.as_ref()?;
        let request = job.request().ok()?;
        if !self.eligible(job, &request) {
            return None;
        }
        Some(request.placement()?.0)
    }

    fn copy(&mut self, job: &CopyJob) -> Result<CopyPath, CopyFailure> {
        let mut request = job.request()?;
        let deadline = Instant::now()
            .checked_add(self.bound)
            .ok_or(CopyFailure::Bound)?;
        if !job.gpu_allowed && self.gpu.is_some() {
            self.end();
            self.gpu = None;
        }
        let eligible = self.eligible(job, &request);
        if eligible && self.gpu.is_none() {
            if let Some(slot) = self.render.and_then(GpuSlot::acquire) {
                self.end();
                self.gpu = Some(slot);
            }
        }
        request.gpu = eligible && self.gpu.is_some();
        request.direct = request.gpu && job.target.is_some();
        let (plane, _, _) = job.buffer.linear_plane().ok_or(CopyFailure::Request)?;
        let mut copied = self
            .repair(job, &mut request, deadline)
            .and_then(|()| self.request(job, plane, &request, deadline));
        if copied.is_err() && self.gpu.is_some() {
            // Reap before handing the same destination to a CPU helper.
            self.end();
            self.gpu = None;
            self.render = None;
            if request.gpu && copied != Err(CopyFailure::Unretired) {
                request.gpu = false;
                request.direct = false;
                copied = self.request(job, plane, &request, deadline);
            }
        }
        if copied.is_err() {
            self.end();
        }
        copied
    }
}

impl<L: Launcher> Drop for ProcessCopier<L> {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(test)]
pub(crate) use tests::FileCopier;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{DamageRect, DmabufBuffer};
    use std::io::Write;
    use std::os::unix::fs::FileExt;

    impl DirectTarget {
        pub(crate) fn simulate_repair(&mut self, width: usize) -> Option<CopyRect> {
            let repair = self.repair.as_ref()?;
            let r = repair.rect;
            for y in r.y0..r.y1 {
                let at = (y as usize * width + r.x0 as usize) * 4;
                let len = (r.x1 - r.x0) as usize * 4;
                let row = &mut self.image.pixels_mut()[at..at + len];
                repair.source.export.read_exact_at(row, at as u64).unwrap();
            }
            Some(r)
        }
    }

    /// The host tests' copier: the dmabuf's plane is a regular file, read
    /// by position and written into the destination by position, as the
    /// helper does through its mapping. `fail` refuses that many copies
    /// first, as a helper would refuse the client's buffer; `unstarted`
    /// fails that many as a helper td could not start; `failing` refuses
    /// every copy of one surface.
    #[derive(Default)]
    pub(crate) struct FileCopier {
        pub(crate) fail: usize,
        pub(crate) unstarted: usize,
        pub(crate) failing: Option<SurfaceKey>,
        pub(crate) copies: usize,
    }

    impl Copier for FileCopier {
        fn copy(&mut self, job: &CopyJob) -> Result<CopyPath, CopyFailure> {
            if self.unstarted > 0 {
                self.unstarted -= 1;
                return Err(CopyFailure::Spawn(ErrorKind::WouldBlock));
            }
            if self.fail > 0 || self.failing == Some(job.key) {
                self.fail = self.fail.saturating_sub(1);
                return Err(CopyFailure::Refused(crate::copy_wire::Refusal::Sync as u8));
            }
            let (plane, offset, stride) = job.buffer.linear_plane().unwrap();
            let source = File::from(plane.try_clone().unwrap());
            let width = job.buffer.width();
            for rect in job.region.rects() {
                let (x0, x1) = (rect.x0 as usize, rect.x1 as usize);
                let mut row = vec![0u8; (x1 - x0) * 4];
                for y in rect.y0 as usize..rect.y1 as usize {
                    let from = offset as usize + y * stride as usize + x0 * 4;
                    source.read_exact_at(&mut row, from as u64).unwrap();
                    let to = (y * width + x0) * 4;
                    job.destination.write_all_at(&row, to as u64).unwrap();
                }
            }
            self.copies += 1;
            Ok(CopyPath::Cpu)
        }
    }

    fn job(region: DamageRegion) -> (crate::temp_dir::TempDir, CopyJob) {
        let dir = crate::temp_dir::TempDir::new("td-copier").unwrap();
        let path = dir.path().join("plane");
        File::create(&path)
            .unwrap()
            .write_all(&[7u8; 2 * 2 * 4])
            .unwrap();
        let buffer = DmabufBuffer::over_file(2, 2, File::open(&path).unwrap());
        let job = CopyJob {
            key: SurfaceKey {
                client: 1,
                object: 2,
            },
            ticket: 0,
            buffer: Arc::new(buffer),
            lease: None,
            destination: Arc::new(destination(2, 2).unwrap()),
            writing: Room::for_test(0),
            reserved: false,
            target: None,
            region,
            whole: true,
            gpu_allowed: true,
        };
        (dir, job)
    }

    /// The destination is exactly the packed image and keeps that size:
    /// its seals refuse growing and shrinking, and writing still works.
    #[test]
    fn a_destination_is_sealed_against_resizing() {
        let file = destination(3, 2).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 24);
        assert!(file.set_len(25).is_err(), "grew");
        assert!(file.set_len(23).is_err(), "shrank");
        file.write_all_at(&[1, 2, 3, 4], 20).unwrap();
        let mut back = [0u8; 4];
        file.read_exact_at(&mut back, 20).unwrap();
        assert_eq!(back, [1, 2, 3, 4]);
        assert_eq!(file.metadata().unwrap().len(), 24);
    }

    /// A request names the plane's layout and the region's rectangles.
    #[test]
    fn a_job_asks_for_its_regions_rectangles() {
        let mut region = DamageRegion::default();
        region.add(DamageRect {
            x0: 1,
            y0: 0,
            x1: 2,
            y1: 2,
        });
        let (_dir, job) = job(region);
        let request = job.request().unwrap();
        assert_eq!((request.width, request.height), (2, 2));
        assert_eq!((request.offset, request.stride), (0, 8));
        assert_eq!(
            request.rects(),
            [CopyRect {
                x0: 1,
                y0: 0,
                x1: 2,
                y1: 2,
            }]
        );
        assert_eq!(request.check(16, 16), Ok(()));
    }

    /// How the test's helper behaves: a thread holding the helper's end of
    /// the socket, standing in for the program.
    #[derive(Clone, Copy)]
    enum Peer {
        /// Reads requests and never answers, until its socket closes.
        Stall,
        /// Closes its socket at once.
        End,
        /// Answers each request with this byte after this long.
        Answer(u8, Duration),
        Render(u8),
        Repair([Option<u8>; 2]),
    }

    /// A launcher the test owns, counting what it starts; `refuse` fails
    /// that many launches first, as an exhausted descriptor table would.
    struct TestLauncher {
        peer: Peer,
        launched: Arc<std::sync::atomic::AtomicUsize>,
        refuse: usize,
    }

    impl TestLauncher {
        fn new(peer: Peer) -> TestLauncher {
            TestLauncher {
                peer,
                launched: Arc::default(),
                refuse: 0,
            }
        }
    }

    impl Launcher for TestLauncher {
        type Process = std::thread::JoinHandle<()>;

        fn launch(
            &mut self,
            socket: OwnedFd,
            render: Option<u8>,
        ) -> std::io::Result<Self::Process> {
            if self.refuse > 0 {
                self.refuse -= 1;
                return Err(ErrorKind::WouldBlock.into());
            }
            self.launched
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let peer = self.peer;
            let mut socket = UnixStream::from(socket);
            Ok(std::thread::spawn(move || {
                let mut record = [0u8; REQUEST_BYTES];
                match peer {
                    Peer::Repair(replies) if render.is_some() => {
                        let receive = |bytes: &mut [u8]| {
                            let mut message = sys::recv_with_fds(&socket, bytes).unwrap();
                            assert_eq!(message.count, bytes.len());
                            assert_eq!(message.fds.len(), 1);
                            sys::take_received(message.fds.pop().unwrap()).unwrap()
                        };
                        for (i, reply) in replies.into_iter().enumerate() {
                            let (head, tail) = record.split_at_mut(REQUEST_BYTES / 2);
                            let source = receive(head);
                            let target = receive(tail);
                            let r = Request::decode(&record).unwrap();
                            assert!(r.gpu && r.direct);
                            let mut marker = [0];
                            if i == 0 {
                                assert_eq!((r.offset, r.stride), (0, 6400));
                                assert_eq!(
                                    r.rects(),
                                    [CopyRect {
                                        x0: 0,
                                        y0: 0,
                                        x1: 1600,
                                        y1: 900
                                    }]
                                );
                                source.read_exact_at(&mut marker, 0).unwrap();
                                assert_eq!(marker, [45]);
                                target.write_all_at(&[67], 0).unwrap();
                            } else {
                                assert_eq!(r.rects().first().unwrap().x0, 17);
                                assert_eq!(source.read_at(&mut marker, 0).unwrap(), 0);
                                target.read_exact_at(&mut marker, 0).unwrap();
                                assert_eq!(marker, [67]);
                            }
                            let Some(reply) = reply else { break };
                            (&socket).write_all(&[reply]).unwrap();
                            if reply != REPLY_GPU {
                                break;
                            }
                        }
                    }
                    Peer::Repair(_) => {
                        socket.read_exact(&mut record).unwrap();
                        let r = Request::decode(&record).unwrap();
                        assert!(!r.gpu && !r.direct);
                        assert_eq!(r.rects().first().unwrap().x0, 17);
                        socket.write_all(&[REPLY_OK]).unwrap();
                    }
                    Peer::Render(result) => {
                        while socket.read_exact(&mut record).is_ok() {
                            let request = Request::decode(&record).unwrap();
                            let full = request.gpu;
                            if render.is_none() && request.direct {
                                return;
                            }
                            let reply = if render == Some(128) && full {
                                result
                            } else {
                                REPLY_OK
                            };
                            if socket.write_all(&[reply]).is_err() {
                                return;
                            }
                        }
                    }
                    Peer::End => {}
                    Peer::Stall => while socket.read(&mut record).is_ok_and(|read| read > 0) {},
                    Peer::Answer(reply, after) => {
                        while socket.read_exact(&mut record).is_ok() {
                            std::thread::sleep(after);
                            if socket.write_all(&[reply]).is_err() {
                                return;
                            }
                        }
                    }
                }
            }))
        }

        fn end(process: Self::Process) {
            process.join().unwrap();
        }
    }

    #[test]
    fn compute_is_bounded_and_retry_disables_it_for_the_client() {
        let (_dir, small) = job(DamageRegion::whole(2, 2));
        let mut large = CopyJob {
            buffer: Arc::new(DmabufBuffer::for_test(
                1600,
                900,
                (1600usize * 900 * 4).next_multiple_of(4096),
            )),
            destination: Arc::new(destination(1600, 900).unwrap()),
            writing: Room::for_test(0),
            reserved: false,
            target: None,
            region: DamageRegion::whole(1600, 900),
            lease: Some(Arc::new(LeaseToken::default())),
            whole: true,
            gpu_allowed: true,
            ticket: 1,
            key: small.key,
        };
        let worker = |reply| {
            let mut copier = ProcessCopier::new(TestLauncher::new(Peer::Render(reply)), COPY_BOUND);
            copier.render = Some(128);
            copier
        };
        let mut first = worker(REPLY_GPU);
        assert_eq!(first.spare_size(&large), None);
        assert_eq!(first.copy(&small), Ok(CopyPath::Cpu));
        let oversized = Arc::new(DmabufBuffer::for_test(1600, 900, 40 * 1024 * 1024));
        let normal = std::mem::replace(&mut large.buffer, oversized);
        assert_eq!(first.copy(&large), Ok(CopyPath::Cpu));
        assert!(first.gpu.is_none());
        large.buffer = normal;
        assert_eq!(first.copy(&large), Ok(CopyPath::Gpu));
        assert_eq!(
            first.spare_size(&large),
            Some((1600u64 * 900 * 4).next_multiple_of(4096))
        );
        assert_eq!(first.spare_size(&small), None);
        large.whole = false;
        large.region = DamageRegion::default();
        large.region.add(DamageRect {
            x0: 17,
            y0: 41,
            x1: 1358,
            y1: 795,
        });
        assert_eq!(first.copy(&large), Ok(CopyPath::Gpu));
        assert_eq!(first.copy(&small), Ok(CopyPath::Cpu));
        let mut second = worker(REPLY_GPU);
        assert_eq!(second.copy(&large), Ok(CopyPath::Gpu));
        let mut third = worker(Refusal::Gpu as u8);
        assert_eq!(third.copy(&large), Ok(CopyPath::Cpu));
        assert_eq!(third.launcher.launched.load(Ordering::Relaxed), 1);
        drop(second);
        large.target = Some(DirectTarget {
            image: crate::drm::testing::snapshot(2),
            repair: None,
        });
        assert_eq!(third.copy(&large), Ok(CopyPath::Cpu));
        large.target = None;
        assert!(third.gpu.is_none() && third.render.is_none());
        assert_eq!(third.spare_size(&large), None);
        assert_eq!(third.copy(&large), Ok(CopyPath::Cpu));
        assert_eq!(third.launcher.launched.load(Ordering::Relaxed), 3);
        let _pair = crate::drm::testing::SNAPSHOT_PAIR.lock().unwrap();
        let ok = Some(REPLY_GPU);
        let refused = Some(Refusal::Gpu as u8);
        let unknown = Some(Refusal::Unretired as u8);
        for (response, expected) in [
            ([ok, ok], Ok(CopyPath::Gpu)),
            ([refused, None], Ok(CopyPath::Cpu)),
            ([unknown, None], Err(CopyFailure::Unretired)),
            ([ok, refused], Ok(CopyPath::Cpu)),
            ([ok, unknown], Err(CopyFailure::Unretired)),
            ([ok, None], Err(CopyFailure::Unretired)),
        ] {
            let front = crate::drm::testing::snapshot(0);
            front.export.write_all_at(&[45], 0).unwrap();
            large.target = Some(DirectTarget {
                image: crate::drm::testing::snapshot(2),
                repair: Some(Repair {
                    source: front.reader().unwrap(),
                    rect: CopyRect {
                        x0: 0,
                        y0: 0,
                        x1: 1600,
                        y1: 900,
                    },
                    version: 41,
                }),
            });
            let mut pair =
                ProcessCopier::new(TestLauncher::new(Peer::Repair(response)), COPY_BOUND);
            pair.render = Some(128);
            assert_eq!(pair.copy(&large), expected);
            let target = large.target.take().unwrap();
            assert_eq!(front.pixels()[0], 45);
            assert_eq!(target.image.version, None);
            assert!(large.lease.is_some());
            if expected == Ok(CopyPath::Gpu) {
                let (image, repaired) = target.completed();
                assert!(repaired);
                assert_eq!(image.version, Some(41));
                assert_eq!(image.pixels()[0], 67);
            } else if expected == Err(CopyFailure::Unretired) {
                assert_eq!(pair.launcher.launched.load(Ordering::Relaxed), 1);
            }
        }
        let mut cpu = ProcessCopier::new(
            TestLauncher::new(Peer::Answer(REPLY_GPU, Duration::ZERO)),
            COPY_BOUND,
        );
        assert_eq!(cpu.copy(&large), Err(CopyFailure::Refused(REPLY_GPU)));
        large.gpu_allowed = false;
        assert_eq!(first.copy(&large), Ok(CopyPath::Cpu));
        assert!(first.gpu.is_none());
        large.gpu_allowed = true;
        let mut uncertain = worker(Refusal::Unretired as u8);
        assert_eq!(uncertain.copy(&large), Err(CopyFailure::Unretired));
        assert_eq!(uncertain.launcher.launched.load(Ordering::Relaxed), 1);
        let mut stalled =
            ProcessCopier::new(TestLauncher::new(Peer::Stall), Duration::from_millis(100));
        stalled.render = Some(128);
        assert_eq!(stalled.copy(&large), Err(CopyFailure::Unretired));
        assert_eq!(stalled.launcher.launched.load(Ordering::Relaxed), 1);
    }

    /// A helper that never answers is bounded, killed and reaped; one that
    /// ends answers nothing; either way the next copy spawns another. One
    /// that answers in time is kept for the next copy.
    #[test]
    fn a_helper_that_does_not_answer_is_ended_and_spawned_again() {
        let (_dir, job) = job(DamageRegion::whole(2, 2));
        let stall = TestLauncher::new(Peer::Stall);
        let launched = Arc::clone(&stall.launched);
        let mut stalled = ProcessCopier::new(stall, Duration::from_millis(100));
        let started = Instant::now();
        assert_eq!(stalled.copy(&job), Err(CopyFailure::Bound));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(stalled.helper.is_none(), "ended and reaped");
        assert_eq!(stalled.copy(&job), Err(CopyFailure::Bound));
        assert_eq!(launched.load(std::sync::atomic::Ordering::Relaxed), 2);
        // Ending before it answers: the request finds no reader, or the
        // reply finds the socket closed or reset under the unread request.
        let mut ended = ProcessCopier::new(TestLauncher::new(Peer::End), Duration::from_secs(5));
        assert!(matches!(
            ended.copy(&job),
            Err(CopyFailure::Ended | CopyFailure::Send(_) | CopyFailure::Read(_))
        ));
        assert!(ended.helper.is_none());
        // A refusal ends it too; an answer keeps it.
        let refuse = TestLauncher::new(Peer::Answer(Refusal::Sync as u8, Duration::ZERO));
        let mut refused = ProcessCopier::new(refuse, Duration::from_secs(5));
        assert_eq!(
            refused.copy(&job),
            Err(CopyFailure::Refused(Refusal::Sync as u8))
        );
        assert!(refused.helper.is_none());
        let answer = TestLauncher::new(Peer::Answer(REPLY_OK, Duration::ZERO));
        let launched = Arc::clone(&answer.launched);
        let mut answered = ProcessCopier::new(answer, Duration::from_secs(5));
        assert_eq!(answered.copy(&job), Ok(CopyPath::Cpu));
        assert_eq!(answered.copy(&job), Ok(CopyPath::Cpu));
        assert_eq!(launched.load(std::sync::atomic::Ordering::Relaxed), 1);
        // A helper td cannot start is a failure of td's, not a panic.
        let mut busy = TestLauncher::new(Peer::Stall);
        busy.refuse = 1;
        let mut unstarted = ProcessCopier::new(busy, Duration::from_secs(1));
        assert_eq!(
            unstarted.copy(&job),
            Err(CopyFailure::Spawn(ErrorKind::WouldBlock))
        );
        assert!(!CopyFailure::Spawn(ErrorKind::WouldBlock).is_clients());
    }

    /// The bound is one deadline for the whole request: an answer later
    /// than it is a failure even though no single wait reached it, and the
    /// time left is never more than the bound.
    #[test]
    fn the_bound_is_one_deadline_for_the_request() {
        let (_dir, job) = job(DamageRegion::whole(2, 2));
        let late = TestLauncher::new(Peer::Answer(REPLY_OK, Duration::from_millis(300)));
        let mut copier = ProcessCopier::new(late, Duration::from_millis(150));
        assert_eq!(copier.copy(&job), Err(CopyFailure::Bound));
        let past = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(
            ProcessCopier::<TestLauncher>::left(past),
            Err(CopyFailure::Bound)
        );
        let ahead = Instant::now() + Duration::from_millis(50);
        assert!(ProcessCopier::<TestLauncher>::left(ahead).unwrap() <= Duration::from_millis(50));
    }

    #[test]
    fn a_failure_is_named() {
        assert_eq!(describe(Refusal::Sync as u8), "sync");
        assert_eq!(describe(0xff), "unknown");
        assert_eq!(
            CopyFailure::Refused(Refusal::Size as u8).to_string(),
            "the copy helper refused: size"
        );
        assert_eq!(
            CopyFailure::Bound.to_string(),
            "the copy helper did not answer in time"
        );
        for clients in [
            CopyFailure::Bound,
            CopyFailure::Ended,
            CopyFailure::Refused(1),
            CopyFailure::Send(ErrorKind::BrokenPipe),
            CopyFailure::Read(ErrorKind::ConnectionReset),
        ] {
            assert!(clients.is_clients(), "{clients}");
        }
        assert!(!CopyFailure::Request.is_clients());
    }
}
