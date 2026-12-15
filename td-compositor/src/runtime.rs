use crate::buffer::{BufferCeiling, BufferCharge, Contents, DamageRegion, LeaseToken, Surface};
use crate::client_resources::{ClientResourceHighWater, ClientResourceSnapshot};
use crate::commit::CommitStep;
use crate::configure::ConfigureTracker;
use crate::control::ControlSnapshot;
#[cfg(test)]
use crate::framebuffer::Framebuffer;
use crate::help::HelpAction;
use crate::keyboard::{
    KeyInput, KeyboardSnapshot, KeyboardState, ModifierState, RoutedKeyboardEvent, MOD_ALT,
};
use crate::launcher::{LaunchRequest, LauncherAction};
use crate::layout::{Command, Direction, ViewLayout};
use crate::output::{
    CursorFault, CursorUpdate, Damage, FrameId, Output, OutputBackend, OutputEvent, ResetState,
    StagedCursor, Submission,
};
use crate::pointer::{
    PointerButtonInput, PointerButtonState, PointerScroll, PointerSnapshot, PointerState,
    PointerTarget, PressOwner, RoutedPointerFrame,
};
use crate::scene::{
    BandPress, CursorIdentity, CursorRequest, Fraction, PlaneCursor, PopupConstraint,
    PopupPlacement, Scene, SharedInputRegion, SurfaceKey, WindowGeometry, MAX_SCENE_DEVICE_BYTES,
};
use crate::screenshot::{Capture, Destination, Job, ScreenshotAction};
use std::io::Write;
// Production code asks the buffer whether a pixel is opaque rather than
// comparing format numbers, so the enumerants are now a fixture vocabulary.
#[cfg(test)]
use crate::scene::{SHM_ARGB8888, SHM_XRGB8888};
use crate::server::TransferEndpoint;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

/// Client dmabufs td holds at once for one client. Device memory is what
/// the client's ceiling bounds; this bounds the table, since a dmabuf can be
/// a single page.
pub(crate) const MAX_CLIENT_LEASES: usize = 64;

/// One held client dmabuf: applications/hardware-rendering.md's lease.
/// Held while any surface shows the buffer or any commit step will
/// (`LeaseToken`), then until the paint that stopped showing it is on
/// glass, and given back then.
struct Lease {
    object: u32,
    serial: u64,
    token: std::sync::Weak<LeaseToken>,
    charge: BufferCharge,
    /// The first paint without the buffer, once nothing holds it.
    due: Option<u64>,
}

/// A client's commit transaction the runtime holds: for a fence one of its
/// dmabufs carries, or behind an earlier held commit of the same client
/// (`Runtime::submit_commit`).
struct HeldCommit {
    client: u64,
    steps: Vec<CommitStep>,
    /// When its fences have had `fence::FENCE_BOUND`, counted from the
    /// commit that last brought it a fence.
    deadline: Instant,
}

/// What a commit the runtime applied owes its client, routed to the
/// thread that can deliver it (`Runtime::route_deferred`).
enum DeferredEffect {
    GiveBack(u32, u64),
    Dismiss(SurfaceKey),
    Refund(u32),
    Inactive(u32, Option<Surface>),
    Callbacks(Vec<u32>),
}

/// What a runtime-applied commit leaves for the client's dispatch thread,
/// which owns the state it changes and takes it before its next request
/// (`Runtime::take_client_mail`).
pub(crate) enum ClientMail {
    /// A menu a take-down cascaded over: its charge refunded.
    Refund(u32),
    /// A role-less surface's copy, which the client keeps, or none.
    Inactive(u32, Option<Surface>),
}

/// Let go of each sync file in `steps` whose fences have signalled.
fn clear_signalled(steps: &mut [CommitStep]) {
    for step in steps {
        if let Some((_, fence)) = step.fence_mut() {
            if fence.as_deref().is_some_and(crate::fence::signalled) {
                *fence = None;
            }
        }
    }
}

/// A held commit's bound, from `now`.
fn deadline_after(now: Instant) -> Instant {
    now.checked_add(crate::fence::FENCE_BOUND).unwrap_or(now)
}

/// `commit::apply`'s sink for a commit the runtime applies.
fn defer_effect(
    effects: &mut Vec<DeferredEffect>,
    client: u64,
    effect: crate::commit::CommitEffect<'_>,
) -> Result<(), String> {
    use crate::commit::CommitEffect;
    match effect {
        CommitEffect::GiveBack { object, serial } => {
            effects.push(DeferredEffect::GiveBack(object, serial));
        }
        // Refunded, then told topmost first, as the dispatch thread's own
        // take-down does.
        CommitEffect::Dropped(dropped) => {
            for key in dropped.iter().filter(|key| key.client == client) {
                effects.push(DeferredEffect::Refund(key.object));
            }
            for key in dropped.iter().rev() {
                effects.push(DeferredEffect::Dismiss(*key));
            }
        }
        CommitEffect::Dismiss(surface) => effects.push(DeferredEffect::Dismiss(SurfaceKey {
            client,
            object: surface,
        })),
        CommitEffect::Inactive { surface, contents } => {
            effects.push(DeferredEffect::Inactive(surface, contents));
        }
        CommitEffect::Callbacks(callbacks) => {
            effects.push(DeferredEffect::Callbacks(std::mem::take(callbacks)));
        }
    }
    Ok(())
}

/// `charge` plus what `leases` hold, refused only on overflow.
fn lease_total<'a>(
    leases: impl Iterator<Item = &'a Lease>,
    charge: BufferCharge,
) -> Result<BufferCharge, String> {
    let mut total = charge;
    for lease in leases {
        total = total
            .checked_add(lease.charge)
            .ok_or_else(|| "dmabuf lease accounting overflow".to_string())?;
    }
    Ok(total)
}

pub(crate) const MAX_PENDING_KEYBOARD_DELIVERIES: usize = 64;
pub(crate) const MIN_APPLICATION_CONTENT_PIXELS: usize = 4_096;
pub(crate) const MAX_APPLICATION_PIXEL_SCAN: usize = 1_048_576;
const MAX_APPLICATION_SCAN_DIAGNOSTICS: usize = 8;

/// How long a queued page flip may go unanswered before the watchdog puts
/// its frame on glass by modeset instead.
///
/// A bound on a HANG, not a schedule, and five seconds because a completion
/// is delivered from a timer that needs the guest scheduled, and a loaded
/// TCG host can leave it unscheduled far longer than any frame interval.
/// Recovering a flip that was merely slow costs one modeset; waiting forever
/// on one that was lost costs the screen.
///
/// The modeset is not free. It is a blocking atomic commit that first waits
/// out the stalled one, up to the kernel's own ten-second dependency
/// timeout, and it does so under the runtime lock.
/// If vblank delivery is dead rather than slow, no modeset repairs it: later
/// flips are refused, each paint fails and stays owed, and the log says so.
pub(crate) const FLIP_DEADLINE: Duration = Duration::from_secs(5);

/// How many recovered frames are remembered exactly. One older than all of
/// them is still accepted as late (`evicted`), so the bound costs precision
/// about ancient frames, never a refusal of a real completion.
const MAX_RECOVERED_FRAMES: usize = 8;
/// How long the bar shows a screenshot's outcome before the status line
/// takes it back, at the bar's next one-second tick past it.
const NOTICE_TIME: Duration = Duration::from_secs(4);

/// Consecutive failed recoveries of one frame after which the watchdog gives
/// up and ends the process. One tick apart, though each attempt may itself
/// block for the kernel's commit timeout, so this can be tens of seconds of
/// a CRTC that refuses to be set.
const MAX_FAILED_RECOVERIES: u32 = 3;

/// How long a trusted prompt waits for its own frame to reach the screen.
///
/// Two flips' worth of the watchdog's bound: the one that may already be in
/// flight when the prompt is prepared, and the prompt's own, each recovered
/// within `FLIP_DEADLINE` plus the watchdog's one-second tick. Past it the
/// prompt is withdrawn rather than presumed shown. A recovery's own blocking
/// modeset commit is not counted, so a real stall can withdraw a prompt about to
/// land: that fails closed.
pub(crate) const ATTENTION_PRESENTATION_DEADLINE: Duration = Duration::from_secs(15);

/// The one frame a backend has queued and not yet reported on glass, and the
/// paint that rendered it.
#[derive(Clone, Copy, Debug)]
struct InFlight {
    frame: FrameId,
    since: Instant,
    epoch: u64,
}

/// The newest paint known to be on glass.
///
/// A separate lock from the runtime's, and that is its whole reason to exist:
/// a completion is delivered UNDER the runtime lock, so anything that waits
/// for one must wait somewhere else. Epochs count successful paints, so "the
/// first paint made after X" is a number that can be named before it exists.
#[derive(Default)]
pub(crate) struct PresentationClock {
    presented: Mutex<PresentationState>,
    changed: Condvar,
}

#[derive(Default)]
struct PresentationState {
    epoch: u64,
    completed: Option<u128>,
    notices: Vec<(u64, Weak<Mutex<Option<u128>>>)>,
}

impl PresentationClock {
    /// Record that paint `epoch` is on glass. Monotonic: a late report of an
    /// older paint cannot move the clock back. A poisoned clock is left as it
    /// is, since every waiter refuses one.
    fn publish(&self, epoch: u64) {
        self.publish_at(epoch, presentation_completed().ok());
    }

    fn publish_at(&self, epoch: u64, completed: Option<u128>) {
        if let Ok(mut presented) = self.presented.lock() {
            if epoch >= presented.epoch {
                presented.epoch = epoch;
                presented.completed = completed;
                presented.notices.retain(|(due, receipt)| {
                    let Some(receipt) = receipt.upgrade() else {
                        return false;
                    };
                    if *due <= epoch {
                        if let Ok(mut after) = receipt.lock() {
                            *after = completed;
                        }
                        false
                    } else {
                        true
                    }
                });
            }
            self.changed.notify_all();
        }
    }

    fn notice(self: &Arc<Self>, epoch: u64) -> NoticePresentation {
        let after = Arc::new(Mutex::new(None));
        if let Ok(mut presented) = self.presented.lock() {
            if presented.epoch >= epoch {
                if let Ok(mut value) = after.lock() {
                    *value = presented.completed;
                }
            } else {
                presented
                    .notices
                    .retain(|(_, receipt)| receipt.strong_count() != 0);
                presented.notices.push((epoch, Arc::downgrade(&after)));
            }
        }
        NoticePresentation {
            epoch,
            clock: Arc::clone(self),
            after,
        }
    }

    /// Whether paint `epoch` is on glass, without waiting.
    fn reached(&self, epoch: u64) -> bool {
        self.presented
            .lock()
            .is_ok_and(|presented| presented.epoch >= epoch)
    }

    #[cfg(test)]
    pub(crate) fn publish_for_test(&self, epoch: u64) {
        self.publish_at(epoch, Some(0));
    }

    /// Block until paint `epoch` is on glass, or `deadline` passes.
    fn wait_for(&self, epoch: u64, deadline: Instant) -> Result<(), String> {
        let mut presented = self
            .presented
            .lock()
            .map_err(|_| "presentation clock poisoned".to_string())?;
        while presented.epoch < epoch {
            let left = deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .ok_or("the trusted prompt did not reach the screen in time")?;
            presented = self
                .changed
                .wait_timeout(presented, left)
                .map_err(|_| "presentation clock poisoned".to_string())?
                .0;
        }
        Ok(())
    }
}

/// A trusted prompt handed to the output and not yet known to be on glass.
/// Not a receipt: `Runtime::finish_attention_presentation` makes one, after
/// `wait` has seen the prompt's own paint reach the screen.
pub(crate) struct AttentionPresentation {
    request: crate::authority::consent::Request,
    epoch: u64,
    clock: Arc<PresentationClock>,
}

impl AttentionPresentation {
    pub fn request(&self) -> &crate::authority::consent::Request {
        &self.request
    }

    /// Wait, WITHOUT the runtime lock, for the first paint made after the
    /// prompt was prepared to be on glass. Every such paint renders the
    /// prompt unless it was withdrawn, which the finish checks.
    pub fn wait(&self, deadline: Instant) -> Result<(), String> {
        self.clock.wait_for(self.epoch, deadline)
    }
}

/// When a presentation known to be on glass completed: read only after its
/// paint is on glass, so input stamped before it cannot answer it.
fn presentation_completed() -> Result<u128, String> {
    crate::sys::monotonic_time()
}

/// An attention screen handed to the output: shown once the first paint
/// made after it was set is on glass. Each such paint renders it until the
/// screen changes again, and before an operation is chosen only the input
/// thread changes it, so a choice on it waits for `on_glass`.
pub(crate) struct NoticePresentation {
    epoch: u64,
    clock: Arc<PresentationClock>,
    after: Arc<Mutex<Option<u128>>>,
}

impl NoticePresentation {
    /// A press generated at least `settle` after this screen completed: a
    /// choice the screen's own sight must precede.
    pub fn settled(&self, timestamp: u128, settle: u128) -> bool {
        self.on_glass()
            && self.after.lock().is_ok_and(|after| {
                after.is_some_and(|after| timestamp > after.saturating_add(settle))
            })
    }

    /// Physical confirmation must be generated after this screen completed.
    pub fn answers(&self, timestamp: u128) -> bool {
        self.on_glass()
            && self
                .after
                .lock()
                .is_ok_and(|after| after.is_some_and(|after| timestamp > after))
    }

    pub fn on_glass(&self) -> bool {
        self.clock.reached(self.epoch)
    }

    /// Wait, WITHOUT the runtime lock, for the screen to be on glass.
    pub fn wait(&self, deadline: Instant) -> Result<(), String> {
        self.clock.wait_for(self.epoch, deadline)
    }

    #[cfg(test)]
    pub(crate) fn for_test(clock: &Arc<PresentationClock>, epoch: u64) -> Self {
        clock.notice(epoch)
    }

    #[cfg(test)]
    pub(crate) fn completed_for_test(&self, timestamp: u128) {
        *self.after.lock().unwrap() = Some(timestamp);
    }
}

struct LayoutSubscriber {
    wake: SyncSender<()>,
    last_callback_batch: Option<(u64, Instant)>,
}

#[derive(Clone)]
pub struct SubscriptionStop {
    wake: SyncSender<()>,
    stopped: Arc<AtomicBool>,
}

impl SubscriptionStop {
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.wake.try_send(());
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

pub struct LayoutSubscription {
    receiver: Receiver<()>,
    stop: SubscriptionStop,
}

impl LayoutSubscription {
    pub fn split(self) -> (Receiver<()>, SubscriptionStop) {
        (self.receiver, self.stop)
    }
}

#[derive(Clone)]
pub struct KeyboardSubscriptionStop {
    stopped: Arc<AtomicBool>,
    sender: KeyboardSender,
}

impl KeyboardSubscriptionStop {
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.sender.close();
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

#[derive(Clone)]
struct KeyboardSender {
    channel: Arc<Mutex<KeyboardChannel>>,
    keyboard_active: Arc<AtomicBool>,
    pointer_active: Arc<AtomicBool>,
    data_device_active: Arc<AtomicBool>,
}

pub enum KeyboardDelivery {
    Event(RoutedKeyboardEvent),
    Pointer(RoutedPointerFrame),
    DeleteId(u32),
    /// The seat's selection immediately before this client gains keyboard
    /// focus, or when the focused client changes it. It shares the seat queue
    /// with `Event`, which is what makes the data-device event precede the
    /// corresponding `wl_keyboard.enter` without a cross-thread race.
    Selection(SelectionUpdate),
    /// Selection offers stop accepting transfers as soon as keyboard focus
    /// leaves the client. No wire event is attached to that boundary; the
    /// client learns the next selection when it next gains focus.
    SelectionFocusLost(u64),
    /// A replaced selection source is told exactly once. The identity includes
    /// a generation so an object id destroyed and reused before the seat
    /// worker runs cannot receive somebody else's cancellation.
    DataSourceCancelled(DataSourceIdentity),
    /// Forward one bounded selection-transfer descriptor to its source.
    DataSourceSend {
        source: DataSourceIdentity,
        mime_type: String,
        file: TransferEndpoint,
    },
    /// One runtime operation invalidated these imported xdg-foreign handles.
    /// Each generation makes the queued batch harmless after the client
    /// destroys and reuses an imported object's id.
    ForeignDestroyed(Vec<ForeignImportIdentity>),
    /// One xdg-foreign export disappeared beneath these portal-owned dialog
    /// relationships. The manager generation prevents an object id destroyed
    /// and reused before delivery from receiving stale state.
    PortalDialogsStandalone(Vec<PortalDialogNotice>),
    /// The answer to one open-with request (open_with.rs), addressed by
    /// the choice object's identity, so a destroyed and reused id never
    /// receives another request's answer.
    PortalChoice(PortalChoiceIdentity, ChoiceAnswer),
    /// One menu already taken down: tell its client. Named BOTH ways, and
    /// both are needed. The wl_surface is what the registrations are keyed on
    /// and what the scene places a popup by; the xdg_popup is what the event
    /// is addressed to, and carrying it is what lets the seat thread prove the
    /// surface still wears the menu this was about — an id is not an identity,
    /// and a client may destroy one popup and get the next in a single buffer.
    ///
    /// Here rather than on the layout channel because this is the seat's
    /// business: it answers a press, and it travels with the press's own
    /// events so a client cannot see the two out of order.
    PopupDone {
        surface: u32,
        popup: u32,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DataSourceIdentity {
    pub client: u64,
    pub object: u32,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ForeignImportIdentity {
    pub client: u64,
    pub object: u32,
    pub generation: u64,
}

/// What became of an addressed `send`. Three outcomes rather than a bool,
/// because "the window did not move" has two causes a caller has to tell
/// apart: an id naming nothing, which is a spelling to fix, and a window that
/// is family, where the thing to move is the parent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sent {
    Done,
    NoWindow,
    /// The family's root, as the layout knows it and as the caller can say it.
    /// Both, because the refusal has to ask about one and print the other, and
    /// resolving the name here rather than at the answer keeps `apply` from
    /// having to invent one for a window the scene no longer names.
    FollowsParent {
        root: SurfaceKey,
        named: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PortalManagerIdentity {
    pub client: u64,
    pub object: u32,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PortalDialogNotice {
    pub manager: PortalManagerIdentity,
    pub surface: u32,
    pub revision: u64,
}

/// One open-with request's choice object.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PortalChoiceIdentity {
    pub client: u64,
    pub object: u32,
    pub generation: u64,
}

/// What an open-with request comes to: the handler the person picked,
/// once root accepted its start; the card cancelled, by the person or
/// another overlay, or expired; or no card shown, or a start refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChoiceAnswer {
    Chosen(&'static str),
    Cancelled,
    Refused,
}

/// An open-with request as the server admitted it: the handlers, the caller
/// and the file each already checked against open_with.rs's rules.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChoiceRequest {
    pub identity: PortalChoiceIdentity,
    pub handlers: crate::open_with::Handlers,
    pub caller: String,
    pub file: String,
}

/// Where the one live open-with request is.
enum ChoiceStage {
    /// Root has not said whether its handlers are installed.
    Asking(ChoiceRequest, Instant),
    /// The card is up.
    Shown(PortalChoiceIdentity),
    /// A handler was picked and its start sent; root's answer is awaited.
    Starting {
        identity: PortalChoiceIdentity,
        name: &'static str,
        base: u64,
        since: Instant,
    },
}

impl ChoiceStage {
    fn identity(&self) -> PortalChoiceIdentity {
        match self {
            Self::Asking(request, _) => request.identity,
            Self::Shown(identity) | Self::Starting { identity, .. } => *identity,
        }
    }
}

/// How long a request waits for root's installed set before it is refused.
const CHOICE_ASKING: Duration = Duration::from_secs(3);
/// How long a picked handler's start waits for root's answer.
const CHOICE_STARTING: Duration = Duration::from_secs(15);

#[derive(Debug, Eq, PartialEq)]
pub enum ToplevelParentError {
    InvalidParent,
    Failed(String),
}

struct ForeignExport {
    surface: SurfaceKey,
    imports: BTreeSet<ForeignImportIdentity>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ToplevelParentSource {
    Local,
    Foreign(ForeignImportIdentity),
    Portal {
        handle: String,
        manager: PortalManagerIdentity,
        revision: u64,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ToplevelParent {
    source: ToplevelParentSource,
    parent: SurfaceKey,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PortalDialog {
    manager: PortalManagerIdentity,
}

/// A selection whose source is this compositor.
struct OwnedSelection {
    identity: DataSourceIdentity,
    bytes: Arc<Vec<u8>>,
    kind: OwnedKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OwnedKind {
    /// The VM bridge's import, which an export may read back.
    Text,
    /// Print's `image/png`, which is not text to any reader.
    Picture,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectionSource {
    pub identity: DataSourceIdentity,
    pub mime_types: Arc<Vec<String>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectionUpdate {
    pub revision: u64,
    pub source: Option<SelectionSource>,
}

pub struct SelectionChange {
    pub update: SelectionUpdate,
    /// A replaced source on the requesting client's own connection. It is
    /// returned so that dispatch can send `cancelled` before the selection
    /// events caused by the same request; cross-client cancellation still
    /// travels on the old source's seat queue.
    pub local_cancel: Option<DataSourceIdentity>,
}

/// What taking one popup down needs, in a place more than one thread reaches.
///
/// A client's `objects` map belongs to its dispatch thread, and a dismissal now
/// begins with a press the input path saw against a client that may be sending
/// nothing. Keyed by wl_surface, which both ends already hold.
pub struct PopupRegistration {
    /// The xdg_popup object, which is what `popup_done` is addressed to.
    pub popup: u32,
    pub tracker: Arc<Mutex<ConfigureTracker>>,
    /// Whether td has told this popup it is over.
    ///
    /// Separate from the shell's `grabbed` because a dismissed grabbing popup
    /// is neither of the two answers a chain check wants: it held a grab, so
    /// "did not grab" is the wrong refusal, and it cannot hold one now, so
    /// accepting is wrong too. The protocol gives that case its own outcome — a
    /// child grabbing under it "will be immediately dismissed" — which needs
    /// the state to be three-valued.
    ///
    /// CLEARED when td configures the popup again, which is not
    /// `configure_sent`'s rule and deliberately so. That one records a fact
    /// about the object's life, which the protocol scopes that way; this one is
    /// read as "can it hold a grab NOW", and a menu td has just agreed to place
    /// again can.
    ///
    /// ONE copy, written by whichever thread takes the menu down and read by
    /// the dispatch thread. Two would be two places to leave it stale.
    pub dismissed: bool,
}

pub type PopupRegistrations = Arc<Mutex<BTreeMap<u32, PopupRegistration>>>;

enum KeyboardChannel {
    Open(SyncSender<KeyboardDelivery>),
    Overflowed,
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KeyboardQueueResult {
    Sent,
    Overflowed,
    Closed,
}

impl KeyboardSender {
    fn try_send_event(&self, event: RoutedKeyboardEvent) -> KeyboardQueueResult {
        if !self.keyboard_active.load(Ordering::Acquire) {
            return KeyboardQueueResult::Sent;
        }
        self.try_send(KeyboardDelivery::Event(event))
    }

    fn try_send_pointer(&self, frame: RoutedPointerFrame) -> KeyboardQueueResult {
        if !self.pointer_active.load(Ordering::Acquire) {
            return KeyboardQueueResult::Sent;
        }
        self.try_send(KeyboardDelivery::Pointer(frame))
    }

    fn try_send_selection(&self, delivery: KeyboardDelivery) -> KeyboardQueueResult {
        if !self.data_device_active.load(Ordering::Acquire) {
            return KeyboardQueueResult::Sent;
        }
        self.try_send(delivery)
    }

    /// A transfer request is authored by ANOTHER client. A full source queue
    /// refuses that one request without poisoning the source's whole seat
    /// channel, otherwise a destination could disconnect the clipboard owner
    /// by issuing 65 receives before it ran.
    fn try_send_transient(&self, delivery: KeyboardDelivery) -> KeyboardQueueResult {
        let mut channel = match self.channel.lock() {
            Ok(channel) => channel,
            Err(poisoned) => poisoned.into_inner(),
        };
        match &*channel {
            KeyboardChannel::Open(sender) => match sender.try_send(delivery) {
                Ok(()) => KeyboardQueueResult::Sent,
                Err(TrySendError::Full(_)) => KeyboardQueueResult::Overflowed,
                Err(TrySendError::Disconnected(_)) => {
                    *channel = KeyboardChannel::Closed;
                    KeyboardQueueResult::Closed
                }
            },
            KeyboardChannel::Overflowed => KeyboardQueueResult::Overflowed,
            KeyboardChannel::Closed => KeyboardQueueResult::Closed,
        }
    }

    fn try_send(&self, delivery: KeyboardDelivery) -> KeyboardQueueResult {
        let mut channel = match self.channel.lock() {
            Ok(channel) => channel,
            Err(poisoned) => poisoned.into_inner(),
        };
        match &*channel {
            KeyboardChannel::Open(sender) => match sender.try_send(delivery) {
                Ok(()) => KeyboardQueueResult::Sent,
                Err(TrySendError::Full(_)) => {
                    *channel = KeyboardChannel::Overflowed;
                    KeyboardQueueResult::Overflowed
                }
                Err(TrySendError::Disconnected(_)) => {
                    *channel = KeyboardChannel::Closed;
                    KeyboardQueueResult::Closed
                }
            },
            KeyboardChannel::Overflowed => KeyboardQueueResult::Overflowed,
            KeyboardChannel::Closed => KeyboardQueueResult::Closed,
        }
    }

    fn close(&self) {
        let mut channel = match self.channel.lock() {
            Ok(channel) => channel,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !matches!(*channel, KeyboardChannel::Overflowed) {
            *channel = KeyboardChannel::Closed;
        }
    }
}

pub struct KeyboardSubscription {
    receiver: Receiver<KeyboardDelivery>,
    stop: KeyboardSubscriptionStop,
}

impl KeyboardSubscription {
    pub fn split(self) -> (Receiver<KeyboardDelivery>, KeyboardSubscriptionStop) {
        (self.receiver, self.stop)
    }
}

/// `BTN_LEFT`. The only button a drag answers to: the others are a client's
/// to interpret, and a band has no client to hand them to.
const POINTER_BUTTON_LEFT: u32 = 272;

/// Evidence of one completed paint, not permission to perform an operation.
#[allow(dead_code, reason = "trusted authority request consumer follows")]
pub(crate) struct PresentedRequest {
    request: crate::authority::consent::Request,
    completed: u128,
}

#[allow(dead_code, reason = "trusted authority request consumer follows")]
impl PresentedRequest {
    pub fn completed(&self) -> u128 {
        self.completed
    }
    pub fn request(&self) -> &crate::authority::consent::Request {
        &self.request
    }
    pub fn into_request(self) -> crate::authority::consent::Request {
        self.request
    }
}

#[derive(Default)]
struct PointerFailures {
    first: Option<String>,
    truncated: bool,
}

impl PointerFailures {
    fn record(&mut self, admission: &crate::allocation::Alloc, error: String) {
        let Some(first) = &mut self.first else {
            self.first = Some(error);
            return;
        };
        if self.truncated {
            return;
        }
        let Some(extra) = error.len().checked_add("; ".len()) else {
            self.truncated = true;
            return;
        };
        self.truncated = crate::allocation::reserve_string_in(admission, first, extra)
            .and_then(|()| crate::allocation::push_str_in(admission, first, "; "))
            .and_then(|()| crate::allocation::push_str_in(admission, first, &error))
            .is_err();
    }
}

/// The client frames submitted while a suspend's lock was owed, counted
/// per suspend (td-compositor/DESIGN.md item 7). Each call takes resume
/// detection's `(owed, suspends seen)`, or none outside the paired
/// profile, and a newer suspend starts the count again.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ResumeFrames {
    /// The suspend the count is for.
    resume: u64,
    frames: u64,
}

impl ResumeFrames {
    fn catch_up(&mut self, resumes: u64) {
        if resumes != self.resume {
            *self = Self {
                resume: resumes,
                frames: 0,
            };
        }
    }

    /// A public paint reached the backend.
    fn submitted(&mut self, seen: Option<(bool, u64)>) {
        if let Some((owed, resumes)) = seen {
            self.catch_up(resumes);
            if owed {
                self.frames = self.frames.saturating_add(1);
            }
        }
    }

    /// The suspends seen and the last one's count.
    fn state(&mut self, seen: Option<(bool, u64)>) -> (u64, u64) {
        if let Some((_, resumes)) = seen {
            self.catch_up(resumes);
        }
        (self.resume, self.frames)
    }
}

pub struct Runtime {
    pub(crate) admission: crate::allocation::Alloc,
    desktop: crate::desktop::Seat,
    scene: Scene,
    attention_enabled: bool,
    /// Where frames go. Held through the trait alone, so a second backend is
    /// a constructor argument rather than a change to anything here.
    backend: Box<dyn OutputBackend + Send>,
    /// Scratch frame the readbacks re-render into, kept so a capture or an
    /// observation allocates it once rather than per call.
    comparison: Vec<u8>,
    /// What the next paint will tell the backend about what changed. The
    /// backend discovers ordinary damage itself, so this carries only the
    /// case it cannot: pixels the compositor did not write and its shadow
    /// copy therefore cannot see.
    owed_damage: Damage,
    /// Hold new submissions until the driver's reset has finished.
    resetting: bool,
    /// What the retained frame lacks: `None` when it may differ anywhere
    /// from the scene, which every request but a refilled client commit
    /// says; otherwise only the output damage refilled commits named since
    /// the last successful paint. A paint may then redraw just that.
    owed_clip: Option<DamageRegion>,
    /// Paints that redrew only `owed_clip`.
    #[cfg(test)]
    clipped_paints: usize,
    /// The latest requested paint's answer, or None before a paint, while
    /// pending, or after failure. No `Presented` default, so observing
    /// `Presented` proves a paint answered it, which a default would make
    /// unfalsifiable — fbdev has no other answer to give. A `Queued(frame)`
    /// answer becomes `Presented` when that frame's completion arrives and
    /// no later request has replaced it.
    last_submission: Option<Submission>,
    /// A backend that answers `Queued` takes one frame at a time: while this
    /// is set a repaint is OWED rather than taken, and the completion that
    /// clears it takes the owed one. That is what coalesces a burst of
    /// commits into one frame per vblank instead of a queue of stale ones.
    in_flight: Option<InFlight>,
    /// Frames the watchdog put on glass by modeset, whose completions may
    /// still arrive. Only these are accepted late: the kernel sends one
    /// completion per flip, so any other that is not the frame in flight is
    /// one this runtime cannot place.
    recovered: VecDeque<FrameId>,
    /// The newest recovered frame forgotten to keep `recovered` bounded. A
    /// completion at or below it is late beyond memory, not unknown: a
    /// guest paused across many stalls delivers exactly that burst.
    evicted: Option<FrameId>,
    /// Consecutive failed recoveries of the frame in flight.
    failed_recoveries: u32,
    /// Whether the watchdog's last attempt at an owed paint failed, so a
    /// paint that keeps failing is reported once rather than every tick.
    owed_paint_failing: bool,
    /// Successful paints so far: the epoch of the newest one.
    paints: u64,
    /// The newest paint known to be on glass. `presented` is the same number
    /// for waiters that cannot take this runtime's lock.
    on_glass: u64,
    /// Epoch of the last completed page flip. A synchronous paint can
    /// advance on_glass without waiting for a display refresh.
    last_flip_epoch: u64,
    presented: Arc<PresentationClock>,
    /// Frame callbacks held until the paint showing their commit is on
    /// glass: per client, oldest first, each with that paint's epoch.
    paced_callbacks: BTreeMap<u64, VecDeque<(u64, u32)>>,
    /// Callbacks a configure worker has taken and not yet written, per
    /// client. Still the client's to bound, and what a newer callback must
    /// not overtake.
    paced_in_transit: BTreeMap<u64, usize>,
    /// `Super+q`'s polite close, per client by wl_surface, until the
    /// client's configure worker sends each `xdg_toplevel.close`.
    close_requests: BTreeMap<u64, BTreeSet<u32>>,
    headless_output: Option<crate::headless::OutputStamp>,
    headless_action: u64,
    clipboard_control: Option<ClipboardControl>,
    /// Only live headless clients, with no retained event journal.
    headless_commits: BTreeMap<u64, ClientCommit>,
    layout: Arc<BTreeMap<SurfaceKey, ViewLayout>>,
    subscribers: BTreeMap<u64, LayoutSubscriber>,
    /// Each connected client's popup registrations, by client.
    ///
    /// The compositor now takes menus down on its own initiative, and the two
    /// halves of doing that must not be split across threads: the pixels leave
    /// the scene here, and the record that says the menu is over has to leave
    /// with them. Held so that both happen inside one call on one thread —
    /// otherwise a client's commit lands in the gap and paints back a menu
    /// nothing will take down again.
    ///
    /// A handle to the CLIENT's map rather than a copy of it, so the dispatch
    /// thread reading `dismissed` and this writing it are the same bit.
    popup_registrations: BTreeMap<u64, PopupRegistrations>,
    keyboard: KeyboardState,
    pointer: PointerState,
    keyboard_subscribers: BTreeMap<u64, KeyboardSender>,
    /// The one seat's clipboard selection. Pixels and shell objects are
    /// client-local; this is deliberately not, because the protocol's purpose
    /// is transferring an offer between the focused client and its source.
    selection: Option<SelectionSource>,
    selection_revision: u64,
    vm_revision: u64,
    /// The selection's bytes when this compositor is its source (client
    /// zero): the VM bridge's imported text or Print's picture.
    owned_selection: Option<OwnedSelection>,
    clipboard_writer: Option<SyncSender<crate::vm_bridge::ClipboardWrite>>,
    /// Print's worker, and whether it can save in the home folder.
    screenshots: Option<(SyncSender<crate::screenshot::Job>, bool)>,
    agent_capture_enabled: bool,
    agent_serial: u64,
    agent_launch: Option<Instant>,
    /// The volume keys' queue to the audio control thread, while it runs.
    audio: Option<SyncSender<crate::audio::Key>>,
    /// The output as the audio threads last read it, for the bar's field;
    /// `None` without them, which leaves the field off the bar.
    audio_shown: Option<crate::audio::Reading>,
    /// When the bar's screenshot notice gives way to the status line.
    notice_until: Option<std::time::Instant>,
    /// The last started application's outcome, which the authority worker
    /// keeps current; none in the direct profile.
    application_outcome: Option<crate::authority::Application>,
    /// The image's launcher table, which the card and a control `launch`
    /// name applications from; empty in the direct profile.
    launcher_rows: Vec<crate::launcher_table::Row>,
    /// Root's installed set, and the change of it the card last took.
    installed: Option<(crate::authority::Installed, Option<u64>)>,
    /// A launch from the card waiting for its window: which application,
    /// and its state.
    launch: Option<(crate::launcher_table::Row, crate::launcher::PendingLaunch)>,
    /// What starts a handler the open-with card's person picked: the
    /// paired authority, none in the direct profile.
    starter: Option<crate::authority::Launcher>,
    /// The one open-with request, while it lives.
    choice: Option<ChoiceStage>,
    /// When the last card closed, and how many in a row closed without a
    /// pick, which the gap before the next doubles with.
    choice_closed: Option<(Instant, u32)>,
    backlight: Option<td_backlight::Panel>,
    /// xdg-foreign handles are compositor-wide bearer capabilities. The
    /// object maps stay on their owning client threads; this registry carries
    /// only the cross-client identity and relationship needed to resolve one.
    foreign_exports: BTreeMap<String, ForeignExport>,
    foreign_imports: BTreeMap<ForeignImportIdentity, String>,
    /// The effective xdg_toplevel parent, whether named by the local shell or
    /// by xdg-foreign. One map is what makes either request replace the other
    /// and gives mapping, focus, and unmapping lifecycle one answer to read.
    toplevel_parents: BTreeMap<SurfaceKey, ToplevelParent>,
    /// Manager ownership outlives a mapped parent relationship: an empty or
    /// revoked handle is still a standalone modal portal dialog, and a later
    /// ordinary parent request must not let a stale manager dismiss somebody
    /// else's relationship. Scene state carries placement; this map carries
    /// the manager generation which authorizes its lifetime.
    portal_dialogs: BTreeMap<SurfaceKey, PortalDialog>,
    pending_paint: bool,
    /// A cursor refusal gave the pointer back to the frame since the last
    /// paint, which owes the paint that draws it.
    pointer_handed_back: bool,
    /// When the next vblank is, from the completions' stamps.
    frame_clock: crate::frame_clock::FrameClock,
    /// When a staged cursor change is committed if no frame carries it
    /// first; mirrored into `clock_wake` for the thread that keeps it.
    cursor_deadline: Option<Instant>,
    clock_wake: Option<&'static crate::frame_clock::ClockWake>,
    #[cfg(test)]
    test_now: Option<Instant>,
    /// What the cursor plane shows, `None` while it is clear.
    plane_shows: Option<PlaneShown>,
    /// The first paint since which every frame was public and left the
    /// pointer to the cursor plane. The plane shows nothing until it is on
    /// glass, so it never doubles a drawn pointer or rides over a private
    /// screen still shown.
    pointer_free_since: Option<u64>,
    /// Resume detection, which a repaint that could show a client asks
    /// first (td-compositor/DESIGN.md item 7); the paired profile's alone.
    resume: Option<Arc<crate::input::Resume>>,
    /// Client frames submitted while the last suspend's lock was owed,
    /// and which suspend they count for: the guard behind "no new client
    /// frame between the resume and the lock" (`resume-state`).
    resume_frames: ResumeFrames,
    /// A compound-surface commit holds the runtime lock across every scene
    /// mutation and settles once. Calls made inside it record what they owe
    /// here instead of exposing a parent frame before its synchronized
    /// children.
    compound_settle: Option<CompoundSettle>,
    /// One configured application-window oracle. App ids are compared at the
    /// request boundary and only matching surface keys are retained; a client
    /// string never becomes compositor state. Keys remain after publication so
    /// the launcher can activate the service-owned application without spawning
    /// a second process over its state.
    application_ready: Option<ApplicationReady>,
    /// Per-connection monotonic counters. The dispatch thread owns the live
    /// objects; atomics let the runtime snapshot the matching client at the
    /// exact painted-content transition without taking a client-local lock.
    client_resources: BTreeMap<
        u64,
        (
            Arc<ClientResourceHighWater>,
            Option<crate::quit_target::Target>,
        ),
    >,
    /// Each live surface's generation, stamped from `next_surface_generation`
    /// when it is created and again when its scene role goes
    /// (`retire_surface`). An entry goes with its surface
    /// (`forget_surface`) and a client's with its registration, so the
    /// table is bounded by the clients' live objects.
    surface_generations: BTreeMap<SurfaceKey, u64>,
    next_surface_generation: u64,
    /// Each client's held dmabufs (`lease_dmabuf`), at most
    /// `MAX_CLIENT_LEASES` a client.
    leases: BTreeMap<u64, Vec<Lease>>,
    /// Buffers whose leases ended, waiting for the client's configure
    /// worker to give them back.
    lease_releases: BTreeMap<u64, VecDeque<(u32, u64)>>,
    /// Commit transactions waiting on a fence or behind one, in commit
    /// order across every client (`submit_commit`).
    held: Vec<HeldCommit>,
    /// Surfaces whose next committed buffer is read whole: a fence expired
    /// on the buffer its damage was drawn against.
    read_whole: Vec<SurfaceKey>,
    /// Surfaces given a `wl_subsurface` since their role ended or before
    /// they had one: a commit decided while they were role-less applies to
    /// the subsurface's contents (`has_subsurface_role`).
    subsurface_roles: BTreeSet<SurfaceKey>,
    /// What runtime-applied commits left for each client's dispatch thread.
    client_mail: BTreeMap<u64, Vec<ClientMail>>,
    /// Effects of a runtime-applied commit, reused.
    deferred_effects: Vec<DeferredEffect>,
    /// Each client's run of fences that passed their bound.
    fence_expiries: BTreeMap<u64, u8>,
    /// Clients the runtime asked their configure workers to disconnect.
    disconnects: BTreeSet<u64>,
    fence_wake: Option<std::io::PipeWriter>,
    /// Each client's copies of its dmabuf surfaces for CPU composition
    /// (`copier.rs`): one entry per surface that showed a dmabuf, gone with
    /// the surface or the client.
    copies: BTreeMap<u64, crate::copier::ClientCopies>,
    /// Starts a client's copy worker when its first copy is queued.
    copy_workers: Option<crate::copier::CopyWorkers>,
    next_copy_ticket: u64,
    /// The dmabuf feedback every client is told, when the compositor names
    /// a render node; with none, `zwp_linux_dmabuf_v1` is not advertised.
    dmabuf_feedback: Option<Arc<crate::dmabuf::Feedback>>,
    dmabuf_test_mode: bool,
    /// Copy destinations to refuse, as an exhausted host would.
    #[cfg(test)]
    refused_destinations: usize,
    /// The window a press picked up, held until the button is released.
    /// Nothing in the pointer model carries it: neither press a drag begins
    /// with is delivered, so no client is told any of this.
    dragging: Option<Drag>,
    /// A free press landed on the bar's launcher button in the last pointer
    /// report. The input adapter takes it and opens the overlay through the
    /// same door `Super+Enter` uses, which is what keeps its keyboard capture
    /// and any launch outside this lock.
    launcher_button: bool,
    pointer_in_margin: bool,
    /// A press on the bar's audio field, for the adapter to start the
    /// sound panel as `launcher_button` asks it to open the launcher.
    mixer_button: bool,
    display: DisplayPower,
}

/// Display sleep (td-compositor/DESIGN.md, "Display sleep").
struct DisplayPower {
    /// The backend's idle limit, `None` for never.
    idle: Option<Duration>,
    last_input: Instant,
    /// The attention menu's `D`, taken once its screen has closed.
    requested: bool,
    /// The backend turned the display off; every paint is owed until input
    /// wakes it.
    asleep: bool,
    /// Input requested a wake but no frame has reached glass yet.
    waking: bool,
}

#[derive(Default)]
struct ClientCommit {
    number: u64,
    valid: bool,
}

#[derive(Default)]
struct ClipboardControl {
    number: u64,
    hold: Option<ClipboardHold>,
}

struct ClipboardHold {
    number: u64,
    window: u64,
    receiver: SurfaceKey,
    source: DataSourceIdentity,
    deadline: std::time::Instant,
    stage: ClipboardStage,
}

enum ClipboardStage {
    Armed,
    Held {
        mime_type: String,
        file: TransferEndpoint,
    },
    Released,
    Dropped,
    Expired,
    Invalidated,
    Failed,
}

impl ClipboardStage {
    fn word(&self) -> &'static str {
        match self {
            Self::Armed => "armed",
            Self::Held { .. } => "held",
            Self::Released => "released",
            Self::Dropped => "dropped",
            Self::Expired => "expired",
            Self::Invalidated => "invalidated",
            Self::Failed => "failed",
        }
    }

    fn active(&self) -> bool {
        matches!(self, Self::Armed | Self::Held { .. })
    }
}

/// What the cursor plane was last told to show, and where.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PlaneShown {
    identity: CursorIdentity,
    corner: (i64, i64),
}

#[derive(Default)]
struct CompoundSettle {
    paint: bool,
    /// A refilled commit owes a paint of `owed_clip` alone.
    paint_contents: bool,
    focus: bool,
    layout_changed: bool,
    application_ready: Option<(SurfaceKey, SurfaceKey, [usize; 2])>,
}

struct ApplicationReady {
    expected_app_id: String,
    expected_content_rgbs: [[u8; 3]; 2],
    candidates: BTreeSet<SurfaceKey>,
    /// Latest bounded color counts for surfaces owned by a candidate client.
    /// A child may commit before its synchronized parent edge takes effect;
    /// the parent commit attributes this retained observation when it makes
    /// the child part of the painted compound tree.
    surface_content: BTreeMap<SurfaceKey, [usize; 2]>,
    diagnosed_messages: usize,
    wake: SyncSender<ApplicationEvidence>,
    /// Client whose rendered content satisfied the one-shot application
    /// observer. Cursor evidence must come from this same connection: another
    /// matching toplevel is a launch candidate, not authority for this proof.
    published_client: Option<u64>,
    /// False until the proved client is published, then latched false when
    /// that exact Wayland connection departs. The readiness socket consults
    /// it for every caller, so one-shot pixels cannot outlive their client.
    connection_live: Arc<AtomicBool>,
    cursor_wake: Option<SyncSender<ApplicationCursorEvidence>>,
    cursor_published: bool,
    /// Readiness accepted before the paint showing it reached the glass,
    /// and the epoch of that paint. Evidence is about the SCREEN, so under a
    /// backend that answers `Queued` it waits for the completion.
    unpresented: Option<(SurfaceKey, SurfaceKey, [usize; 2], u64)>,
    /// The epoch a cursor drawn for the proved client waits on, likewise.
    cursor_due: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ApplicationEvidence {
    pub app_id: String,
    pub content_rgbs: [[u8; 3]; 2],
    pub content_pixels: [usize; 2],
    pub resources: ClientResourceSnapshot,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ApplicationCursorEvidence {
    pub app_id: String,
    pub width: usize,
    pub height: usize,
}

/// How far the pointer must leave the press point, on either axis, before a
/// drag aims at anything. A press alone must not move a window and a click on
/// a title bar must stay a click; eight pixels is what a hand does holding a
/// button down, and it is GTK's `gtk-dnd-drag-threshold` default.
const DRAG_THRESHOLD: i32 = 8;

/// A drag in progress, and what holds it open: a band drag by the BUTTON
/// alone, an Alt drag by the modifier as well.
struct Drag {
    key: SurfaceKey,
    held_by_alt: bool,
    /// Where the button went down, and whether the pointer has since left
    /// `DRAG_THRESHOLD` of it.
    press: (i32, i32),
    escaped: bool,
}

impl Drag {
    /// The window this drag aims, once the pointer has left the press point far
    /// enough to mean it. `None` until then, which is what keeps a click a
    /// click.
    ///
    /// LATCHED, because not aiming leaves the last block STANDING rather than
    /// clearing it: a block is recomputed only where this answers, so a drag
    /// that un-aimed on the way home would promise a landing the pointer had
    /// left and the release would take it. Before the latch nothing has been
    /// promised, which is what makes skipping safe at all.
    ///
    /// Per AXIS rather than by true distance, as GTK is: no multiply, so no
    /// overflow to reason about.
    fn aiming_from(&mut self, at: (i32, i32)) -> Option<SurfaceKey> {
        let left = |now: i32, then: i32| now.abs_diff(then) > DRAG_THRESHOLD.unsigned_abs();
        self.escaped = self.escaped || left(at.0, self.press.0) || left(at.1, self.press.1);
        self.escaped.then_some(self.key)
    }
}

impl Runtime {
    pub fn new(backend: impl OutputBackend + Send + 'static) -> Runtime {
        let display = DisplayPower {
            idle: backend.idle_sleep(),
            last_input: Instant::now(),
            requested: false,
            asleep: false,
            waking: false,
        };
        let mut scene = Scene::new();
        scene.set_cursor_plane(backend.cursor_plane());
        Runtime {
            admission: crate::allocation::Alloc::UNLIMITED,
            scene,
            desktop: Default::default(),
            attention_enabled: false,
            backend: Box::new(backend),
            comparison: Vec::new(),
            owed_damage: Damage::Unknown,
            resetting: false,
            owed_clip: None,
            #[cfg(test)]
            clipped_paints: 0,
            last_submission: None,
            in_flight: None,
            recovered: VecDeque::new(),
            evicted: None,
            failed_recoveries: 0,
            owed_paint_failing: false,
            paints: 0,
            on_glass: 0,
            last_flip_epoch: 0,
            presented: Arc::new(PresentationClock::default()),
            paced_callbacks: BTreeMap::new(),
            paced_in_transit: BTreeMap::new(),
            close_requests: BTreeMap::new(),
            headless_output: None,
            headless_action: 0,
            clipboard_control: None,
            headless_commits: BTreeMap::new(),
            layout: Arc::new(BTreeMap::new()),
            subscribers: BTreeMap::new(),
            popup_registrations: BTreeMap::new(),
            keyboard: KeyboardState::default(),
            pointer: PointerState::default(),
            keyboard_subscribers: BTreeMap::new(),
            selection: None,
            selection_revision: 0,
            vm_revision: 1,
            owned_selection: None,
            clipboard_writer: None,
            screenshots: None,
            agent_capture_enabled: false,
            agent_serial: 0,
            agent_launch: None,
            audio: None,
            audio_shown: None,
            notice_until: None,
            application_outcome: None,
            launcher_rows: Vec::new(),
            installed: None,
            launch: None,
            starter: None,
            choice: None,
            choice_closed: None,
            backlight: None,
            foreign_exports: BTreeMap::new(),
            foreign_imports: BTreeMap::new(),
            toplevel_parents: BTreeMap::new(),
            portal_dialogs: BTreeMap::new(),
            pending_paint: false,
            pointer_handed_back: false,
            frame_clock: crate::frame_clock::FrameClock::new(Instant::now()),
            cursor_deadline: None,
            clock_wake: None,
            #[cfg(test)]
            test_now: None,
            plane_shows: None,
            pointer_free_since: None,
            resume: None,
            resume_frames: ResumeFrames::default(),
            compound_settle: None,
            application_ready: None,
            client_resources: BTreeMap::new(),
            surface_generations: BTreeMap::new(),
            next_surface_generation: 1,
            leases: BTreeMap::new(),
            lease_releases: BTreeMap::new(),
            held: Vec::new(),
            read_whole: Vec::new(),
            subsurface_roles: BTreeSet::new(),
            client_mail: BTreeMap::new(),
            deferred_effects: Vec::new(),
            fence_expiries: BTreeMap::new(),
            disconnects: BTreeSet::new(),
            fence_wake: None,
            copies: BTreeMap::new(),
            copy_workers: None,
            next_copy_ticket: 0,
            dmabuf_feedback: None,
            dmabuf_test_mode: false,
            #[cfg(test)]
            refused_destinations: 0,
            dragging: None,
            launcher_button: false,
            pointer_in_margin: false,
            mixer_button: false,
            display,
        }
    }

    #[cfg(test)]
    pub(crate) fn watch_application(
        &mut self,
        expected_app_id: String,
        expected_content_rgbs: [[u8; 3]; 2],
        wake: SyncSender<ApplicationEvidence>,
    ) -> Result<(), String> {
        self.watch_application_inner(
            expected_app_id,
            expected_content_rgbs,
            wake,
            None,
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub(crate) fn watch_application_with_cursor(
        &mut self,
        expected_app_id: String,
        expected_content_rgbs: [[u8; 3]; 2],
        wake: SyncSender<ApplicationEvidence>,
        cursor_wake: SyncSender<ApplicationCursorEvidence>,
        connection_live: Arc<AtomicBool>,
    ) -> Result<(), String> {
        self.watch_application_inner(
            expected_app_id,
            expected_content_rgbs,
            wake,
            Some(cursor_wake),
            connection_live,
        )
    }

    fn watch_application_inner(
        &mut self,
        expected_app_id: String,
        expected_content_rgbs: [[u8; 3]; 2],
        wake: SyncSender<ApplicationEvidence>,
        cursor_wake: Option<SyncSender<ApplicationCursorEvidence>>,
        connection_live: Arc<AtomicBool>,
    ) -> Result<(), String> {
        if self.application_ready.is_some() {
            return Err("application-window observer is already configured".to_string());
        }
        self.application_ready = Some(ApplicationReady {
            expected_app_id,
            expected_content_rgbs,
            candidates: BTreeSet::new(),
            surface_content: BTreeMap::new(),
            diagnosed_messages: 0,
            wake,
            published_client: None,
            connection_live,
            cursor_wake,
            cursor_published: false,
            unpresented: None,
            cursor_due: None,
        });
        Ok(())
    }

    pub(crate) fn register_client_resources(
        &mut self,
        client: u64,
        resources: Arc<ClientResourceHighWater>,
    ) -> Result<(), String> {
        if self.client_resources.contains_key(&client) {
            return Err(format!(
                "client {client} registered resource telemetry more than once"
            ));
        }
        self.client_resources.insert(client, (resources, None));
        if self.headless_output.is_some() {
            self.headless_commits
                .insert(client, ClientCommit::default());
        }
        Ok(())
    }

    pub(crate) fn set_quit_target(&mut self, client: u64, target: crate::quit_target::Target) {
        if let Some((_, slot)) = self.client_resources.get_mut(&client) {
            *slot = Some(target);
        }
    }

    pub(crate) fn focused_quit_target(&self) -> Option<crate::quit_target::Target> {
        if self.scene.modal() || self.resume_withholds() || self.scene.portal_modal().is_some() {
            return None;
        }
        let surface = self.topmost_parented(self.scene.focused()?);
        self.client_resources
            .get(&surface.client)?
            .1
            .as_ref()?
            .duplicate()
    }

    pub(crate) fn unregister_client_resources(&mut self, client: u64) {
        self.client_resources.remove(&client);
        self.headless_commits.remove(&client);
        self.surface_generations
            .retain(|key, _| key.client != client);
        // A departed client is owed nothing back.
        self.leases.remove(&client);
        self.lease_releases.remove(&client);
        self.held.retain(|held| held.client != client);
        self.client_mail.remove(&client);
        self.read_whole.retain(|key| key.client != client);
        self.subsurface_roles.retain(|key| key.client != client);
        self.fence_expiries.remove(&client);
        self.disconnects.remove(&client);
        // Its worker's wake goes with it, which ends the worker and with it
        // the helper.
        self.copies.remove(&client);
    }

    /// Whether `client` is still connected, which a commit transaction
    /// asks before it applies.
    pub(crate) fn client_registered(&self, client: u64) -> bool {
        self.client_resources.contains_key(&client)
    }

    /// The generation a commit step records for `key`, 0 for a key the
    /// runtime holds none for.
    pub(crate) fn surface_generation(&self, key: SurfaceKey) -> u64 {
        self.surface_generations.get(&key).copied().unwrap_or(0)
    }

    /// Whether `target` still names the surface its step was decided for.
    pub(crate) fn surface_is(&self, target: crate::commit::Target) -> bool {
        self.surface_generation(target.key) == target.generation
    }

    /// A new `wl_surface`: a generation no earlier surface on the key had.
    pub(crate) fn register_surface(&mut self, key: SurfaceKey) {
        self.retire_surface(key);
    }

    /// The role that put the surface `key` in the scene went, or td took
    /// it down outside a commit: a step decided before applies nothing.
    pub(crate) fn retire_surface(&mut self, key: SurfaceKey) {
        let generation = self.next_surface_generation;
        self.next_surface_generation = generation.wrapping_add(1).max(1);
        self.surface_generations.insert(key, generation);
        self.subsurface_roles.remove(&key);
    }

    /// `key` was given a `wl_subsurface`. Its role-less commits still
    /// waiting in the client's queue were the client's latest contents
    /// for it, so they apply to the subsurface when their turn comes, as
    /// the copy they would have left would have been moved in.
    pub(crate) fn give_subsurface_role(&mut self, key: SurfaceKey) {
        self.subsurface_roles.insert(key);
    }

    /// Whether a role-less commit for `key` now lands on a subsurface.
    pub(crate) fn has_subsurface_role(&self, key: SurfaceKey) -> bool {
        self.subsurface_roles.contains(&key)
    }

    /// The menus a take-down cascaded over left the scene without a commit
    /// of theirs: a step decided for one before applies nothing.
    fn retire_cascade(&mut self, dropped: &[SurfaceKey]) {
        for key in dropped {
            self.retire_surface(*key);
        }
    }

    /// The `wl_surface` named `key` was destroyed. Its entry goes with it,
    /// so the table holds one entry per live surface; every generation a
    /// step recorded for it is one no later surface on the key is given.
    pub(crate) fn forget_surface(&mut self, key: SurfaceKey) {
        self.scene.forget_opaque_region(key);
        self.subsurface_roles.remove(&key);
        self.surface_generations.remove(&key);
        self.read_whole.retain(|owed| *owed != key);
        // A destroyed surface's open run of failed copies stays the
        // client's, so destroying a surface whose buffer fails does not
        // start the count over.
        let carried = self.copies.get_mut(&key.client).map(|copies| {
            let run = copies
                .surfaces
                .remove(&key)
                .map_or(0, |surface| surface.failures);
            copies.orphaned_failures = copies.orphaned_failures.saturating_add(run);
            run > 0 && copies.orphaned_failures >= crate::copier::MAX_COPY_FAILURES
        });
        if carried == Some(true) && !self.disconnects.contains(&key.client) {
            eprintln!(
                "td-compositor: client {} failed {} copies in a row across destroyed surfaces",
                key.client,
                crate::copier::MAX_COPY_FAILURES
            );
            self.disconnect_client(key.client);
        }
    }

    /// Hold a client's dmabuf for a commit that will place it, charging its
    /// device bytes once per buffer however many surfaces show it. A buffer
    /// already leased — shown elsewhere, or replaced and waiting for the
    /// paint that stopped showing it — is held again without a second
    /// charge, and a lease that was ending stops ending, so nothing is given
    /// back for it.
    ///
    /// Refused past `MAX_CLIENT_LEASES` buffers, past the client's own
    /// device ceiling, or past `MAX_SCENE_DEVICE_BYTES` across every client.
    pub(crate) fn lease_dmabuf(
        &mut self,
        client: u64,
        object: u32,
        serial: u64,
        charge: BufferCharge,
        ceiling: BufferCeiling,
    ) -> Result<Arc<LeaseToken>, String> {
        let leases = self.leases.entry(client).or_default();
        if let Some(lease) = leases.iter_mut().find(|lease| lease.serial == serial) {
            lease.due = None;
            lease.object = object;
            if let Some(token) = lease.token.upgrade() {
                return Ok(token);
            }
            let token = Arc::new(LeaseToken);
            lease.token = Arc::downgrade(&token);
            return Ok(token);
        }
        if leases.len() >= MAX_CLIENT_LEASES {
            return Err(format!(
                "client exceeded the {MAX_CLIENT_LEASES} held-dmabuf limit"
            ));
        }
        let client_total = lease_total(leases.iter(), charge)?;
        let scene_total = lease_total(self.leases.values().flatten(), charge)?;
        let scene = BufferCeiling {
            host_bytes: usize::MAX,
            device_bytes: MAX_SCENE_DEVICE_BYTES,
        };
        for (total, ceiling, holder) in [
            (client_total, ceiling, "client"),
            (scene_total, scene, "scene"),
        ] {
            if !total.fits(ceiling) {
                let (needed, kind, limit) = total.exceeded(ceiling);
                return Err(format!(
                    "{holder} surfaces need {needed}{kind} bytes, exceeding {limit}"
                ));
            }
        }
        // A lease that ended and whose release the worker has not taken
        // yet: the buffer is busy again, so that release is not owed.
        if let Some(releases) = self.lease_releases.get_mut(&client) {
            releases.retain(|(_, released)| *released != serial);
        }
        let token = Arc::new(LeaseToken);
        self.leases.entry(client).or_default().push(Lease {
            object,
            serial,
            token: Arc::downgrade(&token),
            charge,
            due: None,
        });
        Ok(token)
    }

    /// What `client`'s leases hold, which its device ceiling bounds.
    #[cfg(test)]
    pub(crate) fn leased_bytes(&self, client: u64) -> usize {
        self.leases.get(&client).map_or(0, |leases| {
            leases.iter().map(|lease| lease.charge.device_bytes()).sum()
        })
    }

    /// Notice every lease nothing holds any more, and end those whose paint
    /// is on glass: the paint that first rendered the scene without the
    /// buffer, so no frame in flight still shows it. Their buffers go to
    /// the client's configure worker to give back.
    fn collect_leases(&mut self) {
        self.prune_copies();
        let due = self.current_epoch();
        let on_glass = self.on_glass;
        let mut ended = false;
        for (client, leases) in &mut self.leases {
            let mut released = false;
            leases.retain_mut(|lease| {
                if lease.token.strong_count() > 0 {
                    lease.due = None;
                    return true;
                }
                if *lease.due.get_or_insert(due) > on_glass {
                    return true;
                }
                let releases = self.lease_releases.entry(*client).or_default();
                if !releases.contains(&(lease.object, lease.serial)) {
                    releases.push_back((lease.object, lease.serial));
                }
                released = true;
                false
            });
            ended |= released;
        }
        self.leases.retain(|_, leases| !leases.is_empty());
        if ended {
            // Coalesced: a full channel means a wake is already owed.
            for client in self.lease_releases.keys() {
                if let Some(subscriber) = self.subscribers.get(client) {
                    let _ = subscriber.wake.try_send(());
                }
            }
        }
    }

    /// The buffers whose leases ended, for the configure worker to give
    /// back: each as the object it was attached as and the serial that
    /// proves the id still names it.
    pub(crate) fn take_lease_releases(&mut self, client: u64) -> VecDeque<(u32, u64)> {
        self.lease_releases.remove(&client).unwrap_or_default()
    }

    /// A client's decided commit transaction. A client's transactions
    /// apply in commit order: one waits while a dmabuf in it carries a fence
    /// that has not signalled, and every later one of the same client waits
    /// behind it, on any surface. The first held is awaited and never
    /// replaced; every later one merges into the one queued behind it
    /// (`commit::merge`), so a client holds at most two whatever it commits.
    /// Answers whether it applied now; what applying now or a merge owes
    /// goes to `sink`, the client's own, and a held commit's effects go to
    /// the client's threads when the fence waiter applies it.
    pub(crate) fn submit_commit(
        &mut self,
        client: u64,
        steps: &mut Vec<CommitStep>,
        now: Instant,
        sink: &mut crate::commit::EffectSink<'_>,
    ) -> Result<bool, String> {
        clear_signalled(steps);
        let mut holding = self
            .held
            .iter()
            .enumerate()
            .filter(|(_, held)| held.client == client)
            .map(|(index, _)| index);
        let (awaited, queued) = (holding.next(), holding.next());
        match (awaited, queued) {
            (None, _) if !self.waits_on_fence(steps) => {
                let leased = self.shows_dmabuf(steps);
                crate::commit::apply(self, client, steps, sink)?;
                if leased {
                    self.fence_expiries.remove(&client);
                }
                return Ok(true);
            }
            (Some(_), Some(queued)) => {
                let fenced = self.waits_on_fence(steps);
                if let Some(queued) = self.held.get_mut(queued) {
                    crate::commit::merge(&mut queued.steps, steps, sink)?;
                    if fenced {
                        queued.deadline = deadline_after(now);
                    }
                }
                self.wake_fence_waiter();
                return Ok(false);
            }
            _ => {}
        }
        self.held.push(HeldCommit {
            client,
            steps: std::mem::take(steps),
            deadline: deadline_after(now),
        });
        self.wake_fence_waiter();
        Ok(false)
    }

    /// Whether a transaction shows a client dmabuf on a surface still the
    /// one it was decided for: applying it ends the client's run of
    /// expired fences.
    fn shows_dmabuf(&self, steps: &[CommitStep]) -> bool {
        steps.iter().any(|step| {
            step.shown_dmabuf()
                .is_some_and(|target| self.surface_is(target))
        })
    }

    /// Whether any step whose surface is still the one it was decided for
    /// waits on a fence.
    fn waits_on_fence(&self, steps: &mut [CommitStep]) -> bool {
        steps.iter_mut().any(|step| {
            step.fence_mut()
                .is_some_and(|(target, fence)| fence.is_some() && self.surface_is(target))
        })
    }

    /// The fence waiter's poll set: every held commit's outstanding sync
    /// file, into `fences`, and the earliest bound among them.
    pub(crate) fn fence_snapshot(
        &mut self,
        fences: &mut Vec<Arc<std::fs::File>>,
    ) -> Option<Instant> {
        fences.clear();
        let mut deadline: Option<Instant> = None;
        for held in &mut self.held {
            let mut waiting = false;
            for step in &mut held.steps {
                if let Some((_, Some(fence))) = step.fence_mut() {
                    waiting = true;
                    if crate::allocation::push_in(
                        &crate::allocation::Alloc::UNLIMITED,
                        fences,
                        Arc::clone(fence),
                    )
                    .is_err()
                    {
                        // Unpolled until the next snapshot; its bound
                        // still applies.
                        break;
                    }
                }
            }
            if waiting {
                deadline = Some(deadline.map_or(held.deadline, |at| at.min(held.deadline)));
            }
        }
        deadline
    }

    /// Clear every signalled sync file, then, per client in commit order,
    /// apply the awaited commit once it waits on nothing — or, its bound
    /// passed, with each unsignalled dmabuf left out — and go on to the one
    /// queued behind it. Delivered by the fence waiter under the lock.
    pub(crate) fn poll_fences(&mut self, now: Instant) {
        for held in &mut self.held {
            clear_signalled(&mut held.steps);
        }
        let mut index = 0;
        while let Some(held) = self.held.get(index) {
            let client = held.client;
            let deadline = held.deadline;
            let behind = self
                .held
                .iter()
                .take(index)
                .any(|earlier| earlier.client == client);
            let mut steps = match self.held.get_mut(index) {
                Some(held) if !behind => std::mem::take(&mut held.steps),
                _ => {
                    index += 1;
                    continue;
                }
            };
            let waiting = self.waits_on_fence(&mut steps);
            if waiting && now < deadline {
                if let Some(held) = self.held.get_mut(index) {
                    held.steps = steps;
                }
                index += 1;
                continue;
            }
            self.held.remove(index);
            if waiting {
                self.expire_fences(client, &mut steps);
            } else if self.shows_dmabuf(&steps) {
                self.fence_expiries.remove(&client);
            }
            self.apply_held(client, steps);
            // The commit queued behind it is now this client's first: the
            // walk starts over so it is asked in its turn.
            index = 0;
        }
    }

    /// A held commit applied by the runtime: one compound settle, and what
    /// it owes the client routed to its threads. A failure is the client's
    /// — a pool it shrank under the copy, a scene ceiling — and disconnects
    /// it rather than the waiter.
    fn apply_held(&mut self, client: u64, mut steps: Vec<CommitStep>) {
        let mut effects = std::mem::take(&mut self.deferred_effects);
        let started = self.begin_compound_commit();
        let applied = started.and_then(|()| {
            crate::commit::apply(self, client, &mut steps, &mut |effect| {
                defer_effect(&mut effects, client, effect)
            })
        });
        let settled = self.finish_compound_commit();
        // A headless observer's number advances once per applied commit,
        // however many merged into it, and the client stays not current
        // while another of its commits is held.
        let finished = match (&applied, &settled) {
            (Ok(()), Ok(())) => self
                .begin_client_commit(client)
                .and_then(|number| self.finish_client_commit(client, number)),
            _ => Ok(()),
        };
        if self.held.iter().any(|held| held.client == client) {
            if let Some(state) = self.headless_commits.get_mut(&client) {
                state.valid = false;
            }
        }
        if let Err(error) = applied.and(settled).and(finished) {
            eprintln!("td-compositor: client {client} held commit: {error}");
            self.disconnect_client(client);
        }
        self.route_deferred(client, &mut effects);
        self.deferred_effects = effects;
    }

    /// The bound passed with fences unsignalled: each step whose dmabuf
    /// carries one keeps the surface's previous contents — its buffer goes
    /// back through its lease, its state and callbacks still apply — and
    /// the next buffer committed there is read whole, since its damage was
    /// drawn against the frame that never applied. The client is counted;
    /// `MAX_FENCE_EXPIRIES` in a row disconnect it.
    fn expire_fences(&mut self, client: u64, steps: &mut [CommitStep]) {
        for step in steps.iter_mut() {
            let target = match step.fence_mut() {
                Some((target, fence)) if fence.is_some() && self.surface_is(target) => target,
                _ => continue,
            };
            if let CommitStep::Surface(step) = step {
                step.action = step.action.without_buffer();
            }
            if self.read_whole.contains(&target.key) {
                continue;
            }
            let _ = crate::allocation::push_in(
                &crate::allocation::Alloc::UNLIMITED,
                &mut self.read_whole,
                target.key,
            );
        }
        let expiries = self.fence_expiries.entry(client).or_insert(0);
        *expiries = expiries.saturating_add(1);
        if *expiries >= crate::fence::MAX_FENCE_EXPIRIES {
            eprintln!(
                "td-compositor: client {client} let {} fences in a row pass their bound",
                crate::fence::MAX_FENCE_EXPIRIES
            );
            self.disconnect_client(client);
        }
    }

    /// Whether the next buffer committed to `key` is read whole, which an
    /// expired fence leaves owed. Asking answers once.
    pub(crate) fn take_read_whole(&mut self, key: SurfaceKey) -> bool {
        let before = self.read_whole.len();
        self.read_whole.retain(|owed| *owed != key);
        self.read_whole.len() != before
    }

    /// Where each client's copy worker comes from (`copier.rs`).
    pub(crate) fn set_copy_workers(&mut self, workers: crate::copier::CopyWorkers) {
        self.copy_workers = Some(workers);
    }

    /// The dmabuf feedback, set once at startup before any client connects.
    pub(crate) fn set_dmabuf_feedback(&mut self, feedback: Option<Arc<crate::dmabuf::Feedback>>) {
        self.dmabuf_feedback = feedback;
    }

    pub(crate) fn dmabuf_feedback(&self) -> Option<Arc<crate::dmabuf::Feedback>> {
        self.dmabuf_feedback.clone()
    }

    /// Whether this is the dmabuf test boot, naming vgem's node: the one
    /// boot whose control channel answers `dmabuf`. Set once at startup.
    pub(crate) fn set_dmabuf_test_mode(&mut self, test_mode: bool) {
        self.dmabuf_test_mode = test_mode;
    }

    pub(crate) fn dmabuf_test_mode(&self) -> bool {
        self.dmabuf_test_mode
    }

    /// What a step placing a client dmabuf on `key` stores: the buffer
    /// under its lease, showing the pixels of the surface it replaces at
    /// the same geometry until its own copy lands, with a copy queued for
    /// the commit's `damage`. The copy reads the whole buffer when nothing
    /// was carried over, when an expired fence owes a whole read, or when
    /// the commit named no damage or damage as large as the buffer; damage
    /// wholly outside the buffer copies nothing. With a landed snapshot
    /// and unchanged geometry, format and charge, the swap happens in
    /// place and owes no pixel damage until the copy lands.
    pub(crate) fn dmabuf_contents(
        &mut self,
        key: SurfaceKey,
        buffer: &Arc<crate::buffer::DmabufBuffer>,
        lease: Option<&Arc<LeaseToken>>,
        damage: &DamageRegion,
    ) -> Contents {
        let (width, height) = (buffer.width(), buffer.height());
        // A dismissed popup keeps what it showed: nothing is taken from it.
        let mut previous = (!self.popup_dismissed(key))
            .then(|| self.scene.surface_mut(key))
            .flatten();
        // A copy still in flight for a dmabuf this one replaces lands in
        // this one, since the damage here was drawn against that frame;
        // after anything else it would land stale pixels.
        let fresh = !previous.as_ref().is_some_and(|surface| surface.is_dmabuf());
        let (contents, has_pixels) = if previous
            .as_mut()
            .is_some_and(|surface| surface.replace_dmabuf(buffer, lease))
        {
            // The copy's landing owes the damage. This commit still owes
            // its paint epoch, including any other changes in the batch.
            (Contents::Refilled(DamageRegion::default()), true)
        } else {
            let carried = previous.and_then(|surface| surface.take_pixels_for(width, height));
            let surface =
                Surface::dmabuf_showing(Arc::clone(buffer), lease.map(Arc::clone), carried);
            let has_pixels = surface.has_snapshot();
            (Contents::Copied(surface), has_pixels)
        };
        let owed = self.take_read_whole(key);
        let clipped = damage.clipped(width, height);
        let area = u64::try_from(width)
            .unwrap_or(u64::MAX)
            .saturating_mul(u64::try_from(height).unwrap_or(u64::MAX));
        let damaged = clipped
            .rects()
            .iter()
            .fold(0u64, |sum, rect| sum.saturating_add(rect.area()));
        let whole = owed || !has_pixels || damage.is_empty() || damaged >= area;
        if whole || !clipped.is_empty() {
            self.queue_copy(key, &clipped, whole, fresh);
        }
        contents
    }

    /// Queue a copy of the dmabuf `key` shows: `damage` joins the pending
    /// copy's, `whole` makes it read the whole buffer, and `fresh` starts a
    /// new stream, so a copy in flight for an earlier one lands nowhere.
    /// At most one copy a surface is pending; the newest buffer is the one
    /// copied when the worker takes it.
    fn queue_copy(&mut self, key: SurfaceKey, damage: &DamageRegion, whole: bool, fresh: bool) {
        let ticket = self.next_copy_ticket;
        self.next_copy_ticket = ticket.wrapping_add(1);
        let copies = self.copies.entry(key.client).or_default();
        let surface = copies
            .surfaces
            .entry(key)
            .or_insert_with(|| crate::copier::SurfaceCopy::new(ticket));
        if fresh {
            surface.ticket = ticket;
        }
        surface.whole |= whole;
        match surface.pending.as_mut() {
            Some(pending) => pending.union(damage),
            None => surface.pending = Some(*damage),
        }
        self.wake_copy_worker(key.client);
    }

    /// Wake `client`'s copy worker, starting it first if it has none.
    fn wake_copy_worker(&mut self, client: u64) {
        let Some(copies) = self.copies.get_mut(&client) else {
            return;
        };
        if copies.wake.is_none() {
            let Some(workers) = self.copy_workers.as_mut() else {
                return;
            };
            let (wake, waiting) = mpsc::sync_channel(1);
            match workers(client, waiting) {
                Ok(()) => copies.wake = Some(wake),
                Err(error) => eprintln!("td-compositor: client {client} copies: {error}"),
            }
        }
        if let Some(wake) = &copies.wake {
            // Coalesced: a full channel already owes the worker a turn.
            let _ = wake.try_send(());
        }
    }

    /// Let go of the copy state of every surface that no longer shows a
    /// dmabuf — replaced by a copy, detached, unmapped or out of the scene
    /// with its role: its memfd, which is td's memory the surface no longer
    /// pays for, and its pending copy. Its stream starts over, so a copy
    /// still in flight lands nowhere. The surface's run of failed copies is
    /// kept, so a client cannot clear it by showing a copy in between. Run
    /// after every compound commit, cursor commit, landed paint and finished
    /// copy (`collect_leases`), and before a worker takes a job.
    fn prune_copies(&mut self) {
        let scene = &self.scene;
        let mut ticket = self.next_copy_ticket;
        for copies in self.copies.values_mut() {
            for (key, surface) in copies.surfaces.iter_mut() {
                if (surface.destination.is_some() || surface.pending.is_some())
                    && !scene.surface(*key).is_some_and(|shown| shown.is_dmabuf())
                {
                    surface.destination = None;
                    surface.pending = None;
                    surface.whole = true;
                    surface.ticket = ticket;
                    ticket = ticket.wrapping_add(1);
                }
            }
        }
        self.next_copy_ticket = ticket;
    }

    /// A copy worker's next job for `client`: the next surface after the
    /// last one served whose copy is pending and none in flight, copying
    /// the dmabuf it shows now — the newest — into its memfd, a new one
    /// when its geometry changed. A surface whose memfd td cannot create,
    /// or whose pending damage turned out empty, gives up its pending copy
    /// and the next surface is asked in the same turn. Nothing is taken
    /// while the client's disconnect is pending (until its configure
    /// worker takes it).
    pub(crate) fn take_copy_job(&mut self, client: u64) -> crate::copier::CopyTake {
        use crate::copier::{CopyJob, CopyTake, Destination};
        use std::ops::Bound::{Excluded, Included, Unbounded};
        if !self.client_registered(client) || self.disconnects.contains(&client) {
            return CopyTake::Gone;
        }
        self.prune_copies();
        let Some(copies) = self.copies.get_mut(&client) else {
            return CopyTake::Gone;
        };
        let scene = &self.scene;
        #[cfg(test)]
        let refused = &mut self.refused_destinations;
        #[allow(unused_mut, reason = "mutated only by the test seam")]
        let mut created = |width: usize, height: usize| {
            #[cfg(test)]
            if *refused > 0 {
                *refused -= 1;
                // A size that cannot be counted: refused as a host would.
                return crate::copier::destination(usize::MAX, 2);
            }
            crate::copier::destination(width, height)
        };
        // Each pass takes the next candidate's pending copy or gives it up,
        // so the walk ends.
        loop {
            let after = copies.last.map_or(Unbounded, Excluded);
            let chosen = copies
                .surfaces
                .range((after, Unbounded))
                .chain(
                    copies
                        .last
                        .into_iter()
                        .flat_map(|last| copies.surfaces.range((Unbounded, Included(last)))),
                )
                .find(|(_, surface)| surface.pending.is_some() && !surface.in_flight)
                .map(|(key, _)| *key);
            let Some(key) = chosen else {
                return CopyTake::Idle;
            };
            copies.last = Some(key);
            let shown = scene.surface(key).and_then(|shown| {
                let (buffer, lease) = shown.held_dmabuf()?;
                Some((buffer, lease, shown.has_snapshot()))
            });
            let Some(surface) = copies.surfaces.get_mut(&key) else {
                return CopyTake::Idle;
            };
            let pending = surface.pending.take().unwrap_or_default();
            let Some((buffer, lease, snapshot)) = shown else {
                continue;
            };
            let (width, height) = (buffer.width(), buffer.height());
            let destination = match &surface.destination {
                Some(kept) if kept.width == width && kept.height == height => {
                    Arc::clone(&kept.file)
                }
                _ => match created(width, height) {
                    Ok(file) => {
                        let file = Arc::new(file);
                        surface.destination = Some(Destination {
                            file: Arc::clone(&file),
                            width,
                            height,
                        });
                        file
                    }
                    Err(error) => {
                        // td's failure, not the client's: the surface's
                        // next commit asks again, whole.
                        if !surface.td_failing {
                            eprintln!("td-compositor: client {client} copy destination: {error}");
                        }
                        surface.td_failing = true;
                        surface.whole = true;
                        continue;
                    }
                },
            };
            let whole = surface.whole || !snapshot;
            let region = if whole {
                DamageRegion::whole(width, height)
            } else {
                pending.clipped(width, height)
            };
            if region.is_empty() {
                continue;
            }
            surface.whole = false;
            surface.in_flight = true;
            return CopyTake::Job(CopyJob {
                key,
                ticket: surface.ticket,
                buffer,
                lease,
                destination,
                region,
                whole,
            });
        }
    }

    /// A copy a worker finished. Done, its rows are read from the memfd
    /// into the snapshot of the dmabuf surface `key` shows, if it is still
    /// of the copy's geometry and stream, and that damage is repainted.
    ///
    /// Failed, it is the client's or td's. A helper that did not answer in
    /// its bound, ended or refused is the client's buffer at fault: the
    /// surface's next copy reads whole and is asked at once, and
    /// `MAX_COPY_FAILURES` such failures in a row disconnect the client —
    /// of one surface, or of surfaces destroyed with their runs open. A
    /// copy the helper completed ends the run of its surface, and the
    /// destroyed surfaces' tally, whether or not it still landed; it does
    /// not end another live surface's run. A helper td could not start, or
    /// a landing td could not make (the snapshot's allocation, the read
    /// back), is td's: the next copy reads whole but waits for the
    /// surface's next commit, and nothing is counted. Each run is logged
    /// once. Either way the copy's lease token goes and the leases are
    /// looked at, since a replaced dmabuf's lease waits for its copy.
    pub(crate) fn finish_copy(
        &mut self,
        client: u64,
        job: crate::copier::CopyJob,
        copied: Result<(), crate::copier::CopyFailure>,
    ) {
        let crate::copier::CopyJob {
            key,
            ticket,
            buffer,
            lease,
            destination,
            region,
            whole,
        } = job;
        let disconnecting = self.disconnects.contains(&client);
        let mut land = false;
        let mut ask = false;
        let mut disconnect = false;
        if let Some(copies) = self.copies.get_mut(&client) {
            let orphaned = &mut copies.orphaned_failures;
            match (copies.surfaces.get_mut(&key), copied) {
                (Some(surface), Ok(())) => {
                    surface.in_flight = false;
                    surface.failures = 0;
                    *orphaned = 0;
                    land = surface.ticket == ticket;
                }
                (Some(surface), Err(failure)) if failure.is_clients() => {
                    surface.in_flight = false;
                    surface.failures = surface.failures.saturating_add(1);
                    // The first of a run, which a destroyed surface's open
                    // run continues.
                    if surface.failures == 1 && *orphaned == 0 {
                        eprintln!("td-compositor: client {client} copy: {failure}");
                    }
                    disconnect = surface.failures >= crate::copier::MAX_COPY_FAILURES;
                    if surface.ticket == ticket {
                        surface.whole = true;
                        ask = !disconnecting && !disconnect;
                    }
                }
                (Some(surface), Err(failure)) => {
                    surface.in_flight = false;
                    if !surface.td_failing {
                        eprintln!("td-compositor: client {client} copy: {failure}");
                    }
                    surface.td_failing = true;
                    surface.whole = true;
                }
                // The surface was destroyed while its copy was in flight:
                // a failure the client's buffer caused still counts.
                (None, Err(failure)) if failure.is_clients() => {
                    *orphaned = orphaned.saturating_add(1);
                    disconnect = *orphaned >= crate::copier::MAX_COPY_FAILURES;
                }
                (None, Ok(())) => *orphaned = 0,
                (None, Err(_)) => {}
            }
        }
        if disconnect && !disconnecting {
            eprintln!(
                "td-compositor: client {client} failed {} copies in a row",
                crate::copier::MAX_COPY_FAILURES
            );
            self.disconnect_client(client);
        }
        if ask {
            self.owe_whole_copy(key);
        }
        if land {
            match self.land_copy(key, &destination, &region, whole, &buffer) {
                Ok(true) => {
                    self.td_copy_recovered(key);
                    if let Err(error) = self.copy_landed(key, &region) {
                        eprintln!("td-compositor: client {client} copy repaint: {error}");
                    }
                }
                Ok(false) => {}
                Err(error) => self.td_copy_failed(key, error),
            }
        }
        drop((buffer, lease));
        self.collect_leases();
    }

    /// A landed copy shows: its damage repainted, and the application
    /// readiness scan asked of the new pixels, as a copy's commit asks it.
    fn copy_landed(&mut self, key: SurfaceKey, region: &DamageRegion) -> Result<(), String> {
        let measured = scan_application_content(
            &mut self.application_ready,
            &self.scene,
            key,
            self.scene.surface(key),
        );
        let application_content = self.application_content_committed(key, measured);
        self.settle_contents(key, region)?;
        if let Some((root, content_pixels)) = application_content {
            self.application_window_mapped(root, key, content_pixels)?;
        }
        self.application_stored_surfaces(Some(key))
    }

    /// A landing td could not make: the surface's next commit copies whole.
    fn td_copy_failed(&mut self, key: SurfaceKey, error: &str) {
        if let Some(surface) = self
            .copies
            .get_mut(&key.client)
            .and_then(|copies| copies.surfaces.get_mut(&key))
        {
            if !surface.td_failing {
                eprintln!("td-compositor: client {} copy landing: {error}", key.client);
            }
            surface.td_failing = true;
            surface.whole = true;
        }
    }

    /// A copy landed, so a run of td's own failures for `key` is over.
    fn td_copy_recovered(&mut self, key: SurfaceKey) {
        if let Some(surface) = self
            .copies
            .get_mut(&key.client)
            .and_then(|copies| copies.surfaces.get_mut(&key))
        {
            surface.td_failing = false;
        }
    }

    /// `key`'s pending copy: its damage, and whether it reads whole.
    #[cfg(test)]
    pub(crate) fn copy_pending(&self, key: SurfaceKey) -> Option<(DamageRegion, bool)> {
        let surface = self.copies.get(&key.client)?.surfaces.get(&key)?;
        Some((surface.pending?, surface.whole))
    }

    /// What the scene's surfaces are charged.
    #[cfg(test)]
    pub(crate) fn scene_surface_charge(&self) -> BufferCharge {
        self.scene.surface_charge()
    }

    /// `key`'s run of failed copies the client's buffer caused.
    #[cfg(test)]
    pub(crate) fn copy_failures(&self, key: SurfaceKey) -> u8 {
        self.copies
            .get(&key.client)
            .and_then(|copies| copies.surfaces.get(&key))
            .map_or(0, |surface| surface.failures)
    }

    /// Refuse the next `count` copy destinations, as an exhausted host would.
    #[cfg(test)]
    pub(crate) fn refuse_copy_destinations(&mut self, count: usize) {
        self.refused_destinations = count;
    }

    /// How many of `client`'s surfaces hold a copy destination.
    #[cfg(test)]
    pub(crate) fn copy_destinations(&self, client: u64) -> usize {
        self.copies.get(&client).map_or(0, |copies| {
            copies
                .surfaces
                .values()
                .filter(|surface| surface.destination.is_some())
                .count()
        })
    }

    /// The geometry of `key`'s copy destination.
    #[cfg(test)]
    pub(crate) fn copy_destination(&self, key: SurfaceKey) -> Option<(usize, usize, u64)> {
        let destination = self
            .copies
            .get(&key.client)?
            .surfaces
            .get(&key)?
            .destination
            .as_ref()?;
        let bytes = destination.file.metadata().ok()?.len();
        Some((destination.width, destination.height, bytes))
    }

    /// `key`'s next copy reads the whole buffer, and is asked for now.
    fn owe_whole_copy(&mut self, key: SurfaceKey) {
        if let Some(surface) = self
            .copies
            .get_mut(&key.client)
            .and_then(|copies| copies.surfaces.get_mut(&key))
        {
            surface.whole = true;
            surface.pending.get_or_insert_with(DamageRegion::default);
        }
        self.wake_copy_worker(key.client);
    }

    /// Read a finished copy's `region` from `destination` into the
    /// snapshot of the surface `key` shows, by position, when it is a
    /// dmabuf of `buffer`'s geometry. Answers whether it landed. A surface
    /// with no snapshot yet takes only a whole copy, into a snapshot
    /// allocated for it; a damage-only one is refused, and the caller owes
    /// a whole copy.
    fn land_copy(
        &mut self,
        key: SurfaceKey,
        destination: &std::fs::File,
        region: &DamageRegion,
        whole: bool,
        buffer: &crate::buffer::DmabufBuffer,
    ) -> Result<bool, &'static str> {
        use std::os::unix::fs::FileExt;
        let (width, height) = (buffer.width(), buffer.height());
        let Some(surface) = self.scene.surface_mut(key) else {
            return Ok(false);
        };
        let Some((slot, bytes)) = surface.snapshot_target(width, height) else {
            return Ok(false);
        };
        if slot.is_none() {
            if !whole {
                return Err("a damage-only copy reached a surface with no snapshot");
            }
            let pixels =
                crate::allocation::filled_vec(&crate::allocation::Alloc::UNLIMITED, bytes, 0u8)
                    .map_err(|_| "snapshot allocation refused")?;
            *slot = Some(pixels);
        }
        let Some(pixels) = slot.as_mut() else {
            return Ok(false);
        };
        let row = width.saturating_mul(crate::buffer::SHM_BYTES_PER_PIXEL);
        for rect in region.rects() {
            let span = |value: i64| usize::try_from(value).map_err(|_| "copy rectangle escapes");
            let (x0, x1, y0, y1) = (
                span(rect.x0)?,
                span(rect.x1)?,
                span(rect.y0)?,
                span(rect.y1)?,
            );
            let left = x0.saturating_mul(crate::buffer::SHM_BYTES_PER_PIXEL);
            let length = x1
                .saturating_sub(x0)
                .saturating_mul(crate::buffer::SHM_BYTES_PER_PIXEL);
            // Whole rows are contiguous in both, so one read; otherwise one
            // a row.
            let (rows, length) = if length == row {
                (
                    y0..y0.saturating_add(1),
                    length.saturating_mul(y1.saturating_sub(y0)),
                )
            } else {
                (y0..y1, length)
            };
            for y in rows {
                let at = y
                    .checked_mul(row)
                    .and_then(|start| start.checked_add(left))
                    .ok_or("copy rectangle escapes")?;
                let target = at
                    .checked_add(length)
                    .and_then(|end| pixels.get_mut(at..end))
                    .ok_or("copy rectangle escapes the snapshot")?;
                let position = u64::try_from(at).map_err(|_| "copy rectangle escapes")?;
                destination
                    .read_exact_at(target, position)
                    .map_err(|_| "the copy could not be read back")?;
            }
        }
        Ok(true)
    }

    /// Effects of a runtime-applied commit, to the threads that can deliver
    /// them: buffers to give back and frame callbacks to the configure
    /// worker, menus taken down to the seat thread, refunds and role-less
    /// copies to the dispatch thread's mail.
    fn route_deferred(&mut self, client: u64, effects: &mut Vec<DeferredEffect>) {
        let mut wake = false;
        for effect in effects.drain(..) {
            match effect {
                DeferredEffect::GiveBack(object, serial) => {
                    let releases = self.lease_releases.entry(client).or_default();
                    if crate::allocation::push_back(
                        &crate::allocation::Alloc::UNLIMITED,
                        releases,
                        (object, serial),
                    )
                    .is_err()
                    {
                        self.disconnect_client(client);
                    }
                    wake = true;
                }
                DeferredEffect::Dismiss(key) => {
                    if let Some(popup) = self.record_dismissal(key) {
                        self.queue_popup_done(key, popup);
                    }
                }
                DeferredEffect::Refund(surface) => self.mail(client, ClientMail::Refund(surface)),
                DeferredEffect::Inactive(surface, contents) => {
                    self.mail(client, ClientMail::Inactive(surface, contents));
                }
                DeferredEffect::Callbacks(callbacks) => {
                    self.hold_frame_callbacks(client, callbacks);
                }
            }
        }
        if wake {
            self.wake_layout(client);
        }
    }

    fn mail(&mut self, client: u64, mail: ClientMail) {
        let queued = self.client_mail.entry(client).or_default();
        if crate::allocation::push_in(&crate::allocation::Alloc::UNLIMITED, queued, mail).is_err() {
            self.disconnect_client(client);
            return;
        }
        if let Some((resources, _)) = self.client_resources.get(&client) {
            resources.mail_waiting.store(true, Ordering::Release);
        }
    }

    /// What runtime-applied commits left for `client`'s dispatch thread.
    pub(crate) fn take_client_mail(&mut self, client: u64) -> Vec<ClientMail> {
        if let Some((resources, _)) = self.client_resources.get(&client) {
            resources.mail_waiting.store(false, Ordering::Release);
        }
        self.client_mail.remove(&client).unwrap_or_default()
    }

    /// Frame callbacks of a commit the runtime applied: held for the
    /// configure worker until the paint that shows the commit is on glass.
    fn hold_frame_callbacks(&mut self, client: u64, callbacks: Vec<u32>) {
        if callbacks.is_empty() {
            return;
        }
        let due = self.current_epoch();
        self.paced_callbacks
            .entry(client)
            .or_default()
            .extend(callbacks.into_iter().map(|callback| (due, callback)));
        if due <= self.on_glass {
            self.wake_layout(client);
        }
    }

    /// Ask the client's configure worker to shut its socket, which ends
    /// its dispatch thread and so the connection.
    fn disconnect_client(&mut self, client: u64) {
        self.disconnects.insert(client);
        self.wake_layout(client);
    }

    /// Whether the runtime asked for `client` to be disconnected.
    pub(crate) fn take_disconnect(&mut self, client: u64) -> bool {
        self.disconnects.remove(&client)
    }

    /// Frame callbacks inside `client`'s held commits, which count against
    /// its pending-callback bound.
    pub(crate) fn held_frame_callbacks(&self, client: u64) -> usize {
        self.held
            .iter()
            .filter(|held| held.client == client)
            .flat_map(|held| held.steps.iter())
            .map(CommitStep::callbacks)
            .sum()
    }

    /// The fence waiter's wake: a byte down a non-blocking pipe, dropped
    /// when the pipe is full, since a full pipe already owes a wake.
    pub(crate) fn set_fence_wake(&mut self, wake: std::io::PipeWriter) {
        self.fence_wake = Some(wake);
    }

    fn wake_fence_waiter(&mut self) {
        if let Some(wake) = self.fence_wake.as_mut() {
            let _ = wake.write(&[1]);
        }
    }

    /// How many commits `client` has held, for tests.
    #[cfg(test)]
    pub(crate) fn held_commits(&self, client: u64) -> usize {
        self.held
            .iter()
            .filter(|held| held.client == client)
            .count()
    }

    pub(crate) fn set_launcher_authority(&mut self, available: bool) {
        self.scene.set_launcher_authority(available);
    }

    /// The handle the attention menu's `H` row reads, which the authority
    /// worker keeps current.
    pub(crate) fn set_hostnames(&mut self, hostnames: crate::authority::Hostnames) {
        self.scene.set_hostnames(hostnames);
    }

    /// The launcher table the card shows.
    pub(crate) fn set_launcher_table(&mut self, rows: Vec<crate::launcher_table::Row>) {
        self.scene.set_launcher_table(&rows);
        self.launcher_rows = rows;
    }

    /// Root's installed set, which the card follows: asked now, on each
    /// opening of the card, and again while root says it may change.
    pub(crate) fn set_installed(&mut self, installed: crate::authority::Installed) {
        installed.follow_table(
            self.launcher_rows
                .iter()
                .map(|row| row.name.clone())
                .collect(),
        );
        self.installed = Some((installed, None));
    }

    /// Whether root's last installed set lets a launch start `name`:
    /// `None` before its first answer or while its row settles uninstalled,
    /// `Some(None)` on a live boot, which runs no application.
    pub(crate) fn application_installed(&self, name: &str) -> Option<Option<bool>> {
        let (installed, _) = self.installed.as_ref()?;
        let (_, set) = installed.snapshot();
        let answer = set.and_then(|set| set.launchable(name));
        // A refusal asks root again, so a set made stale by an install the
        // card did not start is not held against the next launch.
        if !matches!(answer, Some(Some(true) | None)) {
            installed.ask();
        }
        answer
    }

    /// Takes a new installed set into the card; whether the card, being up,
    /// changed.
    fn refresh_installed(&mut self) -> bool {
        let Some((installed, seen)) = self.installed.as_mut() else {
            return false;
        };
        let (changes, set) = installed.snapshot();
        let Some(set) = set.filter(|_| *seen != Some(changes)) else {
            return false;
        };
        *seen = Some(changes);
        self.scene.set_installed(|name| set.installed(name));
        self.scene.launcher_visible()
    }

    /// The handle a launch from the card reads its outcome from, which the
    /// authority worker keeps current while a launch is pending.
    pub(crate) fn set_application_outcome(&mut self, outcome: crate::authority::Application) {
        self.application_outcome = Some(outcome);
    }

    pub(crate) fn set_text(&mut self, text: crate::text::Text) {
        self.scene.set_text(text);
    }

    /// The output's width in SCANOUT pixels.
    ///
    /// Scanout and not logical: both callers are `require_surface_dimensions`,
    /// which bounds the pixels a client may attach, and a client's buffer is
    /// counted in the same pixels the screen is. Nothing in td consumes a
    /// logical size yet — see `Output::logical_dimensions` for why that is a
    /// renderer's decision rather than an accessor's.
    pub fn width(&self) -> usize {
        self.output().dimensions.width
    }

    /// The output's height in scanout pixels. See `width`.
    pub fn height(&self) -> usize {
        self.output().dimensions.height
    }

    /// This runtime's output, named — id, scanout size, scale and transform.
    pub fn output(&self) -> Output {
        self.backend.output()
    }

    pub(crate) fn headless(backend: impl OutputBackend + Send + 'static, session: u128) -> Self {
        let mut runtime = Self::new(backend);
        runtime.headless_output = Some(crate::headless::OutputStamp { session, output: 0 });
        runtime
    }

    pub(crate) fn enable_clipboard_control(&mut self) -> Result<(), String> {
        if self.headless_output.is_none()
            || self.attention_enabled
            || self.scene.attention_visible()
            || self.clipboard_control.is_some()
        {
            return Err("clipboard control requires a fresh public headless runtime".into());
        }
        self.clipboard_control = Some(ClipboardControl::default());
        Ok(())
    }

    fn admit_clipboard_control(&self, session: u128) -> Result<(), String> {
        if self.clipboard_control.is_none()
            || self.attention_enabled
            || self.scene.attention_visible()
            || self
                .headless_output
                .is_none_or(|stamp| stamp.session != session)
        {
            return Err("clipboard control disabled or session unavailable".into());
        }
        Ok(())
    }

    fn invalidate_clipboard_hold(&mut self) {
        if let Some(hold) = self
            .clipboard_control
            .as_mut()
            .and_then(|c| c.hold.as_mut())
        {
            if hold.stage.active() {
                hold.stage = ClipboardStage::Invalidated;
            }
        }
    }

    pub(crate) fn expire_clipboard_hold(&mut self, now: std::time::Instant) {
        let Some(hold) = self
            .clipboard_control
            .as_ref()
            .and_then(|c| c.hold.as_ref())
        else {
            return;
        };
        if !hold.stage.active() {
            return;
        }
        let stage = if now >= hold.deadline {
            ClipboardStage::Expired
        } else if self.attention_enabled
            || self.scene.attention_visible()
            || self.window_for_handle(hold.window) != Some(hold.receiver)
            || self.keyboard.snapshot().focus != Some(hold.receiver)
            || self.selection.as_ref().map(|s| s.identity) != Some(hold.source)
        {
            ClipboardStage::Invalidated
        } else {
            return;
        };
        if let Some(hold) = self
            .clipboard_control
            .as_mut()
            .and_then(|c| c.hold.as_mut())
        {
            hold.stage = stage;
        }
    }

    pub(crate) fn arm_clipboard_hold(
        &mut self,
        session: u128,
        window: u64,
    ) -> Result<String, String> {
        self.admit_clipboard_control(session)?;
        let now = std::time::Instant::now();
        self.expire_clipboard_hold(now);
        let receiver = self
            .window_for_handle(window)
            .ok_or("clipboard receiver window is gone")?;
        if self.keyboard.snapshot().focus != Some(receiver) {
            return Err("clipboard receiver does not have keyboard focus".into());
        }
        let source = self
            .selection
            .as_ref()
            .map(|s| s.identity)
            .filter(|s| s.client != 0)
            .ok_or("clipboard has no client selection")?;
        let control = self
            .clipboard_control
            .as_mut()
            .ok_or("clipboard control disabled")?;
        if control
            .hold
            .as_ref()
            .is_some_and(|hold| hold.stage.active())
        {
            return Err("clipboard hold is already active".into());
        }
        let number = control
            .number
            .checked_add(1)
            .ok_or("clipboard hold identity exhausted")?;
        let deadline = now
            .checked_add(std::time::Duration::from_secs(10))
            .ok_or("clipboard hold deadline overflow")?;
        control.number = number;
        control.hold = Some(ClipboardHold {
            number,
            window,
            receiver,
            source,
            deadline,
            stage: ClipboardStage::Armed,
        });
        self.clipboard_hold_record(session, number)
    }

    fn clipboard_hold_record(&self, session: u128, number: u64) -> Result<String, String> {
        let hold = self
            .clipboard_control
            .as_ref()
            .and_then(|c| c.hold.as_ref())
            .filter(|hold| hold.number == number)
            .ok_or("clipboard hold identity is not current")?;
        Ok(format!(
            "td-clipboard-v1 session={session:032x} hold={} window=@{} state={}\n",
            hold.number,
            hold.window,
            hold.stage.word(),
        ))
    }

    pub(crate) fn clipboard_hold(
        &mut self,
        session: u128,
        number: u64,
        action: crate::control::ClipboardAction,
    ) -> Result<String, String> {
        use crate::control::ClipboardAction;
        self.admit_clipboard_control(session)?;
        // Check identity before even deadline cleanup: a stale command cannot
        // consume a newer controller's descriptor.
        self.clipboard_hold_record(session, number)?;
        self.expire_clipboard_hold(std::time::Instant::now());
        let hold = self
            .clipboard_control
            .as_mut()
            .and_then(|c| c.hold.as_mut())
            .ok_or("clipboard hold is unavailable")?;
        match action {
            ClipboardAction::Status => {}
            ClipboardAction::Drop => {
                if !hold.stage.active() {
                    return Err("clipboard hold is no longer active".into());
                }
                hold.stage = ClipboardStage::Dropped;
            }
            ClipboardAction::Release => {
                if !matches!(hold.stage, ClipboardStage::Held { .. }) {
                    return Err("clipboard hold has no releasable transfer".into());
                }
                let source = hold.source;
                let stage = std::mem::replace(&mut hold.stage, ClipboardStage::Failed);
                if let ClipboardStage::Held { mime_type, file } = stage {
                    let sent = self.queue_transfer_delivery(
                        source.client,
                        KeyboardDelivery::DataSourceSend {
                            source,
                            mime_type,
                            file,
                        },
                    );
                    if !sent {
                        return Err("clipboard source unavailable or busy".into());
                    }
                    if let Some(hold) = self
                        .clipboard_control
                        .as_mut()
                        .and_then(|c| c.hold.as_mut())
                    {
                        hold.stage = ClipboardStage::Released;
                    }
                }
            }
        }
        self.clipboard_hold_record(session, number)
    }

    pub(crate) fn prepare_input_action(
        &self,
        expected_session: u128,
    ) -> Result<u64, crate::input::AutomationFailure> {
        use crate::input::AutomationFailure::{Refused, Unavailable};
        if self.attention_enabled || self.scene.attention_visible() {
            return Err(Unavailable(
                "input automation refuses a trusted-attention runtime".into(),
            ));
        }
        let stamp = self
            .headless_output
            .ok_or_else(|| Refused("input automation requires a headless runtime".into()))?;
        if stamp.session != expected_session {
            return Err(Refused("input session identity does not match".into()));
        }
        self.headless_action
            .checked_add(1)
            .ok_or_else(|| Unavailable("headless input identity exhausted".into()))
    }

    pub(crate) fn finish_input_action(&mut self, action: u64) -> Result<String, String> {
        let stamp = self
            .headless_output
            .ok_or("input automation requires a headless runtime")?;
        if self.headless_action.checked_add(1) != Some(action) {
            return Err("input action completion is out of sequence".into());
        }
        self.headless_action = action;
        Ok(format!(
            "td-action-v1 session={:032x} action={action}\n",
            stamp.session
        ))
    }

    /// A passive snapshot. Historical completion does not settle pending work.
    pub(crate) fn observe_output(&self) -> Result<String, String> {
        self.admit_public_observation()?;
        let stamp = self
            .headless_output
            .ok_or("not a headless automation runtime")?;
        let current = !self.pending_paint
            && self.compound_settle.is_none()
            && self.last_submission == Some(Submission::Presented);
        Ok(format!(
            "td-output-v1 {} current={}\n",
            stamp.record(),
            if current { "yes" } else { "no" },
        ))
    }

    /// Admission precedes scene mutation; a failed transaction stays invalid.
    pub(crate) fn begin_client_commit(&mut self, client: u64) -> Result<Option<u64>, String> {
        if self.headless_output.is_none() {
            return Ok(None);
        }
        let state = self
            .headless_commits
            .get_mut(&client)
            .ok_or("unregistered headless client")?;
        let next = state
            .number
            .checked_add(1)
            .ok_or("client commit identity exhausted")?;
        state.valid = false;
        Ok(Some(next))
    }

    /// Called under the scene transaction lock, before outbound notification.
    pub(crate) fn finish_client_commit(
        &mut self,
        client: u64,
        number: Option<u64>,
    ) -> Result<(), String> {
        let Some(number) = number else {
            return Ok(());
        };
        let state = self
            .headless_commits
            .get_mut(&client)
            .ok_or("unregistered headless client")?;
        if state.valid || state.number.checked_add(1) != Some(number) {
            return Err("client commit completion is out of sequence".into());
        }
        state.number = number;
        state.valid = true;
        Ok(())
    }

    pub(crate) fn observe_client(&self, session: u128, window: u64) -> Result<String, String> {
        self.admit_public_observation()?;
        let stamp = self
            .headless_output
            .ok_or("not a headless automation runtime")?;
        if stamp.session != session {
            return Err("client observation session identity does not match".into());
        }
        let key = self
            .window_for_handle(window)
            .ok_or("client observation window is gone")?;
        let state = self
            .headless_commits
            .get(&key.client)
            .ok_or("client observation connection is gone")?;
        let current = state.valid
            && !self.pending_paint
            && self.compound_settle.is_none()
            && self.last_submission == Some(Submission::Presented);
        Ok(format!(
            "td-client-v1 session={session:032x} window=@{window} client={} \
             commit={} output={} current={}\n",
            key.client,
            state.number,
            stamp.output,
            if current { "yes" } else { "no" },
        ))
    }

    fn admit_public_observation(&self) -> Result<(), String> {
        if self.attention_enabled || self.scene.attention_visible() {
            return Err("public observation refuses a trusted-attention runtime".into());
        }
        if self.headless_output.is_none() {
            return Err("not a headless automation runtime".into());
        }
        Ok(())
    }

    /// Capture requests take a fresh public paint, not an unfenced preview.
    pub(crate) fn capture_public_ppm(&mut self) -> Result<Vec<u8>, String> {
        self.admit_public_observation()?;
        if self.compound_settle.is_some() {
            return Err("capture cannot interrupt a compound scene update".into());
        }
        self.repaint()?;
        if self.pending_paint || self.last_submission != Some(Submission::Presented) {
            return Err("capture requires completed output, not queued submission".into());
        }
        let stamp = self
            .headless_output
            .ok_or("not a headless automation runtime")?;
        crate::output::completed_public_ppm(
            self.backend.completed(),
            &mut self.comparison,
            &self.scene,
            stamp,
        )
    }

    /// Pessimistic across the paint, as the framebuffer's shadow copy is across
    /// its write: a paint that failed leaves the screen owed, not settled.
    ///
    /// `paint` SUBMITS. The debt this clears is that the current scene has
    /// been handed to the backend, which is a claim it can make; whether the
    /// pixels are on glass is `last_submission`'s to answer, and against a
    /// KMS backend the answer would be "not yet".
    pub fn repaint(&mut self) -> Result<(), String> {
        self.owed_clip = None;
        self.repaint_with_damage(self.owed_damage)
    }

    fn repaint_with_damage(&mut self, damage: Damage) -> Result<(), String> {
        // A window that maps repaints, and ends the launch waiting for it
        // in the same paint.
        if self.launch.is_some() && self.launch_mapped() {
            self.refresh_launch();
        }
        // Before the gates below: a private screen or a withheld resume
        // clears the cursor plane at the request, not at the paint. Not
        // inside a compound commit, whose scene is half applied; neither
        // a private screen nor a resume can begin under its lock.
        if self.compound_settle.is_none() {
            self.sync_cursor_plane();
        }
        self.last_submission = None;
        if let Some(compound) = self.compound_settle.as_mut() {
            compound.paint = true;
            return Ok(());
        }
        self.pending_paint = true;
        // One flip at a time. The scene is already current, so owing the
        // paint loses nothing: the completion takes it.
        if self.in_flight.is_some() || self.resetting {
            return Ok(());
        }
        // A paint that could show a client waits while a suspend's lock is
        // owed: no new client frame reaches glass before the lock surface
        // (td-compositor/DESIGN.md item 7).
        if self.resume_withholds() {
            // The clear staged above still reaches the plane, alone.
            self.flush_cursor();
            return Ok(());
        }
        // Asleep, nothing is on glass: the paint is owed until input wakes
        // the display, so no presentation is claimed that nobody saw.
        if self.display.asleep {
            return Ok(());
        }
        if self.display.waking {
            self.poll_reset()?;
            if self.resetting {
                return Ok(());
            }
        }
        let next_output = self
            .headless_output
            .map(|stamp| {
                stamp
                    .output
                    .checked_add(1)
                    .ok_or("headless output identity exhausted")
            })
            .transpose()?;
        let epoch = self.paints.checked_add(1).ok_or("paint epochs exhausted")?;
        // The damage is cleared only on success, so a failed paint still owes
        // the whole output — which is what the backend's own shadow-copy
        // distrust did before this was the caller's to say.
        let damage = if self.scene.viewport.is_some() {
            Damage::Whole
        } else {
            damage
        };
        let clip = match (damage, self.owed_clip) {
            (Damage::Unknown, Some(region)) if self.scene.clip_allowed() => Some(region),
            _ => None,
        };
        // Below the gate above, so a client frame that escaped it is
        // counted; read before the paint, so a suspend that begins during
        // it is not charged to it. A private screen, the lock surface or
        // the attention screen, shows no client, so it is not counted.
        let seen = (!self.scene.private_screen())
            .then(|| self.resume.as_ref().map(|resume| resume.seen()))
            .flatten();
        let submission = match clip {
            Some(region) => self.backend.paint_clipped(&self.scene, &region),
            None => self.backend.paint(&self.scene, damage),
        };
        // A paint that failed may have left its target half drawn.
        let submission = submission.inspect_err(|_| self.owed_clip = None)?;
        self.owed_clip = Some(DamageRegion::default());
        self.resume_frames.submitted(seen);
        #[cfg(test)]
        if clip.is_some() {
            self.clipped_paints = self.clipped_paints.saturating_add(1);
        }
        self.paints = epoch;
        // A status-only or clipped paint keeps pixels from the last whole
        // one, so it cannot begin a pointer-free run.
        let pointer_free = !self.scene.private_screen() && self.scene.pointer_on_plane();
        self.pointer_free_since = match self.pointer_free_since {
            _ if !pointer_free => None,
            Some(since) => Some(since),
            None if damage == Damage::StatusBar || clip.is_some() => None,
            None => Some(epoch),
        };
        match submission {
            Submission::Queued(frame) => {
                self.in_flight = Some(InFlight {
                    frame,
                    since: Instant::now(),
                    epoch,
                });
                // The frame's commit carries whatever cursor change was staged.
                self.schedule_cursor(None);
            }
            Submission::Presented => {}
        }
        self.last_submission = Some(submission);
        if self.last_submission == Some(Submission::Presented) {
            if let (Some(stamp), Some(next)) = (self.headless_output.as_mut(), next_output) {
                stamp.output = next;
            }
        }
        self.owed_damage = Damage::Unknown;
        self.pending_paint = false;
        if submission == Submission::Presented {
            // The blocking wake may have crossed a reset.
            if self.display.waking && self.poll_reset()? != ResetState::Clear {
                return Ok(());
            }
            self.mark_on_glass(epoch);
        }
        // A cursor change the frame's commit could not carry gives the
        // pointer back to the frame, which then owes a paint.
        if let Some(fault) = self.backend.take_cursor_fault() {
            self.cursor_plane_refused(fault);
        }
        // A paint on glass at once may have let the plane show again; its
        // image goes alone. A cursor refusal met on the way owes the paint
        // that draws the pointer instead, which nothing in flight holds
        // back, so it is taken now. Only that: other paints owed under
        // `mark_on_glass` stay owed, as they always have, since one owed
        // after every paint on glass would never end. A fault is reported
        // once, so the paint taken here meets none.
        let handed_back = std::mem::take(&mut self.pointer_handed_back);
        if submission == Submission::Presented {
            if handed_back && self.pending_paint {
                return self.flush_paint();
            }
            self.flush_cursor();
        }
        Ok(())
    }

    /// The first paint that renders the scene as it stands now: the latest
    /// one, unless a paint is owed, in which case the next.
    fn current_epoch(&self) -> u64 {
        if self.pending_paint || self.compound_settle.is_some() {
            self.paints.saturating_add(1)
        } else {
            self.paints
        }
    }

    /// Paint `epoch` is on glass: tell whatever waits on it outside the lock,
    /// and publish evidence that was waiting for it.
    fn mark_on_glass(&mut self, epoch: u64) {
        self.display.waking = false;
        self.on_glass = self.on_glass.max(epoch);
        // A pointer-free frame on glass is what the cursor plane waits for,
        // and before the evidence below, which may be the plane's.
        self.sync_cursor_plane();
        self.presented.publish(epoch);
        self.publish_presented_evidence();
        self.wake_paced_callbacks();
        self.collect_leases();
    }

    /// A completed flip supplies its own pacing. Between flips, use the
    /// advertised rate even if identical pixels were submitted again.
    fn callback_deadline(&self, client: u64, now: Instant) -> Option<Instant> {
        let (epoch, last) = self.subscribers.get(&client)?.last_callback_batch?;
        let interval = Duration::from_nanos(1_000_000_000 / u64::from(crate::output::REFRESH_HZ));
        let deadline = last + interval;
        (epoch == self.last_flip_epoch && now < deadline).then_some(deadline)
    }

    fn record_callback_batch(&mut self, client: u64, now: Instant) {
        if let Some(subscriber) = self.subscribers.get_mut(&client) {
            subscriber.last_callback_batch = Some((self.last_flip_epoch, now));
        }
    }

    /// Answer callbacks once their paint is on glass and the client can
    /// start its next frame. Older queued or in-transit batches go first.
    pub fn pace_frame_callbacks(
        &mut self,
        client: u64,
        callbacks: Vec<u32>,
        now: Instant,
    ) -> Vec<u32> {
        if callbacks.is_empty() {
            return callbacks;
        }
        let due = self.current_epoch();
        let queued = self.paced_callbacks.contains_key(&client);
        if due <= self.on_glass
            && !queued
            && !self.paced_in_transit.contains_key(&client)
            && self.callback_deadline(client, now).is_none()
        {
            self.record_callback_batch(client, now);
            return callbacks;
        }
        self.paced_callbacks
            .entry(client)
            .or_default()
            .extend(callbacks.into_iter().map(|callback| (due, callback)));
        if due <= self.on_glass && !queued {
            self.wake_layout(client);
        }
        Vec::new()
    }

    /// Take a batch for the configure worker to write outside the lock.
    /// Only a presented batch waiting on the clock needs a timed wake.
    pub fn take_presented_callbacks(
        &mut self,
        client: u64,
        now: Instant,
    ) -> (Vec<u32>, Option<Instant>) {
        let on_glass = self.on_glass;
        let deadline = self.callback_deadline(client, now);
        let Some(held) = self.paced_callbacks.get_mut(&client) else {
            return (Vec::new(), None);
        };
        if deadline.is_some() && held.front().is_some_and(|(due, _)| *due <= on_glass) {
            return (Vec::new(), deadline);
        }
        let mut shown = Vec::new();
        while let Some(&(due, callback)) = held.front() {
            if due > on_glass {
                break;
            }
            held.pop_front();
            shown.push(callback);
        }
        if held.is_empty() {
            self.paced_callbacks.remove(&client);
        }
        if !shown.is_empty() {
            let transit = self.paced_in_transit.entry(client).or_default();
            *transit = transit.saturating_add(shown.len());
            self.record_callback_batch(client, now);
        }
        (shown, None)
    }

    /// The worker wrote `count` callbacks it took.
    pub fn presented_callbacks_sent(&mut self, client: u64, count: usize) {
        if let Some(transit) = self.paced_in_transit.get_mut(&client) {
            *transit = transit.saturating_sub(count);
            if *transit == 0 {
                self.paced_in_transit.remove(&client);
            }
        }
    }

    /// How many of the client's callbacks are held. They count against its
    /// pending-callback bound, as they did before their commit.
    pub fn paced_frame_callbacks(&self, client: u64) -> usize {
        let held = self.paced_callbacks.get(&client).map_or(0, VecDeque::len);
        let transit = self.paced_in_transit.get(&client).copied().unwrap_or(0);
        held.saturating_add(transit)
    }

    /// Wake the configure worker of each client holding a callback whose
    /// paint is on glass. The wake is coalesced, so a full channel means one
    /// is already owed.
    fn wake_paced_callbacks(&self) {
        for (client, held) in &self.paced_callbacks {
            if held.front().is_some_and(|(due, _)| *due <= self.on_glass) {
                if let Some(subscriber) = self.subscribers.get(client) {
                    let _ = subscriber.wake.try_send(());
                }
            }
        }
    }

    /// The latest requested paint's answer; pending or failed requests are None.
    /// Test-only until a production consumer binds this answer to its request.
    /// None supplies no completion evidence; it does not distinguish why.
    #[cfg(test)]
    pub(crate) fn last_submission(&self) -> Option<Submission> {
        self.last_submission
    }

    #[cfg(test)]
    pub(crate) fn output_event(&mut self, event: OutputEvent) -> Result<(), String> {
        self.output_event_at(event, None).map(|_| ())
    }

    /// Only a current, intact flip establishes the clock phase and
    /// justifies announcing a successful flip.
    pub(crate) fn output_event_at(
        &mut self,
        event: OutputEvent,
        timing: Option<(crate::frame_clock::VblankStamp, Instant)>,
    ) -> Result<bool, String> {
        match event {
            OutputEvent::Presented(frame) => self.frame_presented(frame, timing),
            OutputEvent::Changed => Err(
                "the output changed, and td does not yet follow a mode or connection change".into(),
            ),
        }
    }

    fn poll_reset(&mut self) -> Result<ResetState, String> {
        let result = self.backend.poll_reset(self.resetting);
        // A failed wake check cannot publish a frame. Hold it for
        // the watchdog, which either confirms recovery or exits.
        let state = result.as_ref().copied().unwrap_or(ResetState::InProgress);
        if state != ResetState::Clear {
            if !self.resetting {
                eprintln!("td-compositor: GPU reset, repainting the whole output");
            }
            self.frame_clock.reset();
            self.schedule_cursor(None);
            self.pointer_free_since = None;
            self.plane_shows = None;
            self.owed_damage = Damage::Whole;
            self.defer_repaint();
        }
        self.resetting = state == ResetState::InProgress;
        result
    }

    /// The frame in flight reached the screen.
    ///
    /// The one other completion accepted is a RECOVERED frame's: the watchdog
    /// put it on glass by modeset and the kernel reported its flip late.
    /// Anything else is refused, because acting on a completion this runtime
    /// cannot place would release the next frame early.
    fn frame_presented(
        &mut self,
        frame: FrameId,
        timing: Option<(crate::frame_clock::VblankStamp, Instant)>,
    ) -> Result<bool, String> {
        self.poll_reset()?;
        let Some(in_flight) = self.in_flight.filter(|in_flight| in_flight.frame == frame) else {
            if let Some(at) = self.recovered.iter().position(|seen| *seen == frame) {
                self.recovered.remove(at);
                return Ok(false);
            }
            if self.evicted.is_some_and(|evicted| frame <= evicted) {
                return Ok(false);
            }
            return Err(format!(
                "a page-flip completion named frame {:#x}, which is neither in flight nor \
                 recovered",
                frame.cookie()
            ));
        };
        self.backend.frame_presented(in_flight.frame)?;
        self.in_flight = None;
        self.failed_recoveries = 0;
        Ok(self.frame_on_glass(in_flight, timing))
    }

    /// Bound the wait for the frame in flight. Called once a second; a flip
    /// older than `FLIP_DEADLINE` is recovered by the backend and treated as
    /// completed, so a late completion costs one modeset rather than every
    /// frame after it. A failed recovery is tried again on later ticks and
    /// is an error only once `MAX_FAILED_RECOVERIES` have failed in a row.
    ///
    /// With nothing in flight it takes a paint left owed by a failed one, so
    /// a transient failure heals without waiting for a client to ask. A
    /// paint that keeps failing -- a vblank that is dead, not slow, refuses
    /// every flip -- is reported when it starts and when it stops. The
    /// process stays up: that is the one case where the compositor cannot
    /// learn when a frame reached the screen and does not exit, because a
    /// restart cannot revive the vblank either.
    pub(crate) fn output_watchdog(&mut self, now: Instant) -> Result<(), String> {
        self.poll_reset()?;
        if self.resetting {
            return Ok(());
        }
        let Some(in_flight) = self.in_flight else {
            if self.pending_paint && self.compound_settle.is_none() {
                match self.flush_paint() {
                    Ok(()) if self.owed_paint_failing => {
                        self.owed_paint_failing = false;
                        eprintln!("td-compositor: owed paint taken");
                    }
                    Ok(()) => {}
                    Err(error) if !self.owed_paint_failing => {
                        self.owed_paint_failing = true;
                        eprintln!("td-compositor: owed paint failing: {error}");
                    }
                    Err(_) => {}
                }
            } else if !self.pending_paint && self.owed_paint_failing {
                // A client's paint took it: the episode is over either way.
                self.owed_paint_failing = false;
                eprintln!("td-compositor: owed paint taken");
            }
            self.flush_cursor();
            return Ok(());
        };
        let waited = now.saturating_duration_since(in_flight.since);
        if waited < FLIP_DEADLINE {
            return Ok(());
        }
        eprintln!(
            "td-compositor: page flip for frame {:#x} unanswered after {waited:?}; setting the \
             mode again",
            in_flight.frame.cookie()
        );
        self.frame_clock.reset();
        if let Err(error) = self.backend.recover_stalled_frame(in_flight.frame) {
            if self.poll_reset()? != ResetState::Clear {
                return Ok(());
            }
            self.failed_recoveries = self.failed_recoveries.saturating_add(1);
            if self.failed_recoveries >= MAX_FAILED_RECOVERIES {
                return Err(format!(
                    "{error}; {} recoveries of frame {:#x} failed in a row",
                    self.failed_recoveries,
                    in_flight.frame.cookie()
                ));
            }
            eprintln!(
                "td-compositor: recovering frame {:#x} failed ({} of {MAX_FAILED_RECOVERIES}): \
                 {error}",
                in_flight.frame.cookie(),
                self.failed_recoveries
            );
            return Ok(());
        }
        // A blocking modeset can span a reset.
        self.poll_reset()?;
        self.failed_recoveries = 0;
        self.in_flight = None;
        if self.recovered.len() >= MAX_RECOVERED_FRAMES {
            if let Some(forgotten) = self.recovered.pop_front() {
                self.evicted = Some(forgotten);
            }
        }
        self.recovered.push_back(in_flight.frame);
        self.frame_on_glass(in_flight, None);
        Ok(())
    }

    /// Physical input (td-compositor/DESIGN.md, "Display sleep"): restarts
    /// the idle count and wakes a sleeping display, whose owed paint lights
    /// it with the scene as it is now. A wake that fails to paint is logged,
    /// and the paint stays owed for the watchdog's next tick.
    /// Answers whether the display was asleep, so the adapter can keep the
    /// waking key press from reaching anything. Input after the trusted
    /// screen has closed also withdraws a `D` not yet taken.
    pub(crate) fn input_activity(&mut self, now: Instant) -> bool {
        self.display.last_input = now;
        if !self.scene.attention_visible() {
            self.display.requested = false;
        }
        self.wake_display()
    }

    /// Light a sleeping display with its owed paint, answering whether it
    /// was asleep.
    fn wake_display(&mut self) -> bool {
        if !self.display.asleep {
            return self.display.waking;
        }
        self.display.asleep = false;
        self.display.waking = true;
        self.pending_paint = true;
        // Whole: the wake is what may begin a pointer-free run.
        self.owed_clip = None;
        if let Err(error) = self.flush_paint() {
            eprintln!("td-compositor: waking the display: {error}");
        }
        true
    }

    /// The attention menu's `D`: the display sleeps at the next idle tick
    /// once the trusted screen has closed, unless input comes first.
    pub(crate) fn request_display_sleep(&mut self) {
        self.display.requested = true;
    }

    /// Once a second, beside the output watchdog: turn the display off when
    /// asked to or when input has been idle for the backend's limit. Never
    /// under the trusted screen, every frame of which must be seen, nor with
    /// a frame in flight or a compound commit settling; those wait for a
    /// later tick. Never while a remote viewer is attached, either: its
    /// frames and the lock epoch it waits on are paced by the glass, so a
    /// `D` then is dropped. A backend that refuses is logged and asked
    /// again only after another idle period.
    pub(crate) fn display_idle_tick(&mut self, now: Instant) {
        if let Some(prompt) = self.prompt_mut() {
            if prompt
                .pending
                .as_ref()
                .is_some_and(|(_, until, _)| now >= *until)
            {
                prompt.finish(b"No answer from td-agent. Check the model, key and fetch service.");
                if self.desktop.prompt.is_none() {
                    let _ = self.repaint();
                }
            }
        }
        if self.desktop.attached {
            self.display.requested = false;
            return;
        }
        let display = &self.display;
        let idle = display
            .idle
            .is_some_and(|limit| now.saturating_duration_since(display.last_input) >= limit);
        if display.asleep
            || display.waking
            || self.resetting
            || !(display.requested || idle)
            || self.scene.attention_visible()
            || self.in_flight.is_some()
            || self.compound_settle.is_some()
        {
            return;
        }
        self.display.requested = false;
        // The cursor plane first: asleep it shows nothing, and the off
        // commit clears it with the CRTC. It shows again only once the
        // frame that wakes the display is on glass, never onto a CRTC
        // still off.
        let pointer_free = self.pointer_free_since.take();
        if self.plane_shows.is_some() {
            self.backend.hide_cursor();
            self.plane_shows = None;
        }
        match self.backend.sleep_display() {
            Ok(asleep) => {
                self.display.asleep = asleep;
                // The wake is a modeset onto a new phase.
                if asleep {
                    self.frame_clock.reset();
                }
            }
            Err(error) => {
                self.display.last_input = now;
                eprintln!("td-compositor: turning the display off: {error}");
            }
        }
        // Still lit: the frame on glass is as pointer-free as it was.
        if !self.display.asleep && self.scene.cursor_plane().is_some() {
            self.pointer_free_since = pointer_free;
            self.sync_cursor_plane();
            self.flush_cursor();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_idle_sleep(&mut self, idle: Option<Duration>) {
        self.display.idle = idle;
    }

    #[cfg(test)]
    pub(crate) fn display_asleep(&self) -> bool {
        self.display.asleep
    }

    /// A queued frame is on glass. If it is still the latest paint's answer,
    /// that answer becomes `Presented`; what waits on its paint is told; and
    /// the paint owed while it was in flight is taken now.
    ///
    /// That paint failing is logged, not returned. The frame's completion
    /// was accepted, and the paint stays owed for the next request or
    /// watchdog tick, as any failed paint does; returning it would end the
    /// process from the thread that delivers completions.
    fn frame_on_glass(
        &mut self,
        shown: InFlight,
        timing: Option<(crate::frame_clock::VblankStamp, Instant)>,
    ) -> bool {
        // A reset retires the old flip without evidence. Waiters see
        // the whole repaint's completion instead.
        let valid = self.backend.completed().is_some();
        if valid {
            if let Some((stamp, read_at)) = timing {
                self.frame_clock.observe(stamp, read_at);
            }
            if self.last_submission == Some(Submission::Queued(shown.frame)) {
                self.last_submission = Some(Submission::Presented);
            }
            self.last_flip_epoch = shown.epoch;
            self.mark_on_glass(shown.epoch);
            self.republish_application_cursor();
        }
        if let Err(error) = self.flush_paint() {
            eprintln!(
                "td-compositor: owed paint after frame {:#x}: {error}",
                shown.frame.cookie()
            );
        }
        // A cursor change staged while the frame was in flight, which no
        // paint took, goes alone.
        self.flush_cursor();
        valid
    }

    #[cfg(test)]
    pub(crate) fn frame_in_flight(&self) -> Option<FrameId> {
        self.in_flight.map(|in_flight| in_flight.frame)
    }

    /// Hands each repaint, focus change and input delivery that could
    /// reach a client to resume detection first. The evdev adapter's start
    /// calls it once, in the paired profile.
    pub(crate) fn hold_for_resume(&mut self, resume: Arc<crate::input::Resume>) {
        self.resume = Some(resume);
    }

    /// Whether a suspend's lock is owed and not yet made
    /// (td-compositor/DESIGN.md item 7): a paint that could show a client,
    /// and focus and input for one, wait for it. Nothing waits on a private
    /// screen, the lock surface's or the attention screen's, so the lock's
    /// own paint and focus never do.
    fn resume_withholds(&self) -> bool {
        !self.scene.private_screen() && self.resume.as_ref().is_some_and(|resume| resume.holds())
    }

    /// Bring the cursor plane to what the scene asks of it. Clearing it is
    /// never put off; showing waits for `pointer_free_since` on glass and is
    /// withheld while a resume is. A new image is written and staged, the
    /// same one moved. Each is STAGED for the next commit: a frame's, or
    /// `flush_cursor`'s when no frame is made. A show the backend defers
    /// while a commit is in flight leaves the plane as it was, and the
    /// completion asks again. A refusal gives the pointer back to the frame
    /// for good.
    fn sync_cursor_plane(&mut self) {
        if let Some(fault) = self.backend.take_cursor_fault() {
            self.cursor_plane_refused(fault);
        }
        if self.scene.cursor_plane().is_none() {
            return;
        }
        let ready = !self.display.asleep
            && !self.resume_withholds()
            && self
                .pointer_free_since
                .is_some_and(|since| since <= self.on_glass);
        let shown = self.plane_shows;
        // Cursor evidence follows whichever shows the pointer: a new image
        // on the plane, or a frame that draws it again.
        let mut owner_changed = false;
        let result = match self.scene.plane_cursor() {
            PlaneCursor::Shown {
                image,
                corner,
                identity,
            } if ready => {
                let request = match shown {
                    Some(shown) if shown.identity == identity && shown.corner == corner => {
                        Ok(CursorUpdate::Staged)
                    }
                    Some(shown) if shown.identity == identity => self.backend.move_cursor(corner),
                    _ => self.backend.show_cursor(image, corner),
                };
                request.map(|update| match update {
                    CursorUpdate::Staged => {
                        owner_changed = shown.is_none_or(|shown| shown.identity != identity);
                        Some(PlaneShown { identity, corner })
                    }
                    CursorUpdate::Deferred => shown,
                })
            }
            cursor => {
                // Once, at the hand-over: asking on every paint would keep
                // raising the epoch the evidence waits for.
                owner_changed = matches!(cursor, PlaneCursor::Software) && shown.is_some();
                if shown.is_some() {
                    self.backend.hide_cursor();
                }
                Ok(None)
            }
        };
        match result {
            Ok(shows) => {
                self.plane_shows = shows;
                if owner_changed {
                    // A hand-over to the frame is shown by a paint not yet
                    // made: owed first, so the evidence waits for it.
                    if shows.is_none() {
                        self.defer_repaint();
                    }
                    self.republish_application_cursor();
                }
            }
            Err(fault) => self.cursor_plane_refused(fault),
        }
    }

    /// Commit a staged cursor change alone, when nothing is in flight and
    /// no paint is about to carry it. The commit is in flight like a frame,
    /// and its completion is accepted like one: it shows the paint already
    /// on glass, with the cursor plane changed.
    ///
    /// An image or a move waits for the frame clock's deadline, just before
    /// the next vblank, so a client frame owed before then carries it in
    /// its own commit; with no phase known it goes at once. A clear always
    /// goes at once.
    fn flush_cursor(&mut self) {
        if self.resetting
            || self.in_flight.is_some()
            || self.display.asleep
            || self.compound_settle.is_some()
        {
            return;
        }
        // An owed paint about to be taken carries the change with its frame.
        if self.pending_paint && !self.resume_withholds() {
            return;
        }
        match self.backend.staged_cursor() {
            StagedCursor::Nothing => {
                self.schedule_cursor(None);
                return;
            }
            StagedCursor::Image => {
                let now = self.clock_now();
                let deadline = self.frame_clock.commit_deadline(
                    now,
                    self.backend.refresh_period(),
                    crate::frame_clock::CURSOR_COMMIT_MARGIN,
                );
                if let Some(deadline) = deadline.filter(|deadline| *deadline > now) {
                    self.schedule_cursor(Some(deadline));
                    return;
                }
            }
            StagedCursor::Clear => {}
        }
        self.schedule_cursor(None);
        self.commit_cursor_now();
    }

    /// The frame clock's deadline for a staged cursor change came: the
    /// change goes with a paint owed by then, else alone. Called by the
    /// thread that waits for it.
    pub(crate) fn frame_clock_tick(&mut self, now: Instant) {
        if self.cursor_deadline.is_none_or(|deadline| deadline > now) {
            return;
        }
        self.schedule_cursor(None);
        // The completion, or the wake, asks again. A compound commit settles
        // under the one lock hold that began it, so none is seen here; and
        // the watchdog's idle `flush_cursor` backs every case within a tick.
        if self.resetting
            || self.in_flight.is_some()
            || self.display.asleep
            || self.compound_settle.is_some()
        {
            return;
        }
        if self.pending_paint && !self.resume_withholds() {
            // A paint that fails stays owed, and the watchdog's owed-paint
            // tick retries and reports it, once per episode.
            let _ = self.flush_paint();
            return;
        }
        self.commit_cursor_now();
    }

    /// The thread that waits for cursor deadlines.
    pub(crate) fn set_clock_wake(&mut self, wake: &'static crate::frame_clock::ClockWake) {
        self.clock_wake = Some(wake);
    }

    fn schedule_cursor(&mut self, deadline: Option<Instant>) {
        self.cursor_deadline = deadline;
        if let Some(wake) = self.clock_wake {
            wake.set(deadline);
        }
    }

    fn clock_now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        Instant::now()
    }

    fn commit_cursor_now(&mut self) {
        if let Some(frame) = self.backend.commit_cursor() {
            self.in_flight = Some(InFlight {
                frame,
                since: Instant::now(),
                epoch: self.paints,
            });
        }
        if let Some(fault) = self.backend.take_cursor_fault() {
            self.cursor_plane_refused(fault);
            // The pointer is now on neither the plane nor a frame: paint the
            // frame that draws it, and carries the plane's last clear, now.
            if let Err(error) = self.flush_paint() {
                eprintln!("td-compositor: drawing the pointer after a refusal: {error}");
            }
        }
    }

    /// The cursor plane refused a request: clear it if it will, and draw the
    /// pointer into the frame from the next paint on, which carries that
    /// clear.
    fn cursor_plane_refused(&mut self, fault: CursorFault) {
        eprintln!("td-compositor: cursor plane refused ({fault}); drawing the pointer instead");
        self.backend.hide_cursor();
        self.plane_shows = None;
        self.pointer_free_since = None;
        self.scene.set_cursor_plane(None);
        self.defer_repaint();
        self.pointer_handed_back = true;
        self.republish_application_cursor();
    }

    /// Ask again for cursor evidence a change of owner may now give.
    /// Logged, not returned: an observer that went away does not fail the
    /// pointer.
    fn republish_application_cursor(&mut self) {
        if let Err(error) = self.publish_application_cursor() {
            eprintln!("td-compositor: application cursor: {error}");
        }
    }

    /// Whether the cursor plane shows the scene's cursor as it stands.
    fn plane_shows_scene_cursor(&self) -> bool {
        match self.scene.plane_cursor() {
            PlaneCursor::Shown { identity, .. } => {
                self.plane_shows
                    .is_some_and(|shown| shown.identity == identity)
                    && self.backend.cursor_settled()
            }
            PlaneCursor::Software | PlaneCursor::Hidden => false,
        }
    }

    /// Owe a paint instead of taking one. The scene is already current, so any
    /// repaint before the flush settles the debt.
    pub fn defer_repaint(&mut self) {
        self.owed_clip = None;
        self.last_submission = None;
        self.pending_paint = true;
    }

    /// Take a paint already owed, which asks for nothing new: what it must
    /// redraw is whatever the requests that owed it said.
    pub fn flush_paint(&mut self) -> Result<(), String> {
        if self.pending_paint {
            return self.repaint_with_damage(self.owed_damage);
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn paint_pending(&self) -> bool {
        self.pending_paint
    }

    #[cfg(test)]
    pub fn take_writes(&mut self) -> Vec<(u64, usize)> {
        self.framebuffer_for_test().take_writes()
    }

    /// The fbdev backend every runtime test builds, for its own fault hooks.
    #[cfg(test)]
    pub(crate) fn framebuffer_for_test(&mut self) -> &mut Framebuffer {
        self.backend
            .as_any_mut()
            .downcast_mut::<Framebuffer>()
            .expect("runtime tests drive the fbdev backend")
    }

    /// Open a window BELOW another, settling as every other mutation does.
    /// Test-only: a new window JOINS the container the focused one is in, so
    /// a test that wants a column makes one the way an operator does — with
    /// the drop onto a bottom edge — rather than by setting a mode first.
    ///
    /// On `Runtime` rather than reaching into the scene, because the scene's
    /// own drop publishes nothing: a test that moved the tree behind the
    /// runtime's back would then compare against a stale snapshot.
    #[cfg(test)]
    pub fn drop_below(&mut self, moved: SurfaceKey, over: SurfaceKey) -> Result<(), String> {
        assert!(
            self.scene.drop_below(moved, over),
            "the drop that opens a window below another moved nothing"
        );
        self.settle(true)
    }

    #[cfg(test)]
    pub fn commit(&mut self, key: SurfaceKey, surface: Surface) -> Result<(), String> {
        let parent = self.toplevel_parent(key);
        let layout_changed = self.scene.commit_parented(key, surface, parent)?;
        self.settle(layout_changed)
    }

    /// Everything one `wl_surface.commit` applies to the scene, applied
    /// TOGETHER: the pixels if it attached a buffer, the input region if that
    /// changed, and the window geometry if one took effect. One lock and one
    /// settle, because the protocol applies a commit atomically and because
    /// these three answer the same question between them — which pixels of this
    /// surface the pointer is over. Applied in halves, the input thread could
    /// take the lock in the middle and route a click through the new buffer
    /// under the previous crop, and the frame in that window would be painted
    /// that way too.
    ///
    /// Which of the two settles is owed depends on what arrived, and the
    /// distinction is the one the separate calls made: pixels and a crop change
    /// what is DRAWN, where an input region changes only where the pointer
    /// lands.
    pub fn apply_commit(
        &mut self,
        key: SurfaceKey,
        surface: Option<Surface>,
        input_region: Option<Option<SharedInputRegion>>,
        geometry: Option<WindowGeometry>,
    ) -> Result<(), String> {
        self.apply_contents(key, surface.map(Contents::Copied), input_region, geometry)
    }

    #[cfg(test)]
    pub(crate) fn subsurface_root(&self, key: SurfaceKey) -> Option<SurfaceKey> {
        self.scene.subsurface_root(key)
    }

    #[cfg(test)]
    pub(crate) fn surface_bytes(&self, key: SurfaceKey) -> Option<&[u8]> {
        self.scene.surface(key)?.linear_bytes()
    }

    #[cfg(test)]
    pub(crate) fn surface_opacity(&self, key: SurfaceKey) -> Option<crate::buffer::Opacity> {
        Some(self.scene.surface(key)?.opacity())
    }

    /// Hand `read` the bytes of `key`'s current surface when the copy it
    /// makes has the same geometry and format, so they are overwritten in
    /// place; `None` when the copy needs storage of its own. A dismissed
    /// popup is never refilled, so its refusal still holds the old pixels.
    /// Runs under the runtime lock like every render, so no paint sees a
    /// read in progress. A failed read leaves the surface torn between the
    /// client's own old and new rows and fails the commit, ending the client.
    pub fn refill_surface(
        &mut self,
        key: SurfaceKey,
        width: usize,
        height: usize,
        format: u32,
        read: impl FnOnce(&mut [u8]) -> Result<(), String>,
    ) -> Option<Result<(), String>> {
        if self.popup_dismissed(key) {
            return None;
        }
        let target = self.scene.refill_target(key, width, height, format)?;
        let read = read(target);
        // A read that failed part way left pixels no damage names.
        if read.is_err() {
            self.owed_clip = None;
        }
        Some(read)
    }

    /// `apply_commit` for contents that may already be in the scene, as a
    /// refill (`refill_surface`) leaves them.
    pub fn apply_contents(
        &mut self,
        key: SurfaceKey,
        contents: Option<Contents>,
        input_region: Option<Option<SharedInputRegion>>,
        geometry: Option<WindowGeometry>,
    ) -> Result<(), String> {
        let mut layout_changed = false;
        let mut painted = false;
        let mut aimed = false;
        let attached = contents.is_some();
        let measured_application_content = self.application_content_of(key, contents.as_ref());
        let mut application_content = None;
        let mut refilled = None;
        if let Some(contents) = contents {
            // A refill is of a surface already stored and mapped, which a
            // same-shaped copy would only replace: no layout change.
            match contents {
                Contents::Copied(surface) => {
                    let parent = self.toplevel_parent(key);
                    layout_changed = self.scene.commit_parented(key, surface, parent)?;
                }
                Contents::Refilled(damage) => refilled = Some(damage),
            }
            application_content =
                self.application_content_committed(key, measured_application_content);
            painted = true;
        }
        if let Some(input_region) = input_region {
            aimed |= self.scene.set_input_region(key, input_region);
        }
        let cropped = geometry.is_some() && self.crop_shows(key, geometry);
        painted |= cropped;
        if painted {
            match refilled {
                Some(damage) if !cropped && !layout_changed => {
                    self.settle_contents(key, &damage)?
                }
                _ => self.settle(layout_changed)?,
            }
            if attached {
                if let Some((root, content_pixels)) = application_content {
                    self.application_window_mapped(root, key, content_pixels)?;
                }
                self.application_stored_surfaces(Some(key))?;
            }
            return Ok(());
        }
        if aimed {
            return self.refresh_focus();
        }
        Ok(())
    }

    /// Apply a subsurface's committed contents without making it a layout
    /// leaf. Visibility and coordinates come from the active parent edge in
    /// the scene, so storing pixels before the parent maps remains harmless.
    pub fn commit_subsurface(
        &mut self,
        key: SurfaceKey,
        surface: Option<Surface>,
        input_region: Option<Option<SharedInputRegion>>,
    ) -> Result<(), String> {
        self.commit_subsurface_contents(key, surface.map(Contents::Copied), input_region)
    }

    /// `commit_subsurface` for contents a refill may have put in place.
    pub fn commit_subsurface_contents(
        &mut self,
        key: SurfaceKey,
        contents: Option<Contents>,
        input_region: Option<Option<SharedInputRegion>>,
    ) -> Result<(), String> {
        let mut painted = false;
        let mut aimed = false;
        let measured_application_content = self.application_content_of(key, contents.as_ref());
        let mut application_content = None;
        let mut refilled = None;
        if let Some(contents) = contents {
            match contents {
                Contents::Copied(surface) => self.scene.commit_subsurface(key, surface)?,
                Contents::Refilled(damage) => refilled = Some(damage),
            }
            application_content =
                self.application_content_committed(key, measured_application_content);
            painted = true;
        }
        if let Some(input_region) = input_region {
            aimed |= self.scene.set_input_region(key, input_region);
        }
        if painted {
            match refilled {
                Some(damage) => self.settle_contents(key, &damage)?,
                None => self.settle(false)?,
            }
            if let Some((root, content_pixels)) = application_content {
                self.application_window_mapped(root, key, content_pixels)?;
            }
            self.application_stored_surfaces(Some(key))?;
            return Ok(());
        }
        if aimed {
            return self.refresh_focus();
        }
        Ok(())
    }

    /// The parent-commit half of subsurface state: activate new edges, apply
    /// scheduled positions, and replace the sibling stack as one scene answer.
    pub fn configure_subsurfaces(
        &mut self,
        parent: SurfaceKey,
        children: &[(SurfaceKey, i32, i32)],
        stack: Vec<Option<SurfaceKey>>,
    ) -> Result<(), String> {
        let mut changed = false;
        for (key, x, y) in children {
            changed |= self.scene.associate_subsurface(*key, parent, *x, *y);
        }
        changed |= self.scene.stack_subsurfaces(parent, stack);
        if changed {
            self.settle(false)?;
            self.application_stored_surfaces(None)?;
        }
        Ok(())
    }

    pub fn detach_subsurface(&mut self, key: SurfaceKey) -> Result<(), String> {
        if let Some(ready) = self.application_ready.as_mut() {
            ready.surface_content.remove(&key);
        }
        if self.scene.detach_subsurface(key) {
            return self.settle(false);
        }
        Ok(())
    }

    pub fn take_subsurface(&mut self, key: SurfaceKey) -> Result<Option<Surface>, String> {
        if let Some(ready) = self.application_ready.as_mut() {
            ready.surface_content.remove(&key);
        }
        let surface = self.scene.take_subsurface(key)?;
        if surface.is_some() {
            self.settle(false)?;
        }
        Ok(surface)
    }

    /// A commit's new opaque region for `key`, before the commit's buffer
    /// is stored, so the buffer is measured against it. Repaints when a
    /// stored buffer's opacity changed, since an `ARGB8888` buffer the
    /// region covers composites opaque.
    pub fn set_opaque_region(
        &mut self,
        key: SurfaceKey,
        region: Option<SharedInputRegion>,
    ) -> Result<(), String> {
        if self.scene.set_opaque_region(key, region) {
            return self.settle(false);
        }
        Ok(())
    }

    pub fn replace_inactive_surface(
        &mut self,
        key: SurfaceKey,
        charge: BufferCharge,
    ) -> Result<(), String> {
        self.scene.replace_inactive_surface(key, charge)
    }

    pub fn detach_inactive_surface(&mut self, key: SurfaceKey) {
        self.scene.detach_inactive_surface(key);
    }

    pub fn restore_inactive_subsurface(
        &mut self,
        key: SurfaceKey,
        surface: Surface,
        input_region: Option<SharedInputRegion>,
    ) -> Result<(), String> {
        let measured_application_content = self.application_content_pixels(key, Some(&surface));
        let dmabuf = surface.is_dmabuf();
        self.scene.restore_inactive_subsurface(key, surface)?;
        // A role-less dmabuf is shown from here, so it is copied whole; a
        // snapshot it kept from an earlier placement shows meanwhile.
        if dmabuf {
            self.queue_copy(key, &DamageRegion::default(), true, true);
        }
        let application_content =
            self.application_content_committed(key, measured_application_content);
        self.scene.set_input_region(key, input_region);
        self.settle(false)?;
        if let Some((root, content_pixels)) = application_content {
            self.application_window_mapped(root, key, content_pixels)?;
        }
        self.application_stored_surfaces(Some(key))
    }

    pub fn remove_subsurface(&mut self, key: SurfaceKey) -> Result<(), String> {
        if let Some(ready) = self.application_ready.as_mut() {
            ready.surface_content.remove(&key);
        }
        if self.scene.remove_subsurface(key) {
            return self.settle(false);
        }
        Ok(())
    }

    /// A popup's pixels and where they go, applied together for `apply_commit`'s
    /// reason. Settling rather than repainting: the LAYOUT does not change — a
    /// popup is in no arrangement — but a menu appearing changes what the
    /// pointer is over, and `settle` is what re-answers that and publishes it.
    pub fn commit_popup(
        &mut self,
        key: SurfaceKey,
        surface: Option<Surface>,
        placement: PopupPlacement,
        input_region: Option<Option<SharedInputRegion>>,
        geometry: Option<WindowGeometry>,
    ) -> Result<(), String> {
        self.commit_popup_contents(
            key,
            surface.map(Contents::Copied),
            placement,
            input_region,
            geometry,
        )
    }

    /// `commit_popup` for contents a refill may have put in place. A
    /// dismissed popup is never refilled (`refill_surface`), so the refusal
    /// below still keeps a dismissed menu's new pixels off the screen.
    pub fn commit_popup_contents(
        &mut self,
        key: SurfaceKey,
        contents: Option<Contents>,
        placement: PopupPlacement,
        input_region: Option<Option<SharedInputRegion>>,
        geometry: Option<WindowGeometry>,
    ) -> Result<(), String> {
        // A menu td has already recorded as OVER does not come back, and this
        // is the line that makes the dismissal enforced rather than advised.
        // The client's commit and the dismissal are separated by nothing it
        // can see: the shell reads its configure gate at the top of
        // `commit_surface` and reaches here whole buffer copies later, so a
        // commit that passed that gate legitimately can arrive after the press
        // took the menu down. Refusing HERE closes it because both this and
        // the dismissal run under the runtime lock, which is the only lock
        // either shares — review found the guarantee resting on the gate
        // instead, where the window is wide enough for an ordinary repaint.
        //
        // Refused rather than failed: the client committed before it could
        // know, which is nobody's protocol error, and `popup_done` is already
        // on its way. It comes back by DESTROYING the popup and asking again,
        // which is what the event asked for. A poisoned registration lock
        // refuses too, the same safe direction `Client::popup_dismissed`
        // takes: no thread can be trusted to have finished a take-down.
        let dismissed = self.popup_dismissed(key);
        let mut refilled = None;
        let mut painted = false;
        if let Some(contents) = contents {
            // The PIXELS are what a dismissal refuses, and only the pixels.
            // The shell takes its pending geometry to get here, so returning
            // early would drop that crop on the floor and the menu would map
            // again with none — a toolkit's shadow drawn as menu, or the menu
            // clipped. So GEOMETRY is still recorded below, and it shows
            // nothing by itself: every road that records a dismissal unmaps
            // first, `crop_shows` asks whether the key is mapped before it
            // owes a paint, and a crop is only read with a buffer in hand.
            // The input region below is a no-op after a real dismissal for
            // the same reason — the unmap already dropped it, and the scene
            // refuses a key it no longer holds — and is left to answer for
            // itself rather than special-cased.
            //
            // One arm diverges and is worth naming: a POISONED registration
            // lock refuses here without anything having unmapped the menu, so
            // it is still on screen and BOTH land on it — the crop, which
            // repaints the old pixels under a rectangle meant for the buffer
            // just refused, and the input region, which can then hit-test
            // against pixels that do not match it. That is a cosmetic
            // mis-crop in a compositor that has already had a thread panic
            // under it, and cheaper than dropping the crop for everyone.
            if !dismissed {
                match contents {
                    Contents::Copied(surface) => {
                        self.scene.commit_popup(key, surface, placement)?
                    }
                    // Only a menu that stayed where it was changed nothing
                    // but its pixels.
                    Contents::Refilled(damage) => {
                        if !self.scene.place_popup(key, placement) {
                            refilled = Some(damage);
                        }
                    }
                }
                painted = true;
            }
        }
        let mut aimed = false;
        if let Some(input_region) = input_region {
            aimed |= self.scene.set_input_region(key, input_region);
        }
        // A menu's geometry is what a toolkit draws its SHADOW outside, so a
        // popup that ignored one would anchor the shadow's corner at the
        // positioner's point and clip the menu itself away at the far edge.
        let cropped = geometry.is_some() && self.crop_shows(key, geometry);
        painted |= cropped;
        if painted {
            return match refilled {
                Some(damage) if !cropped => self.settle_contents(key, &damage),
                _ => self.settle(false),
            };
        }
        if aimed {
            return self.refresh_focus();
        }
        Ok(())
    }

    /// A popup took the seat's explicit grab, which is what hands it the
    /// keyboard: "the top most grabbing popup will always have keyboard
    /// focus".
    ///
    /// Answers focus rather than settling. A grab changes who is listening
    /// and not one pixel — the menu is drawn the same whether it holds the
    /// seat or not — so there is no paint to owe. It is answered at all,
    /// rather than left to the commit that maps the menu, because the
    /// ORDERING that makes this a no-op today is the shell's rule and not
    /// this layer's: a grab arrives before the first buffer, so the popup is
    /// never in the stack yet and `topmost_grab` cannot name it. A grab that
    /// did change the answer and was not answered here would hold the
    /// keyboard on the window behind until something unrelated settled.
    pub fn grab_popup(&mut self, key: SurfaceKey) -> Result<(), String> {
        if !self.scene.grab_popup(key) {
            return Ok(());
        }
        self.refresh_focus()
    }

    /// The seat's grab given up without the pixels going anywhere, which is
    /// the shape both object-lifetime ends have: the xdg_popup destroyed, and
    /// the wl_surface destroyed. `Scene::release_grab` says why both are
    /// separate from a mapping ending.
    ///
    /// Answers focus for `grab_popup`'s reason and its mirror: if the popup
    /// giving this up was the one holding the keyboard, the keyboard is owed
    /// to whatever is left holding one, and no caller is guaranteed to settle
    /// afterwards.
    pub fn release_grab(&mut self, key: SurfaceKey) -> Result<(), String> {
        if !self.scene.release_grab(key) {
            return Ok(());
        }
        self.refresh_focus()
    }

    #[cfg(test)]
    pub fn popup_placement(&self, key: SurfaceKey) -> Option<PopupPlacement> {
        self.scene.popup_placement(key)
    }

    pub fn popup_constraint(&self, parent: SurfaceKey) -> Option<PopupConstraint> {
        let size = self.desktop_dimensions();
        self.scene.popup_constraint(parent, size.width, size.height)
    }

    #[cfg(test)]
    pub fn popup_stack(&self) -> Vec<SurfaceKey> {
        self.scene.popup_stack()
    }

    /// A popup taken down — by a null attach, by its role object going away,
    /// by an orphan's buffer being declined, or by an unplaceable popup being
    /// dismissed at its initial commit. Settles for the reason above: the
    /// pointer may have been over it. A destroyed SURFACE goes through
    /// `remove` instead.
    ///
    /// Returns the submenus that went with it, which a caller keeping its own
    /// account of these pixels has to give back.
    pub fn unmap_popup(&mut self, key: SurfaceKey) -> Result<Vec<SurfaceKey>, String> {
        let (drawn, dropped) = self.scene.unmap_popup(key);
        self.retire_cascade(&dropped);
        // `drawn` alone, and the descendants need no second condition: a
        // popup resolves its position by walking placements up to a visible
        // TILE, so a chain that passes through a surface with no placement
        // reaches no root and was never on screen. When this key was not
        // drawn, nothing standing on it was either.
        if drawn {
            self.settle(false)?;
        }
        Ok(dropped)
    }

    /// A client named its cursor: a hotspot, or `None` for a null surface,
    /// which asks for no cursor at all. Repaints only for a change, so a
    /// toolkit re-setting the same cursor on every enter costs nothing.
    ///
    /// A cursor is not a tile — it enters no layout, takes no focus and
    /// publishes nothing — so this repaints rather than settling.
    pub fn set_cursor(
        &mut self,
        client: u64,
        request: Option<CursorRequest>,
    ) -> Result<(), String> {
        if self.scene.set_cursor(client, request) {
            self.repaint()?;
            self.publish_application_cursor()?;
        }
        Ok(())
    }

    /// What a cursor-role surface contains. Retained whether or not the
    /// client is pointing with it, so only a commit to the surface actually
    /// being pointed with repaints; the caller owes its client the buffer
    /// release regardless of either.
    ///
    /// The contents and the offset are the two halves of ONE attach and are
    /// applied together, since the protocol makes the offset part of the
    /// attach and either alone would be a repaint of half a commit.
    pub fn commit_cursor(
        &mut self,
        key: SurfaceKey,
        image: Surface,
        offset: (i32, i32),
    ) -> Result<(), String> {
        let contents = self.scene.commit_cursor(key, image);
        // A cursor declines a dmabuf, so a role-less surface's leased one
        // promoted here may have just lost its last holder.
        self.collect_leases();
        if self.scene.offset_cursor(key, offset) || contents {
            self.repaint()?;
            self.publish_application_cursor()?;
        }
        Ok(())
    }

    /// The pixels behind a named cursor are taken away by a null attach, which
    /// carries an offset like any other.
    pub fn detach_cursor(&mut self, key: SurfaceKey, offset: (i32, i32)) -> Result<(), String> {
        let contents = self.scene.detach_cursor(key);
        if self.scene.offset_cursor(key, offset) || contents {
            return self.repaint();
        }
        Ok(())
    }

    /// `settle` for a commit that changed nothing but `key`'s pixels inside
    /// `damage`, in its buffer's pixels: the paint it owes may redraw only
    /// where that shows on the output, unless something else already owes
    /// more.
    fn settle_contents(&mut self, key: SurfaceKey, damage: &DamageRegion) -> Result<(), String> {
        self.settle_owing(false, Some((key, damage)))
    }

    /// Settle the screen, the input aim and the clients for a change already
    /// made to the scene. `layout_changed` false skips rebuilding the
    /// published map, which the commit path takes on every client frame.
    ///
    /// Every step runs whatever the one before it did: only the paint is
    /// owed anywhere, so a step skipped here is lost outright. Failures are
    /// reported together rather than first-wins, as the overlay rollback
    /// paths report theirs.
    fn settle(&mut self, layout_changed: bool) -> Result<(), String> {
        self.settle_owing(layout_changed, None)
    }

    fn settle_owing(
        &mut self,
        mut layout_changed: bool,
        contents: Option<(SurfaceKey, &DamageRegion)>,
    ) -> Result<(), String> {
        if layout_changed {
            layout_changed |= self.enforce_parent_layout();
        }
        match (contents, self.owed_clip.as_mut()) {
            (Some((key, damage)), Some(owed)) => {
                let crate::output::OutputDimensions { width, height } =
                    self.backend.output().dimensions;
                self.scene
                    .damage_on_output(key, damage, width, height, owed);
            }
            (Some(_), None) => {}
            (None, _) => self.owed_clip = None,
        }
        if let Some(compound) = self.compound_settle.as_mut() {
            self.last_submission = None;
            match contents {
                Some(_) => compound.paint_contents = true,
                None => compound.paint = true,
            }
            compound.focus = true;
            compound.layout_changed |= layout_changed;
            return Ok(());
        }
        let mut failures = Vec::new();
        if let Err(error) = self.repaint_with_damage(self.owed_damage) {
            failures.push(error);
        }
        if let Err(error) = self.refresh_focus() {
            failures.push(error);
        }
        if layout_changed && self.refresh_layout() {
            self.publish_layout();
        }
        if failures.is_empty() {
            return Ok(());
        }
        Err(failures.join("; "))
    }

    pub fn begin_compound_commit(&mut self) -> Result<(), String> {
        if self.compound_settle.is_some() {
            return Err("nested runtime compound commit".to_string());
        }
        self.compound_settle = Some(CompoundSettle::default());
        Ok(())
    }

    pub fn finish_compound_commit(&mut self) -> Result<(), String> {
        let compound = self
            .compound_settle
            .take()
            .ok_or_else(|| "runtime compound commit was not started".to_string())?;
        let mut layout_changed = compound.layout_changed;
        if layout_changed {
            layout_changed |= self.enforce_parent_layout();
        }
        let mut failures = Vec::new();
        let painted = if compound.paint {
            self.repaint()
        } else if compound.paint_contents {
            self.repaint_with_damage(self.owed_damage)
        } else {
            Ok(())
        };
        // After the paint is requested, so a buffer this transaction stopped
        // showing waits for the paint that renders the scene without it.
        self.collect_leases();
        if let Err(error) = painted {
            failures.push(error);
        }
        if compound.focus {
            if let Err(error) = self.refresh_focus() {
                failures.push(error);
            }
        }
        if layout_changed && self.refresh_layout() {
            self.publish_layout();
        }
        if failures.is_empty() {
            if let Some((root, content_surface, content_pixels)) = compound.application_ready {
                if self.application_evidence_is_current(root, content_surface, content_pixels) {
                    if let Err(error) =
                        self.publish_application_ready(root, content_surface, content_pixels)
                    {
                        failures.push(error);
                    }
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }

    /// A window's own bounds inside its surface took effect, or went with the
    /// xdg_surface that owned them. Both halves of the settle are owed: the
    /// crop decides which pixels are drawn AND which of them the pointer is
    /// over, so a geometry that moved without a focus refresh would leave the
    /// pointer reported at an offset from where it is drawn.
    ///
    /// No layout change: a tile's size is the layout's, and the geometry only
    /// says which part of the client's buffer fills it.
    pub fn set_window_geometry(
        &mut self,
        key: SurfaceKey,
        geometry: Option<WindowGeometry>,
    ) -> Result<(), String> {
        if self.crop_shows(key, geometry) {
            return self.settle(false);
        }
        Ok(())
    }

    /// Store a geometry, and answer whether the screen can tell. A crop on a
    /// surface with no pixels is neither drawn nor aimed at, which `set_title`
    /// skips its repaint for the same way — and both ends of a window's life
    /// take that path, the geometry set on the commit before the first buffer
    /// and the one dropped by an xdg_surface destroy after the unmap.
    fn crop_shows(&mut self, key: SurfaceKey, geometry: Option<WindowGeometry>) -> bool {
        self.scene.set_window_geometry(key, geometry) && self.scene.is_mapped(key)
    }

    /// What geometry took effect, for the server's tests: the request is the
    /// server's and the crop is the scene's, so this is the seam between them.
    #[cfg(test)]
    pub fn window_geometry(&self, key: SurfaceKey) -> Option<WindowGeometry> {
        self.scene.window_geometry(key)
    }

    /// Take a toplevel's title, and repaint if the band showing it is on
    /// screen. Both halves of that condition matter: an unchanged title is
    /// what a client resending the same string every commit sends, and a
    /// title on a surface with no pixels is the ordinary opening sequence —
    /// set before the first buffer, drawn by the commit that maps it.
    ///
    /// Deferring instead would not do. `flush_paint` is driven from the input
    /// loop, so a rename on an idle machine would sit owed and unpainted, and
    /// the band would show the previous name with nothing on screen to say so.
    pub fn set_title(&mut self, key: SurfaceKey, title: String) -> Result<(), String> {
        if self.scene.set_title(key, title) && self.scene.is_mapped(key) {
            self.repaint()?;
        }
        Ok(())
    }

    /// Retain an xdg_toplevel app id, and compare it with the configured boot
    /// oracle. The match must precede the observed commit, so a failed paint
    /// cannot later be mistaken for a presented window merely because the
    /// surface remains mapped in the scene model.
    ///
    /// The retention is newer than the comparison and they are independent:
    /// this used to keep no client text of this kind at all, and the control
    /// report now needs a name a caller can predict. The oracle reads the
    /// ARGUMENT rather than what is stored, so bounding the stored copy
    /// cannot change which app ids match.
    pub fn set_application_id(&mut self, key: SurfaceKey, app_id: &str) -> Result<(), String> {
        // Retained BEFORE the oracle, and deliberately: the oracle returns
        // early when no application is configured, which is every ordinary
        // session, so retaining below it would store an app id only on the
        // boot-observer path and leave the control report empty exactly where
        // a caller uses it. The oracle's own comparison is untouched — it
        // reads the argument, not what is stored.
        self.scene.set_app_id(key, app_id);
        let mapped = self.scene.is_mapped(key);
        let matched = {
            let Some(ready) = self.application_ready.as_mut() else {
                return Ok(());
            };
            if ready.expected_app_id == app_id {
                ready.candidates.insert(key)
            } else {
                ready.candidates.remove(&key);
                ready
                    .surface_content
                    .retain(|surface, _| surface.client != key.client);
                false
            }
        };
        if matched && self.application_diagnostic_slot() {
            eprintln!(
                "td-compositor: application observer matched app id \
                 client={} surface={} mapped={mapped}",
                key.client, key.object,
            );
        }
        Ok(())
    }

    fn application_diagnostic_slot(&mut self) -> bool {
        diagnostic_slot(&mut self.application_ready)
    }

    /// `application_content_pixels` for what a commit brought, which a
    /// refill has already put in the scene.
    fn application_content_of(
        &mut self,
        key: SurfaceKey,
        contents: Option<&Contents>,
    ) -> Option<[usize; 2]> {
        let surface = match contents {
            None => None,
            Some(Contents::Copied(surface)) => Some(surface),
            Some(Contents::Refilled(_)) => self.scene.surface(key),
        };
        scan_application_content(&mut self.application_ready, &self.scene, key, surface)
    }

    fn application_content_pixels(
        &mut self,
        key: SurfaceKey,
        surface: Option<&Surface>,
    ) -> Option<[usize; 2]> {
        scan_application_content(&mut self.application_ready, &self.scene, key, surface)
    }
}

/// The candidate-content counts of one committed surface, as the
/// application observer reads them; the fields it touches are passed apart
/// so a surface may be borrowed from the scene.
fn scan_application_content(
    application_ready: &mut Option<ApplicationReady>,
    scene: &Scene,
    key: SurfaceKey,
    surface: Option<&Surface>,
) -> Option<[usize; 2]> {
    let observed_client = application_ready.as_ref().is_some_and(|ready| {
        ready.published_client.is_none()
            && ready
                .candidates
                .iter()
                .any(|candidate| candidate.client == key.client)
    });
    if !observed_client {
        return None;
    }
    let Some(surface) = surface else {
        if let Some(ready) = application_ready.as_mut() {
            ready.surface_content.remove(&key);
        }
        return None;
    };
    // A candidate whose buffer the compositor cannot read on the CPU takes
    // the same path as one with no buffer at all, above: the scan says
    // nothing, AND any count stored for an earlier buffer is dropped.
    // Retaining it would leave a stale number describing a buffer that has
    // already been replaced, which `application_stored_surface` reads as
    // current — the opposite of saying nothing.
    let Some(pixels) = surface.linear_bytes() else {
        if let Some(ready) = application_ready.as_mut() {
            ready.surface_content.remove(&key);
        }
        return None;
    };
    let ready = application_ready.as_ref()?;
    let [[red_a, green_a, blue_a], [red_b, green_b, blue_b]] = ready.expected_content_rgbs;
    let root = scene.mapped_subsurface_root(key);
    // Geometry is the buffer's and does not change under the fold, so ask
    // for it once rather than per pixel.
    let scan_width = surface.width();
    let content_pixels = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .take(MAX_APPLICATION_PIXEL_SCAN)
        .fold([0usize; 2], |counts, (index, pixel)| {
            let [mut count_a, mut count_b] = counts;
            let x = if scan_width == 0 {
                0
            } else {
                index % scan_width
            };
            let opaque = pixel
                .get(3)
                .is_some_and(|alpha| surface.pixel_is_opaque(*alpha));
            let color = pixel.get(..3);
            if opaque
                && x.saturating_mul(2) < scan_width
                && color == Some(&[blue_a, green_a, red_a])
            {
                count_a = count_a.saturating_add(1);
            }
            if opaque
                && x.saturating_mul(2) >= scan_width
                && color == Some(&[blue_b, green_b, red_b])
            {
                count_b = count_b.saturating_add(1);
            }
            [count_a, count_b]
        });
    let [content_pixels_a, content_pixels_b] = content_pixels;
    if diagnostic_slot(application_ready) {
        let sample_a = surface_rgb_at(surface, surface.width() / 4, surface.height() / 2);
        let sample_b = surface_rgb_at(
            surface,
            surface.width().saturating_mul(3) / 4,
            surface.height() / 2,
        );
        eprintln!(
            "td-compositor: application observer scanned candidate \
                 client={} surface={} width={} height={} format={} \
                 content-pixels-a={} content-pixels-b={} \
                 sample-a={} sample-b={} root={root:?}",
            key.client,
            key.object,
            surface.width(),
            surface.height(),
            surface.format(),
            content_pixels_a,
            content_pixels_b,
            rgb_diagnostic(sample_a),
            rgb_diagnostic(sample_b),
        );
    }
    Some(content_pixels)
}

/// A surface's landed pixels sampled at the middle, as red, green and blue:
/// the advertised formats are XRGB8888 and ARGB8888, little-endian, so a
/// pixel's bytes are blue, green, red and the fourth.
fn middle_pixel(surface: &Surface) -> Option<[u8; 3]> {
    let (width, height) = (surface.width(), surface.height());
    let at = (height / 2)
        .checked_mul(width)?
        .checked_add(width / 2)?
        .checked_mul(crate::buffer::SHM_BYTES_PER_PIXEL)?;
    let [blue, green, red, _] = *surface.linear_bytes()?.get(at..)?.first_chunk::<4>()?;
    Some([red, green, blue])
}

fn diagnostic_slot(application_ready: &mut Option<ApplicationReady>) -> bool {
    let Some(ready) = application_ready.as_mut() else {
        return false;
    };
    if ready.diagnosed_messages >= MAX_APPLICATION_SCAN_DIAGNOSTICS {
        return false;
    }
    ready.diagnosed_messages = ready.diagnosed_messages.saturating_add(1);
    true
}

impl Runtime {
    fn application_content_committed(
        &mut self,
        key: SurfaceKey,
        measured: Option<[usize; 2]>,
    ) -> Option<(SurfaceKey, [usize; 2])> {
        let content_pixels = measured?;
        if let Some(ready) = self.application_ready.as_mut() {
            ready.surface_content.insert(key, content_pixels);
        }
        self.scene
            .mapped_subsurface_root(key)
            .map(|root| (root, content_pixels))
    }

    fn application_window_mapped(
        &mut self,
        root: SurfaceKey,
        content_surface: SurfaceKey,
        content_pixels: [usize; 2],
    ) -> Result<(), String> {
        let matching = self.application_ready.as_ref().is_some_and(|ready| {
            ready.published_client.is_none()
                && self.scene.is_mapped(root)
                && ready.candidates.contains(&root)
                && content_pixels
                    .iter()
                    .all(|count| *count >= MIN_APPLICATION_CONTENT_PIXELS)
        });
        if !matching {
            return Ok(());
        }
        if self.application_diagnostic_slot() {
            eprintln!(
                "td-compositor: application observer accepted content pixels \
                 client={} root={} content-surface={}",
                root.client, root.object, content_surface.object,
            );
        }
        if let Some(compound) = self.compound_settle.as_mut() {
            compound.application_ready = Some((root, content_surface, content_pixels));
            return Ok(());
        }
        self.publish_application_ready(root, content_surface, content_pixels)
    }

    fn application_evidence_is_current(
        &self,
        root: SurfaceKey,
        content_surface: SurfaceKey,
        content_pixels: [usize; 2],
    ) -> bool {
        self.scene.is_mapped(root)
            && self.scene.is_mapped(content_surface)
            && self.scene.mapped_subsurface_root(content_surface) == Some(root)
            && self.application_ready.as_ref().is_some_and(|ready| {
                ready.published_client.is_none()
                    && ready.candidates.contains(&root)
                    && ready.surface_content.get(&content_surface) == Some(&content_pixels)
            })
    }

    fn application_stored_surface(&mut self, key: SurfaceKey) -> Result<(), String> {
        let Some(root) = self.scene.mapped_subsurface_root(key) else {
            return Ok(());
        };
        let Some(content_pixels) = self
            .application_ready
            .as_ref()
            .filter(|ready| ready.published_client.is_none() && ready.candidates.contains(&root))
            .and_then(|ready| ready.surface_content.get(&key))
            .copied()
        else {
            return Ok(());
        };
        self.application_window_mapped(root, key, content_pixels)
    }

    fn application_stored_surfaces(&mut self, except: Option<SurfaceKey>) -> Result<(), String> {
        let keys = self
            .application_ready
            .as_ref()
            .map(|ready| {
                ready
                    .surface_content
                    .keys()
                    .filter(|key| Some(**key) != except)
                    .copied()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for key in keys {
            self.application_stored_surface(key)?;
        }
        Ok(())
    }

    fn publish_application_ready(
        &mut self,
        key: SurfaceKey,
        content_surface: SurfaceKey,
        content_pixels: [usize; 2],
    ) -> Result<(), String> {
        if !self.application_evidence_is_current(key, content_surface, content_pixels) {
            return Ok(());
        }
        let due = self.current_epoch();
        if self.on_glass < due {
            if let Some(ready) = self.application_ready.as_mut() {
                ready.unpresented = Some((key, content_surface, content_pixels, due));
            }
            return Ok(());
        }
        self.publish_application_ready_on_glass(key, content_surface, content_pixels)
    }

    /// Evidence that waited for its paint, published now that the paint is
    /// on glass. Logged rather than returned: the caller is a paint or a
    /// completion, and an observer that went away does not fail either.
    fn publish_presented_evidence(&mut self) {
        let on_glass = self.on_glass;
        let Some(ready) = self.application_ready.as_mut() else {
            return;
        };
        let evidence = ready.unpresented.filter(|(.., due)| *due <= on_glass);
        if evidence.is_some() {
            ready.unpresented = None;
        }
        let cursor = ready.cursor_due.is_some_and(|due| due <= on_glass);
        if cursor {
            ready.cursor_due = None;
        }
        if let Some((key, content_surface, content_pixels, _)) = evidence {
            if let Err(error) =
                self.publish_application_ready_on_glass(key, content_surface, content_pixels)
            {
                eprintln!("td-compositor: application readiness: {error}");
            }
        }
        // Independent of readiness: a cursor channel that works is not
        // silenced by a readiness channel that does not. Sent, not
        // re-deferred: every change of the drawn cursor raises `cursor_due`
        // to the paint that shows it, so a due at or below the glass means
        // the scene's cursor is the one shown. Re-checking the current epoch
        // would put it off for as long as some paint is always owed.
        if cursor {
            if let Err(error) = self.send_application_cursor() {
                eprintln!("td-compositor: application cursor: {error}");
            }
        }
    }

    /// Judge readiness against what is ON GLASS: `completed()`, not the frame
    /// last composed, which under a flip in flight is not yet shown.
    fn publish_application_ready_on_glass(
        &mut self,
        key: SurfaceKey,
        content_surface: SurfaceKey,
        content_pixels: [usize; 2],
    ) -> Result<(), String> {
        if !self.application_evidence_is_current(key, content_surface, content_pixels) {
            return Ok(());
        }
        let Some(expected_content_rgbs) = self
            .application_ready
            .as_ref()
            .map(|ready| ready.expected_content_rgbs)
        else {
            return Ok(());
        };
        let Some(on_glass) = self.backend.completed() else {
            return Ok(());
        };
        let output_pixels = crate::output::surface_rgb_pixel_counts(
            on_glass,
            &mut self.comparison,
            &self.scene,
            content_surface,
            expected_content_rgbs,
        )?;
        if !output_pixels
            .iter()
            .all(|count| *count >= MIN_APPLICATION_CONTENT_PIXELS)
        {
            if self.application_diagnostic_slot() {
                eprintln!(
                    "td-compositor: application observer output lacks content pixels \
                     client={} surface={} output-pixels-a={} output-pixels-b={}",
                    key.client, content_surface.object, output_pixels[0], output_pixels[1],
                );
            }
            return Ok(());
        }
        let Some(ready) = self.application_ready.as_mut() else {
            return Ok(());
        };
        if ready.published_client.is_some() {
            return Ok(());
        }
        let resources = self
            .client_resources
            .get(&key.client)
            .ok_or_else(|| {
                format!(
                    "application client {} has no resource telemetry registration",
                    key.client
                )
            })?
            .0
            .snapshot();
        let evidence = ApplicationEvidence {
            app_id: ready.expected_app_id.clone(),
            content_rgbs: ready.expected_content_rgbs,
            content_pixels,
            resources,
        };
        ready.connection_live.store(true, Ordering::Release);
        match ready.wake.try_send(evidence) {
            Ok(()) | Err(TrySendError::Full(_)) => {
                ready.published_client = Some(key.client);
            }
            Err(TrySendError::Disconnected(_)) => {
                ready.connection_live.store(false, Ordering::Release);
                return Err("application-window observer stopped before publication".to_string());
            }
        }
        self.publish_application_cursor()
    }

    /// Cursor evidence, once the paint drawing the cursor is on glass.
    fn publish_application_cursor(&mut self) -> Result<(), String> {
        if self
            .application_ready
            .as_ref()
            .is_none_or(|ready| ready.cursor_published)
        {
            return Ok(());
        }
        // On the cursor plane the request shows it, not a paint: published
        // once the plane shows this image, and `sync_cursor_plane` asks again
        // when it does.
        if self.scene.pointer_on_plane() {
            if self.plane_shows_scene_cursor() {
                return self.send_application_cursor();
            }
            return Ok(());
        }
        let due = self.current_epoch();
        if self.on_glass < due {
            if let Some(ready) = self.application_ready.as_mut() {
                ready.cursor_due = Some(ready.cursor_due.map_or(due, |seen| seen.max(due)));
            }
            return Ok(());
        }
        self.send_application_cursor()
    }

    fn send_application_cursor(&mut self) -> Result<(), String> {
        // A paint on glass proves nothing of a pointer the plane owns.
        if self.scene.pointer_on_plane() && !self.plane_shows_scene_cursor() {
            return Ok(());
        }
        let Some((key, width, height)) = self.scene.drawn_cursor_image() else {
            return Ok(());
        };
        let Some(ready) = self.application_ready.as_mut() else {
            return Ok(());
        };
        if ready.published_client != Some(key.client) || ready.cursor_published {
            return Ok(());
        }
        let Some(cursor_wake) = ready.cursor_wake.as_ref() else {
            return Ok(());
        };
        let evidence = ApplicationCursorEvidence {
            app_id: ready.expected_app_id.clone(),
            width,
            height,
        };
        match cursor_wake.try_send(evidence) {
            Ok(()) | Err(TrySendError::Full(_)) => {
                ready.cursor_published = true;
                Ok(())
            }
            Err(TrySendError::Disconnected(_)) => {
                Err("application cursor observer stopped before publication".to_string())
            }
        }
    }

    /// Whether the surface has committed pixels. Asked by the decoration
    /// manager, which owes `unconfigured_buffer` to a client that maps a window
    /// and then asks for decorations: the attached-but-uncommitted half of that
    /// question is the server's own pending state, and this is the other half.
    pub fn is_mapped(&self, key: SurfaceKey) -> bool {
        self.scene.is_mapped(key)
    }

    #[cfg(test)]
    pub fn focused_toplevel(&self) -> Option<SurfaceKey> {
        self.scene.focused()
    }

    /// The xdg_toplevel went. Its wl_surface may not have; neither the title
    /// nor an observed app-id candidate belongs to a future role object.
    pub fn forget_toplevel_state(&mut self, key: SurfaceKey) -> Result<(), String> {
        self.scene.forget_title(key);
        self.forget_close_request(key);
        if let Some(ready) = self.application_ready.as_mut() {
            if ready.candidates.remove(&key) {
                ready
                    .surface_content
                    .retain(|surface, _| surface.client != key.client);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn title(&self, key: SurfaceKey) -> Option<String> {
        self.scene.title(key).map(str::to_string)
    }

    /// Forget a drag whose window has gone. Object ids are recycled per
    /// client, so a stale one does not merely name nothing — it can come to
    /// name a DIFFERENT window, and the release would move one the operator
    /// never picked up.
    fn forget_drag(&mut self, gone: impl Fn(SurfaceKey) -> bool) {
        if self.dragging.as_ref().is_some_and(|drag| gone(drag.key)) {
            self.dragging = None;
        }
    }

    // Both of these return the popups that went down with the surface, for
    // `unmap_popup`'s reason above.
    pub fn remove(&mut self, key: SurfaceKey) -> Result<Vec<SurfaceKey>, String> {
        self.forget_drag(|dragged| dragged == key);
        if let Some(ready) = self.application_ready.as_mut() {
            ready.surface_content.remove(&key);
            if ready.candidates.remove(&key) {
                ready
                    .surface_content
                    .retain(|surface, _| surface.client != key.client);
            }
        }
        let reparented = self.reparent_around_unmap(key);
        self.portal_dialogs.remove(&key);
        self.forget_foreign_surface(key);
        let (mut layout_changed, dropped) = self.scene.remove(key);
        self.retire_cascade(&dropped);
        for (child, parent) in reparented {
            layout_changed |= self.scene.place_toplevel(child, parent);
        }
        self.settle(layout_changed)?;
        Ok(dropped)
    }

    pub fn unmap(&mut self, key: SurfaceKey) -> Result<Vec<SurfaceKey>, String> {
        self.forget_drag(|dragged| dragged == key);
        let reparented = self.reparent_around_unmap(key);
        let (mut layout_changed, dropped) = self.scene.unmap(key);
        self.retire_cascade(&dropped);
        for (child, parent) in reparented {
            layout_changed |= self.scene.place_toplevel(child, parent);
        }
        self.settle(layout_changed)?;
        Ok(dropped)
    }

    pub fn remove_client(&mut self, client: u64) -> Result<(), String> {
        if self
            .clipboard_control
            .as_ref()
            .and_then(|c| c.hold.as_ref())
            .is_some_and(|hold| hold.receiver.client == client || hold.source.client == client)
        {
            self.invalidate_clipboard_hold();
        }
        self.forget_drag(|dragged| dragged.client == client);
        self.unregister_client_resources(client);
        if let Some(ready) = self.application_ready.as_mut() {
            if ready.published_client == Some(client) {
                ready.connection_live.store(false, Ordering::Release);
            }
            ready.candidates.retain(|key| key.client != client);
            ready.surface_content.retain(|key, _| key.client != client);
        }
        self.portal_dialogs.retain(|key, _| key.client != client);
        let reparented = self.reparent_around_client(client);
        self.forget_foreign_client(client);
        let mut layout_changed = self.scene.remove_client(client);
        for (child, parent) in reparented {
            layout_changed |= self.scene.place_toplevel(child, parent);
        }
        self.settle(layout_changed)
    }

    pub(crate) fn enable_attention(&mut self, enabled: bool) {
        self.attention_enabled = enabled;
        self.scene.list_lock_binding(enabled);
    }

    pub(crate) fn attention_enabled(&self) -> bool {
        self.attention_enabled
    }

    /// Only the physical-input owner may present an authenticated root request.
    #[cfg(test)]
    pub(crate) fn present_attention_request(
        &mut self,
        origin: &crate::input::EvdevOrigin,
        request: crate::authority::consent::Request,
    ) -> Result<PresentedRequest, String> {
        self.present_attention_request_with_time(origin, request, None)
    }

    /// The whole presentation for a test that holds the runtime itself: it
    /// cannot release a lock to wait, so the prompt's paint must already be
    /// on glass when the paint returns, which only a backend that answers
    /// `Presented` can arrange.
    #[cfg(test)]
    pub(crate) fn present_attention_request_with_time(
        &mut self,
        origin: &crate::input::EvdevOrigin,
        request: crate::authority::consent::Request,
        remaining: Option<u64>,
    ) -> Result<PresentedRequest, String> {
        let presentation = self.begin_attention_presentation(origin, request, remaining)?;
        if let Err(error) = presentation.wait(Instant::now()) {
            self.abandon_attention_presentation(presentation.request());
            return Err(error);
        }
        self.finish_attention_presentation(presentation)
    }

    /// Prepare a trusted prompt and hand it to the output.
    ///
    /// This is half of presenting one. The other half is waiting, outside
    /// the runtime lock, for the prompt's paint to reach the screen, and
    /// `finish_attention_presentation` is the only thing that turns the two
    /// into a receipt. The paint to wait for is named BEFORE the repaint: it
    /// is the first successful paint from here, whether that is this one or,
    /// with a flip already in flight, the owed one that flip's completion
    /// takes.
    pub(crate) fn begin_attention_presentation(
        &mut self,
        _origin: &crate::input::EvdevOrigin,
        request: crate::authority::consent::Request,
        remaining: Option<u64>,
    ) -> Result<AttentionPresentation, String> {
        if !self.attention_enabled || self.compound_settle.is_some() {
            return Err("trusted prompt cannot be presented in this runtime state".into());
        }
        let epoch = self.paints.checked_add(1).ok_or("paint epochs exhausted")?;
        let size = self.backend.dimensions();
        self.scene.prepare_attention_request_with_time(
            &self.admission,
            request,
            size.width,
            size.height,
            self.backend.target_stride(),
            remaining,
        )?;
        self.owed_damage = Damage::Whole;
        if let Err(error) = self.repaint() {
            self.scene.discard_attention_request();
            self.owed_damage = Damage::Whole;
            self.defer_repaint();
            return Err(error);
        }
        let request = self
            .scene
            .attention_request()
            .ok_or("trusted prompt was cancelled")?
            .clone();
        Ok(AttentionPresentation {
            request,
            epoch,
            clock: Arc::clone(&self.presented),
        })
    }

    /// The receipt, once `presentation` has been waited for. The prompt must
    /// STILL be the request on screen: the runtime lock was released for the
    /// wait, and a prompt withdrawn meanwhile was not presented, however
    /// briefly it was painted. The completion time is read here, after the
    /// paint is known to be on glass, so input stamped before it cannot be
    /// taken as a response to the prompt.
    pub(crate) fn finish_attention_presentation(
        &mut self,
        presentation: AttentionPresentation,
    ) -> Result<PresentedRequest, String> {
        if self.on_glass < presentation.epoch {
            return Err("trusted prompt has not reached the screen".into());
        }
        if !self.attention_request_visible(&presentation.request) {
            return Err("trusted prompt was withdrawn before it was presented".into());
        }
        let completed = presentation_completed()?;
        Ok(PresentedRequest {
            request: presentation.request,
            completed,
        })
    }

    /// When the PIN field `presentation` showed beneath `step`, once waited
    /// for, completed: read as a prompt's is, after its paint is known to
    /// be on glass, and only while that field is STILL on the screen.
    pub(crate) fn finish_field_presentation(
        &self,
        presentation: &NoticePresentation,
        step: &crate::authority::consent::Request,
    ) -> Result<u128, String> {
        if self.on_glass < presentation.epoch {
            return Err("the PIN field has not reached the screen".into());
        }
        if !self.attention_enabled
            || !self.scene.attention_visible()
            || self.scene.attention_draining()
            || self.scene.attention_request() != Some(step)
            || !matches!(
                self.scene.attention_field(),
                Some(crate::attention::Field::Pin(_))
            )
        {
            return Err("the PIN field was withdrawn before it was presented".into());
        }
        presentation_completed()
    }

    /// Withdraw a prompt whose paint did not reach the screen in time, or
    /// whose attempt ended while it waited: nothing on glass may be taken
    /// for it. Repainted now, since fbdev has no watchdog to take a deferred
    /// paint; with a flip in flight the paint is owed as any other. A
    /// prompt that is no longer the one on screen is left alone.
    pub(crate) fn abandon_attention_presentation(
        &mut self,
        request: &crate::authority::consent::Request,
    ) {
        if self.scene.attention_request() == Some(request) {
            self.scene.discard_attention_request();
            self.owed_damage = Damage::Whole;
            if let Err(error) = self.repaint() {
                eprintln!("td-compositor: withdrawn prompt: {error}");
            }
        }
    }

    pub(crate) fn attention_request_visible(
        &self,
        request: &crate::authority::consent::Request,
    ) -> bool {
        self.attention_enabled
            && self.scene.attention_visible()
            && !self.scene.attention_draining()
            && self.scene.attention_field().is_none()
            && self.scene.attention_request() == Some(request)
    }

    #[cfg(test)]
    pub(crate) fn attention_shown(&self) -> Option<crate::attention::Notice> {
        self.scene.attention_shown()
    }

    #[cfg(test)]
    pub(crate) fn attention_field_shown(&self) -> Option<crate::attention::Field> {
        self.scene
            .attention_visible()
            .then(|| self.scene.attention_field())
            .flatten()
    }

    /// Show the PIN field, or the touch request that follows it, beneath
    /// `step`, the presented PIN step root asked a PIN for, which stays the
    /// retained prompt its successor follows. Only a count reaches the
    /// field's screen. Answered with the paint that shows it, as a notice
    /// is, so that keys wait for it to be on glass; a paint that fails
    /// takes the field off the screen again.
    pub(crate) fn show_attention_field(
        &mut self,
        _origin: &crate::input::EvdevOrigin,
        step: &crate::authority::consent::Request,
        field: crate::attention::Field,
    ) -> Result<NoticePresentation, String> {
        if !self.attention_enabled
            || !self.scene.attention_visible()
            || self.scene.attention_draining()
            || self.scene.attention_request() != Some(step)
        {
            return Err("the PIN field needs its presented step on the attention screen".into());
        }
        let epoch = self.paints.checked_add(1).ok_or("paint epochs exhausted")?;
        self.paint_attention_field(field)?;
        Ok(self.presented.notice(epoch))
    }

    fn paint_attention_field(&mut self, field: crate::attention::Field) -> Result<(), String> {
        self.scene.set_attention_field(field)?;
        self.owed_damage = Damage::Whole;
        let painted = self.repaint();
        if painted.is_err() {
            self.scene.clear_attention_field();
        }
        painted
    }

    /// The open PIN field's masks after a key.
    pub(crate) fn update_attention_field(
        &mut self,
        _origin: &crate::input::EvdevOrigin,
        field: crate::attention::Field,
    ) -> Result<(), String> {
        if !self.attention_enabled
            || !self.scene.attention_visible()
            || self.scene.attention_draining()
            || !matches!(
                self.scene.attention_field(),
                Some(crate::attention::Field::Pin(_))
            )
        {
            return Err("no PIN field is open on the attention screen".into());
        }
        self.paint_attention_field(field)
    }

    /// The attention menu just opened, as the first paint that shows it:
    /// its `U` counts only once that paint is on glass.
    pub(crate) fn attention_menu_shown(
        &mut self,
        _origin: &crate::input::EvdevOrigin,
    ) -> NoticePresentation {
        self.presented.notice(self.current_epoch())
    }

    /// Show `notice` on the attention screen. With a flip in flight the
    /// paint is owed, so the screen is on glass only at the epoch named
    /// here, before the repaint, as a prompt's is.
    pub(crate) fn attention_notice(
        &mut self,
        _origin: &crate::input::EvdevOrigin,
        notice: crate::attention::Notice,
    ) -> Result<NoticePresentation, String> {
        if !self.attention_enabled
            || !self.scene.attention_visible()
            || self.scene.attention_draining()
        {
            return Err("secret notice requires active physical attention".into());
        }
        let epoch = self.paints.checked_add(1).ok_or("paint epochs exhausted")?;
        self.scene.set_attention_notice(notice);
        self.owed_damage = Damage::Whole;
        self.repaint()?;
        Ok(self.presented.notice(epoch))
    }

    /// Whether the lock surface is up (td-login/TOKEN-LOGIN.md, "Session
    /// lock"): no client is rendered, focused or given input, and the
    /// chord opens a login unlock instead of the menu.
    pub(crate) fn session_locked(&self) -> bool {
        self.scene.locked()
    }

    /// `resume-state`'s answer: the suspends this generation has seen and
    /// the client frames submitted while the last one's lock was owed,
    /// which item 7 says is none.
    pub(crate) fn resume_state(&mut self) -> (u64, u64) {
        let seen = self.resume.as_ref().map(|resume| resume.seen());
        self.resume_frames.state(seen)
    }

    /// The generation's first paint (td-login/TOKEN-LOGIN.md, "Session
    /// lock"): in the paired profile, on the lock surface where root's
    /// `1a` answer at connect, `connected`, is enrolled or unavailable, so
    /// that every generation starts locked on that rule and no client
    /// pixel of this generation precedes the lock. The handle's latest
    /// answer gives the rows but never the decision, so an unreadable
    /// state at connect starts locked whatever a poll reads since. The
    /// handle is read here, under the runtime's guard, so an answer stored
    /// after this read reaches `follow_login` after this paint, never
    /// before it. It comes before any input reader, overlay or client, so
    /// the lock withdraws nothing. One of two production locks, beside the
    /// live `lock_session` for `Super+l`, `L`, a lid close and a resume.
    /// The one exception is a connect-time answer whose admission byte is
    /// `01` (td-install/ENCRYPTION.md, "Verified account handoff"): that
    /// generation's first paint is the session.
    pub(crate) fn first_paint(
        &mut self,
        connected: Option<&crate::authority::Answer>,
        login: Option<&crate::authority::Login>,
    ) -> Result<(), String> {
        if self.paints != 0 {
            return Err("the generation's first paint was already made".into());
        }
        let latest = login.and_then(crate::authority::Login::current);
        if let Some(rows) = latest.as_ref().or(connected) {
            self.scene
                .set_lock_rows(crate::attention::lock_rows(Some(rows)));
            self.scene.set_revocation(rows.revocation().notice());
        }
        let locks = connected.is_some_and(|answer| answer.locks() && !answer.admitted());
        if self.attention_enabled && locks {
            self.scene.lock();
            self.desktop.lock_epoch = self.paints.saturating_add(1);
        }
        self.repaint()
    }

    /// Root's latest `1a` answer: the lock surface's rows and the
    /// attention screen's revocation notice follow it, and whichever is on
    /// glass is repainted. An answer never locks or unlocks.
    pub(crate) fn follow_login(&mut self, login: &crate::authority::Answer) -> Result<(), String> {
        let changed = self
            .scene
            .set_lock_rows(crate::attention::lock_rows(Some(login)));
        let revocation = self.scene.set_revocation(login.revocation().notice());
        // A presented prompt is never repainted for it: the notice shows
        // on the screen's own rows, not over a consent's.
        let shown = if self.scene.attention_visible() {
            revocation && self.scene.attention_request().is_none()
        } else {
            changed && self.scene.locked()
        };
        if shown {
            self.owed_damage = Damage::Whole;
            return self.repaint();
        }
        Ok(())
    }

    /// The lock surface's live entry, reached only through the evdev
    /// adapter's `lock_session` (`Super+l`, the attention menu's `L`, and
    /// through `lock_for_suspend` a lid close and a resume).
    /// An open attention lifetime must already be draining, as after
    /// Escape: the lock lies beneath it, and closing it shows the lock
    /// surface. Like opening attention it closes the overlays, withdraws
    /// focus and grabs, and paints the whole output, answering with that
    /// paint.
    pub(crate) fn lock_session(
        &mut self,
        _origin: &crate::input::EvdevOrigin,
    ) -> Result<NoticePresentation, String> {
        if !self.attention_enabled
            || (self.scene.attention_visible() && !self.scene.attention_draining())
        {
            return Err("the lock surface needs the paired profile, attention ended".into());
        }
        // Locked before anything that can fail, and every withdrawal is
        // tried whatever failed before it: an error leaves the session
        // locked with no client focused, never the desktop.
        self.scene.lock();
        self.desktop.lock_epoch = self.paints.saturating_add(1);
        let released = self.release_desktop_input();
        self.clear_desktop_seat();
        self.owed_damage = Damage::Whole;
        self.cancel_drag_under_overlay();
        let epoch = self.paints.checked_add(1).ok_or("paint epochs exhausted");
        let suspended = match self.keyboard.suspend() {
            Ok(events) => self.publish_keyboard(events),
            Err(error) => Err(error),
        };
        let focused = self.refresh_focus();
        let painted = self.repaint();
        released?;
        suspended?;
        focused?;
        painted?;
        Ok(self.presented.notice(epoch?))
    }

    /// A lock frame, after attention has closed, for the suspend initiator.
    /// A draining attention frame is not a lock-surface receipt.
    pub(crate) fn suspend_presentation(&mut self) -> Result<Option<NoticePresentation>, String> {
        if !self.attention_enabled || !self.scene.locked() {
            return Err("suspend requires a locked session".into());
        }
        if self.scene.attention_visible() {
            return Ok(None);
        }
        let epoch = self.paints.checked_add(1).ok_or("paint epochs exhausted")?;
        self.owed_damage = Damage::Whole;
        self.repaint()?;
        Ok(Some(self.presented.notice(epoch)))
    }

    /// Leaves the lock surface, once root reported a login unlock's success
    /// for the attention lifetime the person opened on it; closing that
    /// lifetime then restores the ordinary screen, focus and input.
    pub(crate) fn unlock_session(
        &mut self,
        _origin: &crate::input::EvdevOrigin,
    ) -> Result<(), String> {
        if !self.attention_enabled || !self.scene.attention_visible() {
            return Err("only an open attention lifetime leaves the lock surface".into());
        }
        self.scene.unlock();
        Ok(())
    }

    pub(crate) fn drain_attention(
        &mut self,
        _origin: &crate::input::EvdevOrigin,
    ) -> Result<(), String> {
        if !self.attention_enabled || !self.scene.attention_visible() {
            return Err("secure attention is not active".to_string());
        }
        self.scene.drain_attention();
        self.owed_damage = Damage::Whole;
        self.repaint()
    }

    pub(crate) fn attention(
        &mut self,
        _origin: &crate::input::EvdevOrigin,
        visible: bool,
    ) -> Result<u128, String> {
        if !self.attention_enabled {
            return Err("secure attention requires the paired compositor profile".to_string());
        }
        let was_draining = self.scene.attention_draining();
        if visible && self.desktop.attached {
            self.release_desktop_input()?;
            self.clear_desktop_seat();
        }
        self.scene.set_attention(visible);
        self.owed_damage = Damage::Whole;
        self.cancel_drag_under_overlay();
        let result = (|| {
            let events = self.keyboard.suspend()?;
            self.publish_keyboard(events)?;
            if visible {
                self.refresh_focus()?;
                self.repaint()?;
                Ok(0)
            } else {
                self.repaint()?;
                self.refresh_focus()?;
                self.application_stored_surfaces(None)?;
                crate::sys::monotonic_time()
            }
        })();
        match result {
            Ok(cutoff) => {
                if !visible {
                    self.scene.finish_attention_close();
                }
                Ok(cutoff)
            }
            Err(mut error) => {
                self.scene.set_attention(true);
                if was_draining {
                    self.scene.drain_attention();
                }
                self.owed_damage = Damage::Whole;
                let keyboard = self
                    .keyboard
                    .suspend()
                    .and_then(|events| self.publish_keyboard(events));
                for recovery in [keyboard, self.refresh_focus(), self.repaint()] {
                    if let Err(failure) = recovery {
                        error.push_str("; trusted-screen recovery: ");
                        error.push_str(&failure);
                    }
                }
                Err(error)
            }
        }
    }

    pub(crate) fn initialize_backlight(&mut self) {
        match td_backlight::discover() {
            Ok(Some(panel)) => {
                match panel.ensure_visible() {
                    Ok(percent) => {
                        let _ = writeln!(
                            std::io::stderr(),
                            "td-compositor: backlight {} initialized to {percent}% after modeset",
                            panel.directory().display()
                        );
                    }
                    Err(error) => {
                        let _ = writeln!(
                            std::io::stderr(),
                            "td-compositor: panel brightness initialization failed: {error}"
                        );
                    }
                }
                self.backlight = Some(panel);
            }
            Ok(None) => {}
            Err(error) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "td-compositor: backlight discovery failed: {error}"
                );
            }
        }
    }

    pub(crate) fn brightness(&mut self, brighter: bool) -> Result<(), String> {
        let message = match &self.backlight {
            Some(panel) => match panel.adjust(brighter) {
                Ok(percent) => format!("BRIGHTNESS {percent}%"),
                Err(error) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "td-compositor: brightness key failed: {error}"
                    );
                    "BRIGHTNESS UNAVAILABLE".into()
                }
            },
            None => "NO PANEL BACKLIGHT".into(),
        };
        self.notice(message);
        self.repaint()
    }

    /// A client's `xdg_toplevel.set_fullscreen` or `unset_fullscreen`.
    /// Nothing changes behind an overlay, on the attention or lock screen,
    /// or while a resume withholds input, and the layout itself refuses a
    /// window that is not the one in use. A refused request is not an error:
    /// the protocol lets a compositor decline. Answers whether the request
    /// was honoured; an honoured one republishes the layout, which is its
    /// configure, and the caller answers a declined one.
    pub fn client_fullscreen(&mut self, key: SurfaceKey, wanted: bool) -> Result<bool, String> {
        if self.scene.modal() || self.resume_withholds() {
            return Ok(false);
        }
        if !self.scene.set_client_fullscreen(key, wanted) {
            return Ok(false);
        }
        self.owed_damage = Damage::Whole;
        self.settle(true)?;
        Ok(true)
    }

    pub fn command(&mut self, command: Command) -> Result<(), String> {
        self.scene.command(command);
        // A tiling command is what a user reaches for when the screen looks
        // wrong, so make it the immediate repair for pixels the compositor did
        // not write and its shadow copy therefore cannot see. Said as damage
        // the caller knows about rather than by reaching into one backend's
        // shadow copy: a KMS backend has no shadow copy and the same request
        // still means the same thing to it.
        self.owed_damage = Damage::Whole;
        self.settle(true)
    }

    /// `Super+q`: ask the window the keyboard would reach to close, by the
    /// one event the protocol has for it. A polite request only — a client
    /// that ignores it keeps its window, and no process is signalled. The
    /// window is the portal's modal dialog while one is up, and otherwise
    /// the focused tile's topmost mapped child dialog or the tile itself,
    /// which is the visible tab of a tabbed or stacked group and the
    /// fullscreen window; a grabbing menu is not a window and does not move
    /// it. Nothing is asked behind an overlay, on the attention screen or
    /// the lock surface, or while a resume withholds input. Answers whether
    /// a request was queued for the client's configure worker.
    pub fn close_focused(&mut self) -> bool {
        if self.scene.modal() || self.resume_withholds() {
            return false;
        }
        let Some(key) = self
            .scene
            .portal_modal()
            .or_else(|| self.scene.focused().map(|key| self.topmost_parented(key)))
        else {
            return false;
        };
        self.close_requests
            .entry(key.client)
            .or_default()
            .insert(key.object);
        self.wake_layout(key.client);
        true
    }

    /// Whether `Super+q` queued a close for this client, which its
    /// configure worker asks before taking the runtime lock again.
    pub fn close_requested(&self, client: u64) -> bool {
        self.close_requests.contains_key(&client)
    }

    /// The wl_surfaces whose toplevel `Super+q` asked to close, taken by
    /// the client's configure worker, its registrations held, to send once
    /// this lock is released.
    pub fn take_close_requests(&mut self, client: u64) -> Vec<u32> {
        self.close_requests
            .remove(&client)
            .map(|surfaces| surfaces.into_iter().collect())
            .unwrap_or_default()
    }

    /// A close still queued for a toplevel that went is not the next one's.
    fn forget_close_request(&mut self, key: SurfaceKey) {
        if let Some(surfaces) = self.close_requests.get_mut(&key.client) {
            surfaces.remove(&key.object);
            if surfaces.is_empty() {
                self.close_requests.remove(&key.client);
            }
        }
    }

    pub fn launcher(&mut self, action: LauncherAction) -> Result<Option<LaunchRequest>, String> {
        if action == LauncherAction::Open {
            if let Some((installed, _)) = &self.installed {
                installed.ask();
            }
        }
        let checkpoint = self.scene.launcher_checkpoint();
        let request = self.scene.launcher(action);
        // Published BEFORE the paint that can fail. The arrangement a drag
        // was put back to is the clients' business and nothing below owes it
        // to them; the rollback restores only the overlay, which no tiling
        // geometry reads, so it cannot invalidate this.
        self.cancel_drag_under_overlay();
        if let Err(error) = self.repaint() {
            self.scene.restore_launcher(checkpoint);
            return Err(error);
        }
        if let Err(error) = self.refresh_focus() {
            self.scene.restore_launcher(checkpoint);
            if let Err(restore_error) = self.repaint() {
                return Err(format!(
                    "{error}; restore launcher after focus failure: {restore_error}"
                ));
            }
            return Err(error);
        }
        if request == Some(LaunchRequest::Sandbox) {
            if let Some(listing) = self.scene.sandbox_listing() {
                if let Some((installed, _)) = &self.installed {
                    installed.ask_sandboxes(listing);
                } else {
                    let _ = listing.set(None);
                }
            }
            return Ok(None);
        }
        Ok(request)
    }

    /// The card found no window for `name`: ask for its start with `send`
    /// and show the launch on the bar until its window maps or the start
    /// fails. A launch of it already under way is not asked again; a
    /// launch of another application takes the bar's cell.
    pub(crate) fn launch_application(
        &mut self,
        name: &str,
        send: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let row = self
            .launcher_row(name)
            .cloned()
            .ok_or_else(|| format!("{name} has no launcher entry"))?;
        self.refresh_launch();
        if self
            .launch
            .as_ref()
            .is_some_and(|(launched, launch)| launched.name == name && launch.blocks_start())
        {
            return Ok(());
        }
        let base = self
            .application_outcome
            .as_ref()
            .map_or(0, |outcome| outcome.outcome().sent);
        let sent = send();
        if let Err(error) = &sent {
            eprintln!("td-compositor: {name} has no mapped window: {error}");
        }
        let label = row.display.to_uppercase();
        self.launch = Some((
            row,
            crate::launcher::PendingLaunch::begin(&label, base, sent.is_ok(), Instant::now()),
        ));
        // A replaced launch's watch ends too; only a sent request is
        // followed.
        if let Some(outcome) = &self.application_outcome {
            outcome.watch(sent.is_ok());
        }
        if self.refresh_launch() {
            self.repaint()?;
        }
        Ok(())
    }

    /// The launcher table's row for `name`.
    pub(crate) fn launcher_row(&self, name: &str) -> Option<&crate::launcher_table::Row> {
        self.launcher_rows.iter().find(|row| row.name == name)
    }

    /// The table application a card request names, by its position.
    pub(crate) fn launcher_application(&self, index: usize) -> Option<String> {
        self.scene.launcher_application(index).map(str::to_string)
    }

    /// Whether a mapped window has the pending launch's app id.
    fn launch_mapped(&self) -> bool {
        self.launch
            .as_ref()
            .is_some_and(|(row, _)| self.scene.mapped_with_app_id(&row.app_id).is_some())
    }

    /// Brings the pending launch's bar text up to date, ending it once its
    /// window maps or it is over; whether the bar's text changed.
    fn refresh_launch(&mut self) -> bool {
        if self.launch.is_none() {
            return false;
        }
        let mapped = self.launch_mapped();
        let outcome = self
            .application_outcome
            .as_ref()
            .map(crate::authority::Application::outcome)
            .unwrap_or_default();
        let text = match self.launch.as_mut() {
            Some((_, launch)) if !mapped => launch.text(outcome, Instant::now()),
            _ => None,
        };
        if text.is_none() {
            self.launch = None;
            if let Some(outcome) = &self.application_outcome {
                outcome.watch(false);
            }
        }
        // The bar changed, which no clip names.
        let changed = self.scene.set_launch(text);
        if changed {
            self.owed_clip = None;
        }
        changed
    }

    /// What starts a handler picked on the open-with card.
    pub(crate) fn set_application_starter(&mut self, starter: crate::authority::Launcher) {
        self.starter = Some(starter);
    }

    /// The portal asks the person to choose a handler (DESIGN.md, "Open
    /// with"). Refused, and answered so at once, while another request
    /// lives, before the gap after the last card has passed, behind any
    /// other overlay or private screen, without the authority that starts
    /// a handler, or when none of the names is one of the compositor's
    /// own handlers.
    pub(crate) fn choose_handler(&mut self, request: ChoiceRequest) -> Result<(), String> {
        let now = Instant::now();
        if self.choice.is_some()
            || !self.choice_gap_passed(now)
            || self.scene.modal()
            || self.starter.is_none()
            || request.handlers.is_empty()
        {
            self.queue_choice_answer(request.identity, ChoiceAnswer::Refused);
            return Ok(());
        }
        self.choice = Some(ChoiceStage::Asking(request, now));
        self.advance_choice(now)
    }

    /// Whether the gap after the last card has passed: two seconds after
    /// a pick, doubling with each card in a row closed without one, to
    /// the card's own life.
    fn choice_gap_passed(&self, now: Instant) -> bool {
        let Some((closed, unpicked)) = self.choice_closed else {
            return true;
        };
        let gap = crate::open_with::GAP
            .saturating_mul(1u32 << unpicked.min(5))
            .min(crate::open_with::LIFE);
        now.saturating_duration_since(closed) >= gap
    }

    fn record_choice_closed(&mut self, picked: bool, now: Instant) {
        let unpicked = match self.choice_closed {
            Some((_, unpicked)) if !picked => unpicked.saturating_add(1),
            _ if picked => 0,
            _ => 1,
        };
        self.choice_closed = Some((now, unpicked));
    }

    fn queue_choice_answer(&mut self, identity: PortalChoiceIdentity, answer: ChoiceAnswer) {
        let Some(sender) = self.keyboard_subscribers.get(&identity.client).cloned() else {
            return;
        };
        if sender.try_send(KeyboardDelivery::PortalChoice(identity, answer))
            == KeyboardQueueResult::Closed
        {
            self.keyboard_subscribers.remove(&identity.client);
        }
    }

    /// Moves the live request on: shows its card once root's installed set
    /// is known, ends a card another overlay took down or that outlived
    /// its life, and answers a start once root has. The bar's one-second
    /// tick calls it, as each request does.
    fn advance_choice(&mut self, now: Instant) -> Result<(), String> {
        match self.choice.take() {
            None => Ok(()),
            Some(ChoiceStage::Asking(request, since)) => self.ask_choice(request, since, now),
            Some(ChoiceStage::Shown(identity)) => {
                let Some(shown) = self.scene.open_with_shown() else {
                    self.record_choice_closed(false, now);
                    self.queue_choice_answer(identity, ChoiceAnswer::Cancelled);
                    return Ok(());
                };
                if now.saturating_duration_since(shown) < crate::open_with::LIFE {
                    self.choice = Some(ChoiceStage::Shown(identity));
                    return Ok(());
                }
                self.end_card(identity, ChoiceAnswer::Cancelled, now)
            }
            Some(ChoiceStage::Starting {
                identity,
                name,
                base,
                since,
            }) => {
                // Root's answer is the handler's only when the last start
                // it answered was this one: another application's start
                // answered in between moves the count, not this request.
                let outcome = self
                    .application_outcome
                    .as_ref()
                    .map(crate::authority::Application::outcome)
                    .unwrap_or_default();
                let mine = self
                    .application_outcome
                    .as_ref()
                    .and_then(|application| application.outcome_of(name))
                    .filter(|_| outcome.sent != base);
                if let Some(answered) = mine {
                    let answer = if answered.refused {
                        ChoiceAnswer::Refused
                    } else {
                        ChoiceAnswer::Chosen(name)
                    };
                    self.queue_choice_answer(identity, answer);
                } else if now.saturating_duration_since(since) >= CHOICE_STARTING {
                    self.queue_choice_answer(identity, ChoiceAnswer::Refused);
                } else {
                    self.choice = Some(ChoiceStage::Starting {
                        identity,
                        name,
                        base: outcome.sent,
                        since,
                    });
                }
                Ok(())
            }
        }
    }

    /// The card's rows are the request's handlers that have a launcher row
    /// and that root says are installed; until root has said, the request
    /// waits, and a request with none, or still unanswered after
    /// `CHOICE_ASKING`, is refused.
    fn ask_choice(
        &mut self,
        request: ChoiceRequest,
        since: Instant,
        now: Instant,
    ) -> Result<(), String> {
        let listed = request
            .handlers
            .filter(|name| self.launcher_row(name).is_some());
        let unknown = !listed
            .filter(|name| self.application_installed(name).is_none())
            .is_empty();
        if unknown && now.saturating_duration_since(since) < CHOICE_ASKING {
            self.choice = Some(ChoiceStage::Asking(request, since));
            return Ok(());
        }
        let rows = listed.filter(|name| self.application_installed(name) == Some(Some(true)));
        if rows.is_empty() || self.scene.modal() {
            self.queue_choice_answer(request.identity, ChoiceAnswer::Refused);
            return Ok(());
        }
        let card = crate::open_with::Card::new(request.file, request.caller, rows, now);
        if !self.scene.open_open_with(card) {
            self.queue_choice_answer(request.identity, ChoiceAnswer::Refused);
            return Ok(());
        }
        self.choice = Some(ChoiceStage::Shown(request.identity));
        self.cancel_drag_under_overlay();
        self.repaint()?;
        self.refresh_focus()
    }

    /// Takes the card down and answers its request.
    fn end_card(
        &mut self,
        identity: PortalChoiceIdentity,
        answer: ChoiceAnswer,
        now: Instant,
    ) -> Result<(), String> {
        self.scene.close_open_with();
        self.record_choice_closed(false, now);
        self.queue_choice_answer(identity, answer);
        self.repaint()?;
        self.refresh_focus()
    }

    /// The card's answer to a key or a press: a pick starts that handler as
    /// a launcher card's press does, with `0d` whether or not a window
    /// claiming it is mapped, since a window's app id proves nothing.
    fn answer_card(&mut self, answer: crate::open_with::Answer) -> Result<(), String> {
        let now = Instant::now();
        let Some(ChoiceStage::Shown(identity)) = self.choice.take() else {
            return Ok(());
        };
        let crate::open_with::Answer::Pick(index) = answer else {
            return self.end_card(identity, ChoiceAnswer::Cancelled, now);
        };
        let Some(name) = self.scene.open_with_row(index) else {
            self.choice = Some(ChoiceStage::Shown(identity));
            return Ok(());
        };
        self.scene.close_open_with();
        self.record_choice_closed(true, now);
        // Lent out for the start rather than cloned, and put back after.
        let Some(starter) = self.starter.take() else {
            self.queue_choice_answer(identity, ChoiceAnswer::Refused);
            self.repaint()?;
            return self.refresh_focus();
        };
        let base = self
            .application_outcome
            .as_ref()
            .map_or(0, |outcome| outcome.outcome().sent);
        let mut sent = None;
        let launched = self.launch_application(name, || {
            let request = crate::authority::Supervised::Handler(name);
            let result = starter.supervise(request);
            sent = Some(result.is_ok());
            result
        });
        self.starter = Some(starter);
        match (launched, sent) {
            (_, Some(false)) | (Err(_), None) => {
                self.queue_choice_answer(identity, ChoiceAnswer::Refused);
            }
            // A start of it already under way, which this one joins: its
            // answer is awaited from that start's count, as root's is.
            (Ok(()), None) => {
                let joined = self
                    .launch
                    .as_ref()
                    .map_or(base, |(_, launch)| launch.base());
                self.choice = Some(ChoiceStage::Starting {
                    identity,
                    name,
                    base: joined,
                    since: now,
                });
            }
            (_, Some(true)) => {
                self.choice = Some(ChoiceStage::Starting {
                    identity,
                    name,
                    base,
                    since: now,
                });
            }
        }
        self.repaint()?;
        self.refresh_focus()
    }

    /// The portal withdrew its request, by destroying its choice object or
    /// with its connection: a card it showed comes down unanswered, and a
    /// start already sent goes on.
    pub(crate) fn withdraw_choice(
        &mut self,
        matches: impl Fn(PortalChoiceIdentity) -> bool,
    ) -> Result<(), String> {
        let Some(stage) = self.choice.take() else {
            return Ok(());
        };
        if !matches(stage.identity()) {
            self.choice = Some(stage);
            return Ok(());
        }
        // A shown card counts toward the gap however it went: withdrawn
        // here, or taken down by another overlay before the tick saw it.
        if matches!(stage, ChoiceStage::Shown(_)) {
            self.record_choice_closed(false, Instant::now());
            if self.scene.close_open_with() {
                self.repaint()?;
                return self.refresh_focus();
            }
        }
        Ok(())
    }

    /// Activate a mapped toplevel of the table application `name`, by the
    /// app id its row gives. The compositor never owns the application
    /// process; a missing surface is reported to the caller rather than
    /// replaced by another launch.
    pub fn activate_application(&mut self, name: &str) -> Result<bool, String> {
        let key = self
            .launcher_row(name)
            .and_then(|row| self.scene.mapped_with_app_id(&row.app_id));
        let Some(key) = key else {
            return Ok(false);
        };
        let key = self.topmost_parented(key);
        let Some(changed) = self.scene.activate_key(key) else {
            return Ok(false);
        };
        if changed {
            self.settle(true)?;
        }
        Ok(true)
    }

    /// An overlay going up drops whatever a title band was holding. Cleared
    /// HERE rather than only on the next pointer frame, because an overlay is
    /// opened from the keyboard: press a band, raise the sheet and dismiss it
    /// without moving the mouse, and no modal pointer frame ever happens — so
    /// the release would perform a drop the operator could not see themselves
    /// aiming at.
    ///
    /// Folded into the paint the overlay already owes rather than settling on
    /// its own, and answers nothing: a block is pixels over the arrangement,
    /// so taking one down owes that paint and no round of configures. Ordered
    /// BEFORE the paint that can fail, or a failure would strand the block
    /// with no drag left to commit or clear it.
    fn cancel_drag_under_overlay(&mut self) {
        if !self.scene.modal() {
            return;
        }
        self.dragging = None;
        self.scene.clear_hint();
    }

    /// End the drag and take its block down. A repaint and no more: the
    /// arrangement never moved while the block was up, so there is nothing
    /// the clients were told that has to be taken back.
    fn cancel_drag(&mut self) -> Result<(), String> {
        self.dragging = None;
        if self.scene.clear_hint() {
            self.settle(false)?;
        }
        Ok(())
    }

    /// A status line with no audio field, as the tests set one.
    #[cfg(test)]
    pub fn set_status(&mut self, status: String) -> Result<(), String> {
        self.set_bar_status(crate::bar::Status {
            text: status,
            audio: None,
        })
    }

    /// Take a new status line, with where its audio field is, which the
    /// press and the wheel over it ask of. Repaints only when the line
    /// changed, so a sampler that ticks faster than the line does costs
    /// nothing — and the clock's seconds are what make it change at all.
    ///
    /// The sampler's tick is also what ends a screenshot notice, so the
    /// line takes the bar back within a second of the notice's time.
    pub fn set_bar_status(&mut self, status: crate::bar::Status) -> Result<(), String> {
        let expired = self
            .notice_until
            .is_some_and(|until| Instant::now() >= until);
        if expired {
            self.notice_until = None;
        }
        let cleared = expired && self.scene.set_notice(None);
        // The sampler's tick is also what moves a pending launch's state
        // and time on, and brings root's installed set to the card.
        let launch =
            self.refresh_launch() | self.refresh_installed() | self.scene.refresh_sandboxes();
        // The tick also moves an open-with request on: its card's life, a
        // card another overlay took down, and a picked handler's start.
        if let Err(error) = self.advance_choice(Instant::now()) {
            eprintln!("td-compositor: open-with card: {error}");
        }
        let previous = self.scene.set_status(status);
        if previous.is_none() && !cleared && !launch {
            return Ok(());
        }
        // A coalesced or retried paint must also deliver the older scene changes.
        // Narrow only this submission; a deferral always flushes ordinary damage.
        let damage = if self.owed_damage == Damage::Unknown
            && self.last_submission.is_some()
            && !self.pending_paint
            && !launch
        {
            Damage::StatusBar
        } else {
            self.owed_damage
        };
        // The bar changed, which no clip names.
        self.owed_clip = None;
        if let Err(error) = self.repaint_with_damage(damage) {
            if let Some(previous) = previous {
                self.scene.set_status(previous);
            }
            return Err(error);
        }
        Ok(())
    }

    /// Give Print a worker; `saves` says whether it can write the home
    /// folder. Without one, Print opens nothing.
    pub(crate) fn enable_screenshots(&mut self, jobs: SyncSender<Job>, saves: bool) {
        self.screenshots = Some((jobs, saves));
    }

    /// The volume keys' queue (td-compositor/DESIGN.md, "Volume"). Until the
    /// audio threads first read the output, the bar says there is none.
    pub(crate) fn enable_audio(&mut self, keys: SyncSender<crate::audio::Key>) {
        self.audio = Some(keys);
        self.audio_shown = Some(crate::audio::Reading::Unavailable);
    }

    /// A volume key. Queued without waiting; a repeat the queue has no room
    /// for is dropped. With no audio thread the key's notice says so.
    pub(crate) fn volume(&mut self, key: crate::audio::Key) -> Result<(), String> {
        let queued = self
            .audio
            .as_ref()
            .and_then(|keys| crate::audio::queue(keys, key));
        if queued.is_some() {
            return Ok(());
        }
        self.audio = None;
        self.audio_notice(crate::audio::Reading::Unavailable)
    }

    /// The audio threads could not start: no queue, and no field.
    pub(crate) fn disable_audio(&mut self) {
        self.audio = None;
        self.audio_shown = None;
    }

    /// What the audio threads read, for the bar's next tick.
    pub(crate) fn audio_reading(&mut self, reading: crate::audio::Reading) {
        if self.audio.is_some() {
            self.audio_shown = Some(reading);
        }
    }

    /// A key's outcome: a notice shown at once, and the bar's field when
    /// the key read a level. A key that failed leaves the field to the
    /// watcher, which a passing failure of the key's own connection says
    /// nothing about.
    pub(crate) fn audio_notice(&mut self, reading: crate::audio::Reading) -> Result<(), String> {
        if matches!(reading, crate::audio::Reading::Level { .. }) {
            self.audio_reading(reading);
        }
        let mut buffer = [0; 32];
        let Ok(text) =
            crate::allocation::format_into(&mut buffer, format_args!("{}", reading.notice()))
        else {
            return Ok(());
        };
        let Ok(text) = crate::allocation::string_in(&self.admission, text) else {
            return Ok(());
        };
        self.notice_until = Some(Instant::now() + NOTICE_TIME);
        self.scene.set_audio_notice(text);
        self.repaint()
    }

    /// The bar's audio field, if there is one.
    pub(crate) fn audio_shown(&self) -> Option<crate::audio::Reading> {
        self.audio_shown
    }

    pub(crate) fn enable_agent_capture(&mut self) {
        self.agent_serial = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        self.agent_capture_enabled = true;
    }

    pub(crate) fn agent_enabled(&self) -> bool {
        self.agent_capture_enabled
    }

    #[cfg(test)]
    pub(crate) fn test_context(&self) -> String {
        self.scene.agent_context(120, 100)
    }

    pub(crate) fn set_description(&mut self, key: SurfaceKey, text: Option<String>) {
        if let Some(surface) = self.scene.surface_mut(key) {
            surface.description = text;
        }
    }

    fn agent_capture_allowed(&self) -> bool {
        self.agent_capture_enabled
            && !self.resume_withholds()
            && self.desktop.protected == 0
            && if self.desktop.prompt.is_some() {
                self.desktop_session_valid()
            } else {
                !self.scene.private_screen() && !self.desktop.attached
            }
    }

    fn prompt_mut(&mut self) -> Option<&mut crate::screenshot::Prompt> {
        self.desktop
            .prompt
            .as_mut()
            .or(self.scene.screenshot.prompt.as_mut())
    }

    fn prompt_action(&mut self, action: ScreenshotAction) -> Result<(), String> {
        if action == ScreenshotAction::Pause {
            if let Some(p) = self.prompt_mut() {
                p.paused = true;
                p.copied = None;
            }
            return Ok(());
        }
        if action == ScreenshotAction::CopyAnswer {
            let answer = self
                .desktop
                .prompt
                .as_ref()
                .or(self.scene.screenshot.prompt.as_ref())
                .filter(|p| p.pending.is_none() && p.success)
                .and_then(|p| crate::allocation::copy_vec(&self.admission, p.answer()).ok());
            let copied = answer.is_some_and(|bytes| {
                self.own_selection(
                    bytes,
                    OwnedKind::Text,
                    &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"],
                    self.keyboard_target().map(|k| k.client),
                )
                .is_ok()
            });
            if let Some(p) = self.prompt_mut() {
                p.copied = Some(copied);
            }
            return Ok(());
        }
        if !self.prompt_mut().is_some_and(|p| p.edit(action)) {
            return Ok(());
        }
        let size = self.desktop_dimensions();
        let (width, height) = (size.width, size.height);
        let pixels = (self.agent_capture_allowed()
            && self.scene.portal_modal().is_none()
            && self.dragging.is_none()
            && (!self.desktop.attached || self.desktop_available()))
        .then(|| crate::desktop::geometry(width, height, 0))
        .flatten()
        .and_then(|_| crate::allocation::filled_vec(&self.admission, width * height * 4, 0u8).ok());
        let Some(mut pixels) = pixels else {
            if let Some(p) = self.prompt_mut() {
                p.finish(b"Desktop sharing unavailable");
            }
            return Ok(());
        };
        self.scene
            .render_screenshot(&mut pixels, width, height, width * 4);
        let context = self.scene.agent_context(width, height);
        let id = self.agent_serial.checked_add(1).ok_or_else(String::new)?;
        self.agent_serial = id;
        // A new submission can reuse an unclaimed wake after Escape.
        let waking = self
            .agent_launch
            .is_some_and(|start| start.elapsed() < Duration::from_secs(10));
        let launched = waking
            || self
                .desktop
                .authority
                .as_ref()
                .is_some_and(|queue| queue.start(crate::authority::Program::Agent));
        if launched && !waking {
            self.agent_launch = Some(Instant::now());
        }
        let Some(prompt) = self.prompt_mut() else {
            return Ok(());
        };
        if launched {
            prompt.context = context;
            prompt.preview(&[]);
            prompt.pending = Some((
                id,
                Instant::now() + Duration::from_secs(90),
                Some(Capture {
                    width,
                    height,
                    pixels,
                }),
            ));
        } else {
            prompt.finish(b"Could not start td-agent");
        }
        Ok(())
    }

    // A canceled submission can still have a fixed launch in flight.
    pub(crate) fn agent_launch(&mut self) -> u8 {
        if self
            .agent_launch
            .take()
            .is_none_or(|start| start.elapsed() >= Duration::from_secs(10))
        {
            0
        } else if self.agent_waiting() {
            1
        } else {
            2
        }
    }

    fn agent_waiting(&mut self) -> bool {
        self.agent_capture_allowed()
            && self
                .prompt_mut()
                .and_then(|p| p.pending.as_ref())
                .is_some_and(|(_, until, pixels)| Instant::now() < *until && pixels.is_some())
    }

    pub(crate) fn take_agent_capture(
        &mut self,
    ) -> Option<(u64, [u8; 256], Capture, [[u8; 768]; 3], String)> {
        if !self.agent_waiting() {
            return None;
        }
        let p = self.prompt_mut()?;
        let (id, _, pixels) = p.pending.as_mut()?;
        Some((
            *id,
            p.question,
            pixels.take()?,
            p.history,
            std::mem::take(&mut p.context),
        ))
    }

    pub(crate) fn agent_live(&mut self, id: u64) -> bool {
        self.agent_capture_allowed()
            && self
                .prompt_mut()
                .and_then(|p| p.pending.as_ref())
                .is_some_and(|(request, until, pixels)| {
                    *request == id && Instant::now() < *until && pixels.is_none()
                })
    }

    pub(crate) fn preview_agent(&mut self, id: u64, answer: &[u8]) -> Result<bool, String> {
        if !self.agent_live(id) {
            return Ok(false);
        }
        if let Some(p) = self.prompt_mut() {
            p.preview(answer);
            if self.asking() {
                self.repaint()?;
            }
        }
        Ok(true)
    }

    pub(crate) fn answer_agent(
        &mut self,
        id: u64,
        answer: &[u8],
        success: bool,
    ) -> Result<(), String> {
        if self.agent_live(id) {
            if let Some(p) = self.prompt_mut() {
                if success {
                    p.complete(answer);
                } else {
                    p.finish(answer);
                }
                if self.desktop.prompt.is_none() {
                    self.repaint()?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn asking(&self) -> bool {
        self.scene
            .screenshot
            .prompt
            .as_ref()
            .is_some_and(|p| !p.paused)
    }

    fn ask_local(&mut self, action: ScreenshotAction) -> Result<bool, String> {
        if action == ScreenshotAction::Ask {
            if self.scene.modal()
                || self.scene.portal_modal().is_some()
                || !self.agent_capture_allowed()
                || self.desktop.attached
            {
                self.input_notice("DESKTOP SHARING UNAVAILABLE")?;
                return Ok(false);
            }
            self.scene
                .screenshot
                .prompt
                .get_or_insert_with(crate::screenshot::Prompt::new)
                .paused = false;
            self.cancel_drag_under_overlay();
        } else if action == ScreenshotAction::Cancel {
            self.scene.screenshot.close();
            self.chooser_closed()?;
            return Ok(false);
        } else if self.scene.screenshot.prompt.is_some() {
            self.prompt_action(action)?;
        }
        if let Err(e) = self.repaint().and_then(|()| self.refresh_focus()) {
            self.scene.screenshot.close();
            return Err(e);
        }
        Ok(self.scene.chooser_visible())
    }

    /// Print's chooser (DESIGN.md, "Screenshots"). Answers whether the card
    /// is up afterwards, as `help` does, so the adapter routes the next key
    /// to it.
    pub fn screenshot(&mut self, action: ScreenshotAction) -> Result<bool, String> {
        if self.asking() {
            return self.ask_local(action);
        }
        let destination = match action {
            ScreenshotAction::Take => return self.take_screenshot(),
            ScreenshotAction::Ask => return self.ask_local(action),
            ScreenshotAction::Pause
            | ScreenshotAction::CopyAnswer
            | ScreenshotAction::Type(_)
            | ScreenshotAction::Backspace
            | ScreenshotAction::Submit => return Ok(false),
            ScreenshotAction::Cancel => {
                if self.scene.take_chooser().is_some() {
                    self.chooser_closed()?;
                }
                return Ok(false);
            }
            ScreenshotAction::Copy => Destination::Clipboard,
            // A session that cannot save never showed the row.
            ScreenshotAction::Save if !self.scene.chooser_saves() => {
                return Ok(self.scene.chooser_visible());
            }
            ScreenshotAction::Save => Destination::Home,
        };
        let saves = self.scene.chooser_saves();
        let Some(capture) = self.scene.take_chooser() else {
            return Ok(false);
        };
        let job = Job {
            capture,
            destination,
            replaces: self.selection.as_ref().map(|source| source.identity),
        };
        let queued = match &self.screenshots {
            Some((jobs, _)) => jobs.try_send(job),
            None => Err(TrySendError::Disconnected(job)),
        };
        match queued {
            Ok(()) => {}
            // The card goes back up with its capture, so the same moment
            // can be copied or saved once the worker is free.
            Err(TrySendError::Full(job)) => {
                self.notice("SCREENSHOT BUSY: TRY AGAIN".into());
                if self.scene.open_chooser(job.capture, saves) {
                    if let Err(error) = self.repaint() {
                        // Down after any failure, as the adapter assumes.
                        self.scene.take_chooser();
                        return Err(error);
                    }
                    return Ok(true);
                }
            }
            Err(TrySendError::Disconnected(_)) => {
                self.notice("SCREENSHOT FAILED: NO WORKER".into());
            }
        }
        self.chooser_closed()?;
        Ok(false)
    }

    /// The public scene as it stands, without the cursor or an overlay,
    /// held by the card it opens. Refused behind any overlay or private
    /// screen, and while a resume withholds input.
    fn take_screenshot(&mut self) -> Result<bool, String> {
        if self.scene.chooser_visible() {
            return Ok(true);
        }
        let Some(saves) = self.screenshots.as_ref().map(|(_, saves)| *saves) else {
            return Ok(false);
        };
        if self.scene.modal() || self.resume_withholds() {
            return Ok(false);
        }
        // The card would end a drag anyway; ending it first keeps its drop
        // hint out of the picture.
        self.dragging = None;
        self.scene.clear_hint();
        let size = self.desktop_dimensions();
        let (width, height) = (size.width, size.height);
        let stride = width.checked_mul(4).ok_or("screenshot row overflows")?;
        let length = stride
            .checked_mul(height)
            .ok_or("screenshot frame overflows")?;
        let mut pixels = vec![0u8; length];
        self.scene
            .render_screenshot(&mut pixels, width, height, stride);
        let capture = Capture {
            width,
            height,
            pixels,
        };
        if !self.scene.open_chooser(capture, saves) {
            return Ok(false);
        }
        self.cancel_drag_under_overlay();
        if let Err(error) = self.repaint().and_then(|()| self.refresh_focus()) {
            self.scene.take_chooser();
            return Err(match self.repaint() {
                Ok(()) => error,
                Err(restore_error) => {
                    format!("{error}; restore after screenshot card: {restore_error}")
                }
            });
        }
        Ok(true)
    }

    /// The card is down: repaint and give hover back. The capture is gone
    /// either way, so a failure leaves the card down and says so.
    fn chooser_closed(&mut self) -> Result<(), String> {
        self.repaint()?;
        self.refresh_focus()
    }

    /// Show a screenshot's outcome on the bar until a tick past
    /// `NOTICE_TIME`, painted with the next repaint.
    fn notice(&mut self, text: String) -> bool {
        self.notice_until = Some(Instant::now() + NOTICE_TIME);
        self.scene.set_notice(Some(text))
    }

    #[cfg(test)]
    pub(crate) fn has_notice(&self) -> bool {
        self.notice_until.is_some()
    }

    #[cfg(test)]
    pub(crate) fn take_notice(&mut self) -> Option<String> {
        self.notice_until = None;
        let notice = self.scene.notice().map(str::to_string);
        self.scene.set_notice(None);
        notice
    }

    #[cfg(test)]
    pub(crate) fn owns_picture(&self) -> bool {
        self.owned_selection
            .as_ref()
            .is_some_and(|owned| owned.kind == OwnedKind::Picture)
    }

    /// A late keyboard's or pointer's notice (td-compositor/DESIGN.md,
    /// "Input hotplug"), on the bar as a screenshot's is, while the
    /// session is unlocked. Advisory: nothing claims the person sees it.
    pub(crate) fn input_notice(&mut self, text: &str) -> Result<(), String> {
        if self.session_locked() {
            return Ok(());
        }
        if self.notice(text.to_string()) {
            self.repaint()?;
        }
        Ok(())
    }

    /// The worker's outcome, shown at once.
    pub(crate) fn screenshot_notice(&mut self, text: String) -> Result<(), String> {
        if self.notice(text) {
            self.repaint()?;
        }
        Ok(())
    }

    pub fn launcher_visible(&self) -> bool {
        self.scene.launcher_visible()
    }

    #[cfg(test)]
    pub fn launcher_query(&self) -> String {
        self.scene.launcher_checkpoint().query().to_string()
    }

    /// What the last pointer report asked of the launcher. `pressed` says
    /// the report carried a press the adapter withheld because the overlay
    /// was up; that press is answered from the card under the pointer.
    /// Otherwise the answer is whether a free press opened it from the bar.
    pub fn pointer_launcher(&mut self, pressed: bool) -> Option<LauncherAction> {
        let button = std::mem::take(&mut self.launcher_button);
        if pressed && !self.pointer_in_margin {
            let size = self.desktop_dimensions();
            return self.scene.launcher_press(size.width, size.height);
        }
        button.then_some(LauncherAction::Open)
    }

    /// One report's answer: whatever the adapter did not collect is cleared
    /// by the next report the runtime sees, a withheld one included.
    fn forget_pointer_asks(&mut self) {
        self.pointer_in_margin = false;
        self.launcher_button = false;
        self.mixer_button = false;
    }

    /// What the last pointer report asked to start: the sound panel, for a
    /// press on the bar's audio field. Answered once.
    pub fn pointer_launch(&mut self) -> Option<LaunchRequest> {
        std::mem::take(&mut self.mixer_button).then_some(LaunchRequest::Mixer)
    }

    /// The cheat sheet has no model to restore, unlike the launcher: it is one
    /// bit. Both failures put that bit back and repaint what was there —
    /// `refresh_focus` as well as the paint, since a scene showing a modal
    /// sheet the input layer does not believe is up withdraws pointer hover
    /// with nothing left able to dismiss it.
    pub fn help(&mut self, action: HelpAction) -> Result<bool, String> {
        let before = self.scene.help_visible();
        if self.scene.set_help(action.target(before)) == before {
            return Ok(before);
        }
        self.cancel_drag_under_overlay();
        if let Err(error) = self.repaint() {
            return Err(self.restore_help(before, error));
        }
        if let Err(error) = self.refresh_focus() {
            return Err(self.restore_help(before, error));
        }
        Ok(self.scene.help_visible())
    }

    fn restore_help(&mut self, before: bool, error: String) -> String {
        self.scene.set_help(before);
        match self.repaint() {
            Ok(()) => error,
            Err(restore_error) => format!("{error}; restore help overlay: {restore_error}"),
        }
    }

    #[cfg(test)]
    pub fn help_visible(&self) -> bool {
        self.scene.help_visible()
    }

    #[cfg(test)]
    pub fn exhaust_pointer_revision(&mut self) {
        self.pointer.exhaust_revision();
    }

    #[cfg(test)]
    pub fn fail_next_repaint(&mut self) {
        self.framebuffer_for_test().fail_next_paint();
    }

    #[cfg(test)]
    pub fn clear_repaint_failure(&mut self) {
        self.framebuffer_for_test().clear_paint_failure();
    }

    pub fn pointer_frame(
        &mut self,
        time: u32,
        dx: i32,
        dy: i32,
        buttons: &[PointerButtonInput],
        scroll: PointerScroll,
    ) -> Result<(), String> {
        if self.scene.private_screen() || self.resume_withholds() {
            self.forget_pointer_asks();
            return Ok(());
        }
        // Whether the pointer MOVED, which a nonzero delta does not prove: an
        // outward one at the edge of the output is clamped away, and a report
        // that changed no coordinate owes no paint, re-answers no focus and
        // re-derives no drop.
        let size = self.desktop_dimensions();
        self.physical_pointer(buttons)?;
        let moved = self.scene.move_pointer(dx, dy, size.width, size.height);
        self.pointer_report(time, moved, buttons, scroll)
    }

    /// The same report from an ABSOLUTE device, which says where the pointer
    /// IS rather than how far it went. Everything after the placement is the
    /// relative path's, unchanged and deliberately so: what differs between a
    /// mouse and a tablet is how the position is arrived at, and nothing about
    /// focus, grabs, claims or drags should be able to tell them apart.
    ///
    /// Both axes always: a report that named only one is completed by the
    /// reader from where THAT device last was, so nothing here has to reason
    /// about a coordinate the shared cursor happens to be holding.
    pub fn pointer_frame_at(
        &mut self,
        time: u32,
        x: Fraction,
        y: Fraction,
        buttons: &[PointerButtonInput],
        scroll: PointerScroll,
    ) -> Result<(), String> {
        let size = self.desktop_dimensions();
        if self.scene.private_screen() || self.resume_withholds() {
            self.forget_pointer_asks();
            return Ok(());
        }
        self.physical_pointer(buttons)?;
        let moved = if let Some(view) = &self.scene.viewport {
            let screen = self.backend.dimensions();
            let px = crate::scene::across(x, screen.width) as usize;
            let py = crate::scene::across(y, screen.height) as usize;
            let Some((x, y)) = view.at(px, py) else {
                self.forget_pointer_asks();
                for button in buttons
                    .iter()
                    .filter(|b| b.state == PointerButtonState::Released)
                {
                    self.pointer_report(
                        time,
                        false,
                        std::slice::from_ref(button),
                        PointerScroll::default(),
                    )?;
                }
                self.pointer_in_margin = true;
                return Ok(());
            };
            self.scene.place_pointer(
                Fraction {
                    numerator: x as u32,
                    denominator: size.width as u32,
                },
                Fraction {
                    numerator: y as u32,
                    denominator: size.height as u32,
                },
                size.width,
                size.height,
            )
        } else {
            self.scene.place_pointer(x, y, size.width, size.height)
        };
        self.pointer_report(time, moved, buttons, scroll)
    }

    /// A report's press on the open-with card is read while the card is
    /// still up, so the report itself, modal, gives no client the press,
    /// and answered once it is delivered.
    fn pointer_report(
        &mut self,
        time: u32,
        moved: bool,
        buttons: &[PointerButtonInput],
        scroll: PointerScroll,
    ) -> Result<(), String> {
        let card = if self.scene.open_with_visible() {
            let size = self.desktop_dimensions();
            let now = Instant::now();
            buttons
                .iter()
                .filter(|input| input.state == PointerButtonState::Pressed)
                .fold(None, |answer, input| {
                    let left = input.button == POINTER_BUTTON_LEFT;
                    let pressed = self
                        .scene
                        .open_with_press(left, size.width, size.height, now);
                    answer.or(pressed)
                })
        } else {
            None
        };
        let report = self.deliver_pointer_report(time, moved, buttons, scroll);
        match card {
            Some(answer) => report.and(self.answer_card(answer)),
            None => report,
        }
    }

    fn deliver_pointer_report(
        &mut self,
        time: u32,
        moved: bool,
        buttons: &[PointerButtonInput],
        scroll: PointerScroll,
    ) -> Result<(), String> {
        self.forget_pointer_asks();
        let size = self.desktop_dimensions();
        let overlay_modal = self.scene.modal();
        let portal_modal = self.scene.portal_modal().is_some();
        let input_modal = overlay_modal || portal_modal;
        // Sampled BEFORE the frame, because the frame is what ENDS a grab: a
        // report carrying the last release along with its motion would
        // otherwise be read as ungrabbed motion, and whether the two arrived
        // together is a property of the device's batching rather than of
        // anything the operator did.
        let grab_surface = self.pointer.grab_surface();
        let grabbed = grab_surface.is_some();
        let portal_owns_grab =
            grab_surface.is_some_and(|surface| self.scene.portal_modal_owns_surface(surface));
        let (hover, grab) = self.routed_pointer_targets();
        let mut modal_buttons = Vec::new();
        let blocks_new_gestures = overlay_modal || (portal_modal && grabbed && !portal_owns_grab);
        let buttons = if blocks_new_gestures {
            modal_buttons.extend(
                buttons
                    .iter()
                    .copied()
                    .filter(|button| button.state == PointerButtonState::Released),
            );
            &modal_buttons
        } else {
            buttons
        };
        // A press outside the menus that hold the seat is the gesture that
        // closes them, and it is the COMPOSITOR's press rather than a client's.
        // Delivering it as well would close the menu AND click whatever the
        // menu was covering, which is the one thing every toolkit relies on
        // not happening.
        //
        // Only a PRESS asks the question: motion over another window must not
        // close a menu, and a release is owed to whoever took the press.
        // Dropped by the same road the overlay above drops one, and safe for
        // the same reason — the model suppresses a release it matched no press
        // to, so the half left behind reaches nobody.
        let dismissed = if overlay_modal
            || !buttons
                .iter()
                .any(|input| input.state == PointerButtonState::Pressed)
        {
            Vec::new()
        } else {
            self.scene
                .grabs_dismissed_by_pointer(size.width, size.height)
        };
        // OWNER EVENTS. The protocol gives the grab-owning client its pointer
        // events for all of its surfaces as normal, so the press is only td's
        // to swallow when it belongs to somebody else — and that also settles
        // the case of two independent chains, where a press inside one client's
        // surviving menu must reach it even as another client's menu is closed
        // by the same press.
        let owned = hover.is_some_and(|target| self.scene.client_holds_grab(target.surface.client));
        let mut kept_buttons = Vec::new();
        let buttons = if dismissed.is_empty() || owned {
            buttons
        } else {
            kept_buttons.extend(
                buttons
                    .iter()
                    .copied()
                    .filter(|input| input.state != PointerButtonState::Pressed),
            );
            &kept_buttons
        };
        // A modal owner drops the wheel where it lets an old RELEASE through:
        // a release is owed to a client already holding the button, and a
        // notch is owed to nobody — it is a whole gesture rather than half of
        // one, so passing it on would scroll a surface the operator cannot see
        // behind the sheet.
        let scroll = if blocks_new_gestures {
            PointerScroll::default()
        } else {
            scroll
        };
        // What a claim looks like; the pointer model says when one holds,
        // since the grab a claim must not steal moves WITHIN a report. Gated
        // on picking something up, so a press that could move nothing is
        // never taken from its client. The release needs no such care: the
        // model sends one only for a press it accepted.
        let alt = self.keyboard.held().depressed & MOD_ALT != 0
            && self
                .scene
                .draggable_at_pointer(size.width, size.height)
                .is_some();
        let result = self
            .pointer
            .frame(time, hover, grab, buttons, scroll, |input| {
                alt && input.button == POINTER_BUTTON_LEFT
            })?;
        self.publish_pointer(result.frames);
        // A cursor belongs to the client the pointer is focused on, so a
        // report that moved focus takes the cursor with it — including to
        // NOTHING, over the bar or a gap, where td's own is what is left.
        // Read from the model rather than from the geometry under the
        // pointer, because a grab holds focus off its own surface and a
        // client dragging with a resize cursor keeps it for the whole drag.
        let cursor_changed = self.settle_cursor();
        if cursor_changed || (moved && !self.scene.pointer_on_plane()) {
            // Coalesced by the caller: a reader batch that carries many reports
            // owes one paint, not one per report. Before the focus below, so a
            // focusing repaint settles this debt instead of being followed by
            // a second paint of the identical scene.
            self.defer_repaint();
        } else if moved {
            // Only the pointer moved, and the cursor plane shows it: no frame
            // changed, so none is rendered, and the move is committed alone.
            self.sync_cursor_plane();
            self.flush_cursor();
        }
        if cursor_changed {
            // Logged, not returned: this is the shared input thread, and an
            // observer that went away is not the reader's failure.
            if let Err(error) = self.publish_application_cursor() {
                eprintln!("td-compositor: application cursor: {error}");
            }
        }
        // Focus follows the mouse, and only on MOTION under three suspensions
        // — DESIGN.md §"KEYBOARD focus FOLLOWS THE POINTER" is the statement
        // of it, kept in one place because this had already drifted from it
        // once.
        // A menu holding the seat suspends it too, the fourth of the
        // suspensions that section states. Not because the keyboard would
        // move — `keyboard_target` overrides it either way — but because the
        // FALLBACK would: the pointer crossing a neighbouring tile on its way
        // to a menu item would leave that tile focused when the menu closed,
        // and the band would light up saying so while the menu was still up.
        // A menu is opened ON a window, and closing it puts the keyboard back
        // where it was rather than wherever the hand passed over.
        //
        // Asked LAST, and only when everything before it would have focused
        // something — the opposite of `grabbed` above, and for the opposite
        // reason. That one is sampled early because the frame ENDS it;
        // nothing in this call can start or end a POPUP grab, so where this
        // is asked cannot change the answer, and asking it walks the
        // arrangement that the reports which moved nothing should not pay
        // for.
        let hovered = if moved
            && !input_modal
            && self.dragging.is_none()
            && !grabbed
            && self.scene.topmost_grab(size.width, size.height).is_none()
        {
            self.scene.hover_focus_at_pointer(size.width, size.height)
        } else {
            None
        };
        // Both focus paints and the drag run whatever the ones before them
        // did, and the failures are joined, as `settle` and the overlay
        // rollbacks report theirs. A `?` here returned before `drag`, so a
        // report carrying motion AND the Alt press that starts a gesture lost
        // the gesture to a failed paint — with the press already withheld from
        // its client, leaving nothing to retry it with.
        let mut failures = PointerFailures::default();
        if let Some(hovered) = hovered {
            if let Err(error) = self.focus_surface(hovered) {
                failures.record(&self.admission, error);
            }
        }
        // Click to focus, which the hover above does not make redundant: it
        // focuses a window the pointer is ALREADY over, the state a
        // `Super+arrow` leaves behind. The pointer model reports the surface a
        // press ESTABLISHED a grab on, which is by construction the one the
        // button event was routed to, so focus cannot disagree with delivery;
        // and a press made DURING a grab establishes nothing, so dragging off
        // a tile does not take focus with it. Modal filtering above makes an
        // underlying press establish nothing and keeps the modal owner in
        // control.
        if let Some(clicked) = result.pressed_on {
            if let Err(error) = self.focus_surface(clicked) {
                failures.record(&self.admission, error);
            }
        }
        // The strip's other gesture, and the notch after it: a report can
        // carry both — a wheel and a button reach one `SYN_REPORT` together —
        // and a switch applied first would move the cells out from under the
        // press, which hit-tests the strip as it stands. `drag` answers
        // whether it named a workspace, and an error is answered the same way:
        // a report whose buttons did not replay cleanly is no report to spend
        // a gesture of td's own on.
        let named_workspace = match self.drag(input_modal, moved, buttons, &result.owners) {
            Ok(named) => named,
            Err(error) => {
                failures.record(&self.admission, error);
                true
            }
        };
        // THE BAR TAKES THE WHEEL: a notch over it walks the workspaces, which
        // is the pointer's answer to `Super+N` and the gesture an operator
        // reaches for having just seen the numbers there.
        //
        // It takes exactly the notch the model DROPPED, which is what makes
        // one notch a switch or a client's scroll and never both. The model
        // sends the wheel to its focus and drops it where there is none, so
        // asking whether anything has focus is asking the model's own question
        // rather than forming a second opinion about grabs.
        //
        // Asked HERE, after the buttons this report carried have been
        // replayed, because every question below is about the state the report
        // LEAVES rather than the one it found — the same ordering the model
        // itself keeps by routing axes after buttons. A report carrying the
        // last release of a grab, or of td's own drag, ends with neither
        // holding the wheel, and the notch is the strip's.
        //
        // One report is one switch: a gesture that already named a workspace
        // outright — a press on a cell, or a drop onto one — is the more
        // deliberate half, so a notch beside it is spent rather than applied
        // on top. Refused while anything is MODAL, the gate `drag` puts in
        // front of the press — a sheet is answered by the swallowed scroll
        // above, but a portal dialog holding no grab is not, and the wheel
        // must not be the one gesture that reaches past a dialog the click
        // beside it cannot. Refused too while a drag is still live,
        // that gesture being aimed at a cell and answering with a block which
        // switching underneath would move.
        //
        // Over the audio field a notch steps the volume instead, through the
        // volume keys' queue, under the same gates.
        let wheel_free = !(scroll.is_still()
            || input_modal
            || self.dragging.is_some()
            || named_workspace
            || self.pointer.snapshot().focus.is_some());
        let volume = wheel_free
            .then(|| self.scene.audio_scrolled(scroll.vertical))
            .flatten();
        if let Some(key) = volume {
            if let Err(error) = self.volume(key) {
                failures.record(&self.admission, error);
            }
        }
        let desk_scroll = if !wheel_free || volume.is_some() {
            None
        } else {
            self.scene.desk_scrolled(scroll.notches())
        };
        if let Some(number) = desk_scroll {
            if let Err(error) = self.switch_workspace(number) {
                failures.record(&self.admission, error);
            }
        }
        // LAST, and after the drag rather than before it: the press that
        // closes a menu was taken out of `buttons` above, so nothing here
        // picked a window up with it, and the grabs have to survive the hover
        // gate above reading them.
        if let Err(error) = self.dismiss_popups(&dismissed) {
            failures.record(&self.admission, error);
        }
        failures.first.map_or(Ok(()), Err)
    }

    /// The drag. A press picks a window up and focuses it; once the pointer
    /// has left the press point by more than `DRAG_THRESHOLD` a BLOCK marks
    /// where the window would land — everywhere but over that window's own
    /// tile, which lands nothing — and the release is what moves it. Two
    /// presses start one: a BARE press on a title band, and an ALT press
    /// anywhere on a window — the band is the handle that exists without a
    /// modifier, and the modifier is what makes the whole window one.
    ///
    /// Entirely outside the pointer model, and it has to be: a band belongs to
    /// no client, so a press on one establishes no grab and delivers nothing.
    /// That is the same seam that makes a band's click reach no client, used
    /// rather than worked around, and an Alt press is withheld to reach it.
    /// A modal surface owns every new button while it is up, so nothing is
    /// picked up under one — and anything already held is dropped, since the
    /// operator can no longer see where it would land.
    /// `owners` is the report's own answer for each transition in `buttons`,
    /// in the same order, and a gesture here spends only a press that belongs
    /// to nobody.
    ///
    /// Answers whether this report NAMED a workspace — a press on a cell, or a
    /// drop onto one — which is what spends a notch that arrived beside it
    /// (§1). Said outright rather than read back off the active workspace
    /// afterwards: a drop names a workspace without leaving it, so the number
    /// in view is the same before and after and there is nothing there to see.
    fn drag(
        &mut self,
        modal: bool,
        moved: bool,
        buttons: &[PointerButtonInput],
        owners: &[PressOwner],
    ) -> Result<bool, String> {
        if modal {
            self.cancel_drag()?;
            return Ok(false);
        }
        let mut named_workspace = false;
        let size = self.desktop_dimensions();
        let (width, height) = (size.width, size.height);
        // One pass, in the order the transitions happened. A frame can carry
        // several — evdev keeps every transition up to its SYN_REPORT — and a
        // release followed by a press is a window dropped and the next one
        // picked up in one batch. Handling all the presses first would let the
        // new drag consume the old one's release: the old drop lost and the
        // new drag ended where it started.
        for (at, input) in buttons.iter().enumerate() {
            if input.button != POINTER_BUTTON_LEFT {
                continue;
            }
            // Missing is impossible — the model answers one owner per
            // transition — and `Client` is what an impossible answer reads as,
            // since refusing a gesture is the failure that cannot take a
            // press away from somebody who was given it.
            let owner = owners.get(at).copied().unwrap_or(PressOwner::Client);
            match input.state {
                PointerButtonState::Pressed => {
                    // An ALT press takes the whole window; it is the press the
                    // model reported claiming, so no second answer exists to
                    // disagree with. A bare one takes the band, and only with
                    // no grab held: such a press was DELIVERED to the grabbing
                    // surface, so taking it would make one button both the
                    // window's and the compositor's.
                    //
                    // A band press asks ONE question and the answer says which
                    // it was, so the button case cannot be reordered behind the
                    // handle case by accident — both open identically, and a
                    // handle answered first would leave every button a drag
                    // handle that never fires. ALT never reaches that question:
                    // that gesture takes the whole window, buttons and all,
                    // because it exists for moving a window from anywhere in it.
                    let picked = if owner == PressOwner::Claimed {
                        self.scene.draggable_at_pointer(width, height)
                    } else if owner == PressOwner::Client {
                        // This press was handed to a CLIENT, so it is not td's
                        // to spend: taking it would make one button both the
                        // window's click and the compositor's gesture. Asked
                        // of the report rather than of the grab afterwards,
                        // which cannot answer it — a report carrying a new
                        // press and then the releases that end an older grab
                        // leaves no grab behind, and the press it delivered
                        // would look free.
                        continue;
                    } else if self.scene.launcher_pressed() {
                        // The launcher's button, the strip's first cell. As
                        // with a cell, nothing is picked up and a client
                        // never had the press. Only NOTED here: opening is
                        // the input adapter's, through the keyboard's door.
                        self.cancel_drag()?;
                        self.launcher_button = true;
                        // Spends a notch beside it, as a cell press does: the
                        // press is the deliberate half, and a switch under the
                        // opening overlay is not what it asked for.
                        named_workspace = true;
                        continue;
                    } else if self.scene.audio_pressed() {
                        // The bar's audio field opens the sound panel, as its
                        // card does. Noted here and started by the adapter,
                        // as the launcher's button is opened; nothing is
                        // picked up and no client had the press.
                        self.cancel_drag()?;
                        self.mixer_button = true;
                        named_workspace = true;
                        continue;
                    } else if let Some(number) = self.scene.desk_pressed() {
                        // A press on a workspace CELL switches to it. Asked
                        // before the bands and after the ownership check for
                        // the reasons either side of it: no band reaches the
                        // bar's rows, so the order is documentation rather than
                        // a tie-break, and a press a client already has cannot
                        // be spent here whatever it landed on.
                        //
                        // Nothing is picked up: the strip is a label, and the
                        // gesture is over when the press lands. Alt makes no
                        // difference — that gesture is CLAIMED only where it
                        // could pick a window up, and over the bar there is
                        // none, so an Alt-held press falls through to here and
                        // switches like any other. Which is the answer to
                        // want: a modifier held for another gesture entirely
                        // should not make a number on the bar stop working.
                        self.cancel_drag()?;
                        self.switch_workspace(number)?;
                        named_workspace = true;
                        continue;
                    } else {
                        match self.scene.band_press_at_pointer(width, height) {
                            Some(BandPress::Button(key, wanted)) => {
                                self.cancel_drag()?;
                                // Focus first: the command acts on the container
                                // the FOCUSED leaf is in, so a button pressed on
                                // an unfocused band would present another one.
                                self.focus_surface(key)?;
                                self.scene.command(Command::SetPresentation(wanted));
                                // `Runtime::command`'s whole-output damage is
                                // deliberately NOT owed here: that is the repair
                                // for pixels the compositor did not write,
                                // reached for when the screen looks wrong, and a
                                // click is not. Same reason `focus_surface`
                                // declines it.
                                self.settle(true)?;
                                continue;
                            }
                            Some(BandPress::Handle(key)) => Some(key),
                            None => None,
                        }
                    };
                    // A press ENDS whatever was live, whether or not it picks
                    // something up. Picking nothing would strand a block on
                    // screen with no drag left to commit or clear it; picking
                    // something is the same hazard one step on, since the new
                    // drag does not aim until it leaves its OWN press point,
                    // so an inherited block would stand there with nothing
                    // recomputing it and the release would land the PREVIOUS
                    // drag's drop.
                    match picked {
                        Some(key) => {
                            self.cancel_drag()?;
                            self.dragging = Some(Drag {
                                key,
                                held_by_alt: owner == PressOwner::Claimed,
                                press: self.scene.pointer_at(),
                                escaped: false,
                            });
                            self.focus_surface(key)?;
                        }
                        None => self.cancel_drag()?,
                    }
                }
                PointerButtonState::Released => {
                    let Some(mut drag) = self.dragging.take() else {
                        continue;
                    };
                    // The reader coalesces a batch, so the motion that chose
                    // the block and the release that takes it commonly arrive
                    // together and the block is a frame behind the pointer.
                    // Brought up to date only when this frame MOVED: on a
                    // still pointer there is nothing new to account for, and
                    // re-aiming anyway would land a drop the operator never
                    // saw a block for. A frame can MOVE without the drag
                    // having left the press point, so the threshold is asked
                    // here too: otherwise a click with a pixel of shake in it
                    // would land a drop.
                    if let Some(dragged) = drag.aiming_from(self.scene.pointer_at()) {
                        if moved {
                            self.scene.aim_drop(dragged, width, height);
                        }
                        // The drop is what the BLOCK promised, applied rather
                        // than recomputed. A block that came down owes a
                        // repaint whatever it landed, and only a drop that
                        // MOVED something owes the clients their configures —
                        // which is why this answers those separately. A drop
                        // that lands where the window already was is the
                        // commonest gesture there is.
                        // Asked before the commit, which takes the hint.
                        let onto_cell = self.scene.hint_names_workspace();
                        if let Some(moved) = self.scene.commit_drop(dragged) {
                            named_workspace |= onto_cell;
                            self.settle(moved)?;
                            continue;
                        }
                    }
                    // No drop: any block still up has to come down, and that
                    // is a repaint alone — the arrangement never moved, so no
                    // client was told anything that needs undoing.
                    if self.scene.clear_hint() {
                        self.settle(false)?;
                    }
                }
            }
        }
        let at = self.scene.pointer_at();
        if let Some(dragged) = self.dragging.as_mut().and_then(|drag| drag.aiming_from(at)) {
            // A repaint, never a round of configures: the block moves, the
            // arrangement does not, so no client is told anything until the
            // release.
            if self.scene.aim_drop(dragged, width, height) {
                self.settle(false)?;
            }
        }
        Ok(named_workspace)
    }

    /// Switch to `number`, as a pointer gesture on the bar does.
    ///
    /// Not `Runtime::command`, which owes the output WHOLE damage: that is the
    /// repair for pixels the compositor did not write, reached for when the
    /// screen looks wrong, and a press on a label is not that gesture — the
    /// line the band's own buttons already draw. The paint is the ordinary
    /// one, and the arrangement moved, so the clients are owed their
    /// configures.
    fn switch_workspace(&mut self, number: u8) -> Result<(), String> {
        self.scene.command(Command::SwitchWorkspace(number));
        self.settle(true)
    }

    /// Reveal a NAMED window: its workspace into view, that exact leaf
    /// focused, WITHOUT settling — every caller below settles once itself.
    ///
    /// `Layout::activate_key`, which is the launcher's own path and not a
    /// second one. The first draft of this composed a workspace switch with
    /// `focus_key` by hand and got it wrong in the way that mistake is always
    /// wrong: `focus_key` refuses a leaf on a workspace where a DIFFERENT
    /// window is fullscreen, so a named window behind one was left neither
    /// focused nor visible while the view had already moved — and the caller
    /// was told `ok`. `activate_key` answers that case because the launcher
    /// had it first: revealing a named window is an explicit request to see
    /// it, so an unrelated fullscreen leaf that would hide it gives way.
    ///
    /// It also subsumes the addressability check — `None` when the key names
    /// no leaf of its own workspace — so there is one question asked once.
    fn reveal(&mut self, key: SurfaceKey) -> Option<bool> {
        let key = self.topmost_parented(key);
        self.scene.activate_key(key)
    }

    /// The window a control caller's handle names, if it still names one.
    pub fn window_for_handle(&self, handle: u64) -> Option<SurfaceKey> {
        self.scene.key_for_handle(handle)
    }

    /// Whether a named window is on screen but outside the tiling tree, which
    /// is what tells a refusal about a portal dialog from one about a window
    /// that is not there at all.
    pub fn is_floating(&self, key: SurfaceKey) -> bool {
        self.scene.is_floating(key)
    }

    /// `td-ctl focus <id>`. Answers whether the window was there to focus.
    ///
    /// The PAINT is the pointer's, not the keyboard's: `Runtime::command` owes
    /// the output whole damage because a tiling command is the repair gesture
    /// reached for when the screen looks wrong, and naming a window to focus
    /// is a click, not that. Taking the keyboard's path here would repair the
    /// screen a different amount than the gesture it imitates.
    pub fn control_focus(&mut self, key: SurfaceKey) -> Result<bool, String> {
        let Some(changed) = self.reveal(key) else {
            return Ok(false);
        };
        if changed {
            self.settle(true)?;
        }
        Ok(true)
    }

    /// `td-ctl send <id> <n>`. Answers what became of the request.
    ///
    /// The view does not move, which is `MoveToWorkspace`'s own rule and the
    /// reason this does not go through `reveal`: sending a window somewhere
    /// is not a request to look at where it went.
    pub fn control_send(&mut self, key: SurfaceKey, number: u8) -> Result<Sent, String> {
        if !self.scene.is_arranged(key) {
            return Ok(Sent::NoWindow);
        }
        // Already there is not a failure — a caller asked for a state and it
        // holds — but nothing moved, so nothing is owed a configure either.
        //
        // BEFORE the family check, because a family shares a workspace: asked
        // the other way round, sending a child to where its family already is
        // was refused, and a script that reaches a state and then confirms it
        // would be told its own success was an error.
        if self.scene.workspace_of(key) == Some(number) {
            return Ok(Sent::Done);
        }
        // A window with a parent cannot go alone. `enforce_parent_layout` runs
        // inside the `settle` below and puts a child back on its parent's
        // workspace, so the move would be made and unmade within this call and
        // the caller would be told `ok` for a window that did not go anywhere.
        // Refusing says which window has to move instead — sending the ROOT of
        // the family takes all of it, because the same repair follows it.
        //
        // A retained parent is a MAPPED one and this does not re-check it:
        // `set_toplevel_parent` and `set_portal_parent` both normalise an
        // unmapped parent away, and every unmap path runs a reparent pass
        // first, so a relation outliving its parent's pixels does not exist.
        if self.toplevel_parent(key).is_some() {
            let root = self.family_root(key);
            // A root the control surface cannot NAME is the same kind of
            // disagreement as the layout refusal below, and gets the same
            // status: a retained relation's parent is a mapped toplevel, and
            // every mapped toplevel was minted a handle, so arriving here
            // means those two records no longer agree. Saying so beats
            // inventing a name and telling the caller to send a window it has
            // no way to address.
            let Some(named) = self.scene.handle(root) else {
                return Err(format!(
                    "window object {}:{} follows a parent the scene cannot \
                     name",
                    key.client, key.object
                ));
            };
            return Ok(Sent::FollowsParent { root, named });
        }
        if !self.scene.send_key_to_workspace(key, number) {
            // Not "no such window": `is_arranged` established that the window
            // is a leaf of its own workspace, and the check above that it is
            // not already on `number`. What is left is an out-of-range
            // workspace, which the parser bounds to 1-9 before this — so a
            // refusal HERE is the layout disagreeing with what it just said,
            // and that is the compositor's problem to report rather than the
            // caller's to fix.
            // `object`, matching the report's own demoted field: the bare
            // pair is the spelling this channel retires, and handing a person
            // one to paste back would earn them the retired-address refusal.
            return Err(format!(
                "layout refused to send window object {}:{} to workspace \
                 {number}",
                key.client, key.object
            ));
        }
        self.settle(true)?;
        Ok(Sent::Done)
    }

    /// `td-ctl move <id> <direction>`. Answers whether the window was there.
    ///
    /// This one DOES show the window's workspace first, unlike `send`: a
    /// directional move is defined against the arrangement on screen, and one
    /// applied to a workspace nobody is looking at would be a rearrangement
    /// the caller cannot see and did not ask to be hidden from.
    pub fn control_move(&mut self, key: SurfaceKey, direction: Direction) -> Result<bool, String> {
        if self.reveal(key).is_none() {
            return Ok(false);
        }
        // The keyboard's own path from here, whole-output damage and all: the
        // window is focused and this is now exactly the typed gesture.
        self.command(Command::Move(direction))?;
        Ok(true)
    }

    fn focus_surface(&mut self, key: SurfaceKey) -> Result<(), String> {
        let key = self.topmost_parented(key);
        if !self.scene.focus_key(key) {
            return Ok(());
        }
        // No whole-output damage here, unlike a tiling command: that one is
        // the repair gesture for pixels the compositor did not write, and a
        // click is not reached for when the screen looks wrong.
        self.settle(true)
    }

    pub fn key(&mut self, input: KeyInput) -> Result<(), String> {
        if self.scene.private_screen() || self.resume_withholds() {
            return Ok(());
        }
        let down = input.state == crate::keyboard::KeyState::Pressed;
        crate::desktop::Seat::set(&mut self.desktop.physical_keys, input.key, down);
        // Every press while the open-with card is up is the card's, those
        // it ignores included; a release passes, reaching a client only for
        // a press it was given before the card rose.
        if down && self.scene.open_with_visible() {
            let code = u16::try_from(input.key).unwrap_or(u16::MAX);
            if let Some(answer) = self.scene.open_with_key(code, Instant::now()) {
                self.answer_card(answer)?;
            }
            return Ok(());
        }
        if crate::desktop::Seat::held(&self.desktop.remote_keys, input.key) {
            return Ok(());
        }
        if let Some(event) = self.keyboard.key(input)? {
            self.publish_keyboard_event(event);
        }
        Ok(())
    }

    pub fn modifiers(&mut self, modifiers: ModifierState) -> Result<(), String> {
        if self.scene.private_screen() || self.resume_withholds() {
            return Ok(());
        }
        self.desktop.physical_modifiers = modifiers;
        if let Some(event) = self.keyboard.modifiers(self.desktop.modifiers())? {
            self.publish_keyboard_event(event);
        }
        // The modifier is half of what holds an Alt gesture open, so letting
        // it go abandons the drag and the block with it — which is the
        // whole of the revert, the layout underneath never having moved.
        if self
            .dragging
            .as_ref()
            .is_some_and(|drag| drag.held_by_alt && modifiers.depressed & MOD_ALT == 0)
        {
            self.cancel_drag()?;
        }
        Ok(())
    }

    // The renderer and device dispatcher keep their existing physical lock.
    // Only the authenticated desktop connection can select this input route.
    fn desktop_available(&self) -> bool {
        self.desktop_session_valid()
            && self.scene.portal_modal().is_none()
            && !self.scene.launcher_visible()
            && !self.scene.chooser_visible()
            && !self.scene.open_with_visible()
            && !self.scene.help_visible()
    }

    fn desktop_session_valid(&self) -> bool {
        self.desktop.attached
            && self.desktop.protected == 0
            && !self.scene.attention_visible()
            && !self.resume_withholds()
            && (!self.scene.locked()
                || self.presented.presented.lock().is_ok_and(|s| {
                    self.desktop.lock_epoch != 0
                        && s.epoch >= self.desktop.lock_epoch
                        && s.completed.is_some()
                }))
    }

    pub(crate) fn protect_desktop(&mut self) -> Result<(), String> {
        if self.scene.screenshot.prompt.take().is_some() {
            self.repaint()?;
        }
        self.desktop.protected = self
            .desktop
            .protected
            .checked_add(1)
            .ok_or("protected client limit")?;
        self.bump_vm_revision()?;
        self.release_desktop_input()?;
        self.refresh_focus()
    }

    pub(crate) fn unprotect_desktop(&mut self) {
        self.desktop.protected = self.desktop.protected.saturating_sub(1);
    }

    pub(crate) fn set_desktop_launcher(
        &mut self,
        launcher: Option<crate::authority::DesktopPrograms>,
    ) {
        self.desktop.authority = launcher;
    }

    pub(crate) fn attach_desktop(&mut self) -> bool {
        if self.desktop.attached || self.asking() {
            return false;
        }
        if self.scene.screenshot.prompt.take().is_some() {
            let _ = self.repaint();
        }
        self.desktop.paused = false;
        self.desktop.menu_keys = [0; 4];
        self.desktop.menu_buttons = 0;
        self.desktop.attached = true;
        // A viewer is paced by frames on glass, the lock epoch's among
        // them, so the display stays on while one is attached.
        self.wake_display();
        true
    }

    fn desktop_dimensions(&self) -> crate::output::OutputDimensions {
        self.scene
            .viewport
            .as_ref()
            .map_or_else(|| self.backend.dimensions(), |v| v.size)
    }

    fn install_desktop_viewport(
        &mut self,
        viewport: Option<crate::desktop_viewport::Viewport>,
        epoch: u32,
    ) -> Result<(), String> {
        let size = viewport
            .as_ref()
            .map_or_else(|| self.backend.dimensions(), |view| view.size);
        if size == self.desktop_dimensions() {
            return Ok(());
        }
        self.desktop.geometry_epoch = epoch;
        self.scene.viewport = viewport;
        self.scene.move_pointer(0, 0, size.width, size.height);
        self.owed_damage = Damage::Whole;
        self.settle(true)
    }

    pub(crate) fn detach_desktop(&mut self) -> Result<(), String> {
        self.desktop.attached = false;
        let released = self.release_desktop_input();
        let restored = if self.scene.viewport.is_some() {
            self.desktop
                .geometry_epoch
                .checked_add(1)
                .ok_or_else(String::new)
                .and_then(|epoch| self.install_desktop_viewport(None, epoch))
        } else {
            Ok(())
        };
        let focused = self.refresh_focus();
        released.and(restored).and(focused)
    }

    fn clear_desktop_seat(&mut self) {
        self.desktop.remote_keys = [0; 4];
        self.desktop.physical_keys = [0; 4];
        self.desktop.locks = 0;
        self.desktop.buttons = 0;
        self.desktop.physical_buttons = 0;
        self.desktop.physical_modifiers = ModifierState::default();
    }

    pub(crate) fn desktop_frame(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        pixels: &mut Vec<u8>,
        request: crate::desktop_wire::Request<'_>,
    ) -> Result<Option<crate::desktop::Image>, String> {
        if !self.desktop_available() {
            return Ok(None);
        }
        // Let an active drag finish in the same coordinate system.
        let size = if self.desktop.buttons != 0
            || self.desktop.physical_buttons != 0
            || self.dragging.is_some()
        {
            self.desktop_dimensions()
        } else {
            match request {
                crate::desktop_wire::Request::SizedFrame { width, height }
                    if width > 0 && height > 0 =>
                {
                    crate::desktop_viewport::admitted_size(width, height, self.backend.dimensions())
                }
                crate::desktop_wire::Request::Frame => self.backend.dimensions(),
                _ => {
                    return Err(crate::allocation::string_in(
                        admission,
                        "not a desktop frame request",
                    )
                    .unwrap_or_default())
                }
            }
        };
        self.capture_desktop(admission, pixels, size)
    }

    #[cfg(test)]
    fn desktop_image(&mut self) -> Result<Option<crate::desktop::Image>, String> {
        if !self.desktop_available() {
            return Ok(None);
        }
        let admission = crate::allocation::Alloc::UNLIMITED;
        self.capture_desktop(&admission, &mut Vec::new(), self.desktop_dimensions())
    }

    fn capture_desktop(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        pixels: &mut Vec<u8>,
        size: crate::output::OutputDimensions,
    ) -> Result<Option<crate::desktop::Image>, String> {
        let crate::output::OutputDimensions { width, height } = size;
        let resizing = size != self.desktop_dimensions();
        let epoch = self
            .desktop
            .geometry_epoch
            .checked_add(u32::from(resizing))
            .ok_or_else(|| {
                crate::allocation::string_in(admission, "desktop geometry exhausted")
                    .unwrap_or_default()
            })?;
        let Some((w, h, output)) = crate::desktop::geometry(width, height, epoch) else {
            return Ok(None);
        };
        crate::allocation::resize_in(admission, pixels, width * height * 4, 0u8)
            .map_err(|_| String::new())?;
        if resizing {
            let native = self.backend.dimensions();
            let viewport = if size == native {
                None
            } else {
                Some(crate::desktop_viewport::Viewport::new(
                    admission, size, native,
                )?)
            };
            self.install_desktop_viewport(viewport, epoch)?;
            if !self.desktop_available() {
                return Ok(None);
            }
        }
        self.scene
            .render_screenshot(pixels, width, height, width * 4);
        if let Some(launcher) = &self.desktop.launcher {
            self.scene
                .paint_desktop_launcher(launcher, pixels, width, height);
        }
        if let Some(prompt) = &self.desktop.prompt {
            prompt.paint(pixels, width, height, width * 4, &self.scene.text);
        }
        Ok(Some(crate::desktop::Image {
            width: w,
            height: h,
            output,
            pixels: std::mem::take(pixels),
        }))
    }

    fn viewer_asking(&self) -> bool {
        self.desktop.prompt.as_ref().is_some_and(|p| !p.paused)
    }

    pub(crate) fn desktop_snapshot(&self) -> Option<u64> {
        if !self.desktop_available()
            || self.desktop.launcher.is_some()
            || self.viewer_asking()
            || self.keyboard_target().is_none()
        {
            return None;
        }
        Some(self.vm_revision)
    }

    fn desktop_menu_action(
        &mut self,
        action: LauncherAction,
    ) -> crate::desktop_wire::Reply<'static> {
        use crate::desktop_wire::Reply;
        let Some(menu) = &mut self.desktop.launcher else {
            return Reply::Unavailable;
        };
        let program = menu.apply(action).and_then(LaunchRequest::desktop_program);
        if !menu.visible() {
            self.desktop.launcher = None;
        }
        if let Some(program) = program {
            if !self
                .desktop
                .authority
                .as_ref()
                .is_some_and(|authority| authority.start(program))
            {
                return Reply::Unavailable;
            }
        }
        Reply::Applied
    }

    fn open_desktop_menu(
        &mut self,
        admission: &impl crate::allocation::Reservations,
    ) -> Result<(), String> {
        let buttons = self.desktop.buttons | self.desktop.menu_buttons;
        let launcher = crate::launcher::Launcher::remote(admission).map_err(|_| String::new())?;
        let prompt = self.desktop.prompt.take();
        self.release_desktop_input()?;
        self.desktop.prompt = prompt;
        self.desktop.menu_buttons = buttons;
        self.bump_vm_revision()?;
        self.desktop.launcher = Some(launcher);
        Ok(())
    }

    fn desktop_menu_key(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        code: u16,
        down: bool,
    ) -> Result<Option<crate::desktop_wire::Reply<'static>>, String> {
        use crate::desktop::Seat;
        use crate::desktop_wire::Reply;
        let key = u32::from(code);
        if Seat::held(&self.desktop.menu_keys, key) {
            Seat::set(&mut self.desktop.menu_keys, key, down);
            return Ok(Some(Reply::Applied));
        }
        if self.viewer_asking()
            || (down && code == 65 && self.desktop.launcher.is_none() && self.agent_capture_enabled)
        {
            if !self.viewer_asking() {
                let buttons = self.desktop.buttons | self.desktop.menu_buttons;
                let held = self.desktop.remote_keys;
                let prompt = self.desktop.prompt.take();
                self.release_desktop_input()?;
                self.desktop.menu_buttons = buttons;
                self.desktop.menu_keys = held;
                self.bump_vm_revision()?;
                self.desktop.prompt = prompt;
                self.desktop
                    .prompt
                    .get_or_insert_with(crate::screenshot::Prompt::new)
                    .paused = false;
            } else if down {
                let held = |k| Seat::held(&self.desktop.menu_keys, k);
                let shift = held(42) || held(54);
                let ctrl = held(29) || held(97);
                let alt = held(56) || held(100);
                let meta = held(125) || held(126);
                if code == 65 {
                    self.prompt_action(ScreenshotAction::Pause)?;
                } else if ctrl && code == 46 {
                    self.prompt_action(ScreenshotAction::CopyAnswer)?;
                } else if code == 1 || (ctrl && code == 34) {
                    self.desktop.prompt = None;
                } else if !ctrl && !alt && !meta {
                    if let Some(action) = crate::input::prompt_action(code, shift) {
                        self.prompt_action(action)?;
                    }
                }
            }
            Seat::set(&mut self.desktop.menu_keys, key, down);
            return Ok(Some(Reply::Applied));
        }
        if !down || code >= 256 || (self.desktop.launcher.is_none() && code != 66) {
            return Ok(None);
        }
        if self.desktop.launcher.is_none() {
            self.open_desktop_menu(admission)?;
        } else {
            Seat::set(&mut self.desktop.menu_keys, key, true);
            match code {
                2..=10 => {
                    self.desktop.launcher = None;
                    self.switch_workspace((code - 1) as u8)?;
                }
                105 | 106 => {
                    self.desktop.launcher = None;
                    self.command(Command::Focus(if code == 105 {
                        Direction::Left
                    } else {
                        Direction::Right
                    }))?;
                }
                _ => {
                    let action = match code {
                        1 | 66 => Some(LauncherAction::Close),
                        28 | 96 => Some(LauncherAction::Activate),
                        108 => Some(LauncherAction::Next),
                        103 => Some(LauncherAction::Previous),
                        14 => Some(LauncherAction::Backspace),
                        _ => crate::input::launcher_character(code).map(LauncherAction::Insert),
                    };
                    if let Some(action) = action {
                        return Ok(Some(self.desktop_menu_action(action)));
                    }
                }
            }
        }
        Seat::set(&mut self.desktop.menu_keys, key, true);
        Ok(Some(Reply::Applied))
    }

    fn desktop_key(&mut self, code: u16, down: bool) -> Result<(), String> {
        use crate::keyboard::{KeyState, MOD_CAPS, MOD_NUM};
        let key = u32::from(code);
        let old = crate::desktop::Seat::held(&self.desktop.remote_keys, key);
        if code == 0 || code >= 256 || down == old {
            return Ok(());
        }
        crate::desktop::Seat::set(&mut self.desktop.remote_keys, key, down);
        let state = if down {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        if !crate::desktop::Seat::held(&self.desktop.physical_keys, key) {
            let input = KeyInput {
                time: self.desktop.time(),
                key,
                state,
            };
            if let Some(event) = self.keyboard.key(input)? {
                self.publish_keyboard_event(event);
            }
        }
        if down {
            self.desktop.locks ^= match code {
                58 => MOD_CAPS,
                69 => MOD_NUM,
                _ => 0,
            };
        }
        if let Some(event) = self.keyboard.modifiers(self.desktop.modifiers())? {
            self.publish_keyboard_event(event);
        }
        Ok(())
    }

    fn physical_pointer(&mut self, buttons: &[PointerButtonInput]) -> Result<(), String> {
        if self.desktop.buttons != 0 {
            self.desktop_pointer_buttons(0, PointerScroll::default())?;
        }
        for b in buttons {
            if let Some(i) = b.button.checked_sub(272).filter(|i| *i < 3) {
                let bit = 1 << i;
                if b.state == PointerButtonState::Pressed {
                    self.desktop.physical_buttons |= bit;
                } else {
                    self.desktop.physical_buttons &= !bit;
                }
            }
        }
        Ok(())
    }

    /// Reports a new left press that no client owned.
    fn desktop_pointer_buttons(
        &mut self,
        buttons: u8,
        scroll: PointerScroll,
    ) -> Result<bool, String> {
        let time = self.desktop.time();
        let mut transitions = [PointerButtonInput {
            time,
            button: 0,
            state: PointerButtonState::Released,
        }; 3];
        let mut count = 0;
        for bit in 0..3u32 {
            if (self.desktop.buttons ^ buttons) & (1 << bit) == 0 {
                continue;
            }
            let transition = transitions.get_mut(count).ok_or("desktop buttons")?;
            transition.button = 272 + bit;
            transition.state = if buttons & (1 << bit) == 0 {
                PointerButtonState::Released
            } else {
                PointerButtonState::Pressed
            };
            count += 1;
        }
        let (hover, grab) =
            if buttons == 0 && self.desktop.buttons != 0 && !self.desktop_available() {
                let focus = self.pointer.snapshot().focus;
                (
                    None,
                    focus.filter(|t| Some(t.surface) == self.pointer.grab_surface()),
                )
            } else {
                self.pointer_targets()
            };
        let changes = transitions.get(..count).ok_or("desktop buttons")?;
        let frames = self
            .pointer
            .frame(time, hover, grab, changes, scroll, |_| false)?;
        let free_left_press = changes.iter().zip(&frames.owners).any(|(change, owner)| {
            change.button == POINTER_BUTTON_LEFT
                && change.state == PointerButtonState::Pressed
                && *owner == PressOwner::Free
        });
        self.desktop.buttons = buttons;
        self.publish_pointer(frames.frames);
        Ok(free_left_press)
    }

    fn release_viewer_controls(&mut self) -> Result<(), String> {
        let prompt = self.desktop.prompt.take();
        self.release_desktop_input()?;
        if self.desktop_session_valid() {
            self.desktop.prompt = prompt;
        }
        Ok(())
    }

    fn release_desktop_input(&mut self) -> Result<(), String> {
        self.desktop.prompt = None;
        self.desktop.launcher = None;
        self.desktop.menu_keys = [0; 4];
        self.desktop.menu_buttons = 0;
        for code in 1..256u16 {
            if crate::desktop::Seat::held(&self.desktop.remote_keys, u32::from(code)) {
                self.desktop_key(code, false)?;
            }
        }
        if self.desktop.locks != 0 {
            self.desktop.locks = 0;
            if let Some(event) = self.keyboard.modifiers(self.desktop.modifiers())? {
                self.publish_keyboard_event(event);
            }
        }
        if self.desktop.buttons != 0 {
            self.desktop_pointer_buttons(0, PointerScroll::default())?;
        }
        Ok(())
    }

    pub(crate) fn desktop_input(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        req: crate::desktop_wire::Request<'_>,
    ) -> Result<crate::desktop_wire::Reply<'static>, String> {
        use crate::desktop_wire::{Reply, Request};
        if req == Request::ReleaseAll {
            self.release_viewer_controls()?;
            return Ok(Reply::Applied);
        }
        if !self.desktop_available() {
            return Ok(Reply::Unavailable);
        }
        self.refresh_focus()?;
        if let Request::Key { code, down } = req {
            if let Some(reply) = self.desktop_menu_key(admission, code, down)? {
                return Ok(reply);
            }
        }
        match req {
            Request::Key { code, down }
                if (1..256).contains(&code)
                    && (self.keyboard_target().is_some()
                        || (!down
                            && crate::desktop::Seat::held(
                                &self.desktop.remote_keys,
                                u32::from(code),
                            ))) =>
            {
                self.desktop_key(code, down)?
            }
            Request::Pointer { at, .. } | Request::Scroll { at, .. } => {
                let crate::output::OutputDimensions {
                    width: w,
                    height: h,
                } = self.desktop_dimensions();
                if !crate::desktop::geometry(w, h, self.desktop.geometry_epoch).is_some_and(
                    |(width, height, id)| id == at.output && at.x < width && at.y < height,
                ) {
                    return Ok(Reply::StaleOutput);
                }
                if self.desktop.physical_buttons != 0 || self.dragging.is_some() {
                    return Ok(Reply::Unavailable);
                }
                if self.viewer_asking()
                    || self.desktop.launcher.is_some()
                    || self.desktop.menu_buttons != 0
                {
                    if let Request::Pointer { buttons, .. } = req {
                        let pressed = buttons & !self.desktop.menu_buttons & 1 != 0;
                        self.desktop.menu_buttons = buttons;
                        if pressed {
                            let action = self.desktop.launcher.as_ref().and_then(|menu| {
                                menu.press_at(usize::from(at.x), usize::from(at.y), w, h)
                            });
                            if let Some(action) = action {
                                return Ok(self.desktop_menu_action(action));
                            }
                        }
                    }
                    return Ok(Reply::Applied);
                }
                let x = Fraction {
                    numerator: u32::from(at.x),
                    denominator: w as u32,
                };
                let y = Fraction {
                    numerator: u32::from(at.y),
                    denominator: h as u32,
                };
                self.scene.place_pointer(x, y, w, h);
                if self.pointer.grab_surface().is_none() {
                    if let Some(key) = self.scene.hover_focus_at_pointer(w, h) {
                        self.focus_surface(key)?;
                    }
                }
                let (buttons, scroll) = match req {
                    Request::Pointer { buttons, .. } => (buttons, PointerScroll::default()),
                    Request::Scroll { x, y, .. } => (
                        self.desktop.buttons,
                        PointerScroll {
                            horizontal: i32::from(x),
                            vertical: -i32::from(y),
                        },
                    ),
                    _ => return Ok(Reply::Unavailable),
                };
                if self.desktop_pointer_buttons(buttons, scroll)? && self.scene.launcher_pressed() {
                    self.open_desktop_menu(admission)?;
                }
                self.settle_cursor();
                if !self.scene.locked() {
                    self.repaint()?;
                }
            }
            Request::PrepareText => {
                return Ok(self
                    .desktop_snapshot()
                    .map_or(Reply::Unavailable, Reply::Revision))
            }
            Request::WriteText { revision, text } => {
                if self.desktop_snapshot() != Some(revision) {
                    return Ok(Reply::Unavailable);
                }
                let Some(focus) = self.keyboard_target() else {
                    return Ok(Reply::Unavailable);
                };
                let bytes = crate::allocation::copy_vec(admission, text.as_bytes())
                    .map_err(|_| String::new())?;
                self.own_selection(
                    bytes,
                    OwnedKind::Text,
                    &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"],
                    Some(focus.client),
                )?;
            }
            _ => return Ok(Reply::Unavailable),
        }
        Ok(Reply::Applied)
    }

    pub fn keyboard_snapshot(&self) -> KeyboardSnapshot {
        self.keyboard.snapshot()
    }

    pub fn pointer_snapshot(&self) -> PointerSnapshot {
        self.pointer.snapshot()
    }

    pub fn layout_snapshot(&self) -> Arc<BTreeMap<SurfaceKey, ViewLayout>> {
        Arc::clone(&self.layout)
    }

    /// Everything the control channel reports, sampled here so that one
    /// answer describes one instant.
    ///
    /// The parent of each window is added on the way out. It lives here rather
    /// than in the scene because the relationships do — the scene knows how
    /// windows are arranged and this knows which of them are family — and the
    /// whole snapshot is still taken under one lock, so the two halves cannot
    /// describe different instants.
    pub fn control_snapshot(&self) -> ControlSnapshot {
        let mut snapshot = self.scene.control_snapshot(
            self.desktop_dimensions().width,
            self.desktop_dimensions().height,
        );
        for window in &mut snapshot.windows {
            // A parent that has no handle has never taken pixels, which for a
            // retained relationship cannot happen — every insert filters on
            // `is_mapped`. Reported as absent rather than invented, on the
            // same rule the snapshot follows everywhere else.
            window.parent = self
                .toplevel_parent(window.key)
                .and_then(|parent| self.scene.handle(parent));
        }
        // The card, which no window record shows, with whether it would take
        // a key now: an oracle presses only once it says so.
        snapshot.open_with = self.scene.open_with_report(Instant::now());
        snapshot
    }

    /// The `dmabuf` report's records, one per window `control_snapshot`
    /// lists: whether the window's own surface shows a client dmabuf, its
    /// landed copy's middle pixel, and the client's held commits and run of
    /// expired fences. Sampled under the one lock, as the layout is.
    pub fn dmabuf_windows(
        &self,
    ) -> impl ExactSizeIterator<Item = crate::control::DmabufWindow> + '_ {
        let dimensions = self.desktop_dimensions();
        self.scene
            .control_snapshot(dimensions.width, dimensions.height)
            .windows
            .into_iter()
            .map(move |window| {
                let surface = self.scene.surface(window.key);
                let dmabuf = surface.is_some_and(|surface| surface.is_dmabuf());
                crate::control::DmabufWindow {
                    handle: window.handle,
                    held: self
                        .held
                        .iter()
                        .filter(|held| held.client == window.key.client)
                        .count(),
                    expiries: self
                        .fence_expiries
                        .get(&window.key.client)
                        .copied()
                        .unwrap_or(0),
                    dmabuf,
                    pixel: surface.filter(|_| dmabuf).and_then(middle_pixel),
                    app_id: window.app_id,
                }
            })
    }

    #[cfg(test)]
    pub fn surface_size(&self, key: SurfaceKey) -> Option<(usize, usize)> {
        self.scene.surface_size(key)
    }

    #[cfg(test)]
    pub fn cursor_image(&self) -> Option<(i64, i64, usize, usize)> {
        self.scene.cursor_image()
    }

    #[cfg(test)]
    pub fn cursor_is_hidden(&self) -> bool {
        self.scene.cursor_is_hidden()
    }

    pub fn subscribe(&mut self, id: u64) -> Result<LayoutSubscription, String> {
        if self.subscribers.contains_key(&id) {
            return Err(format!("layout subscriber {id} already exists"));
        }
        let (wake, receiver) = mpsc::sync_channel(1);
        wake.try_send(())
            .map_err(|_| "new layout subscription could not be primed".to_string())?;
        self.subscribers.insert(
            id,
            LayoutSubscriber {
                wake: wake.clone(),
                last_callback_batch: None,
            },
        );
        Ok(LayoutSubscription {
            receiver,
            stop: SubscriptionStop {
                wake,
                stopped: Arc::new(AtomicBool::new(false)),
            },
        })
    }

    pub fn unsubscribe(&mut self, id: u64) {
        self.subscribers.remove(&id);
        self.paced_callbacks.remove(&id);
        self.paced_in_transit.remove(&id);
        self.close_requests.remove(&id);
    }

    #[cfg(test)]
    pub fn subscribe_keyboard(&mut self, id: u64) -> Result<KeyboardSubscription, String> {
        self.subscribe_keyboard_with_activity(id, Arc::new(AtomicBool::new(true)))
    }

    #[cfg(test)]
    pub fn subscribe_keyboard_with_activity(
        &mut self,
        id: u64,
        keyboard_active: Arc<AtomicBool>,
    ) -> Result<KeyboardSubscription, String> {
        self.subscribe_input_with_activity(id, keyboard_active, Arc::new(AtomicBool::new(false)))
    }

    #[cfg(test)]
    pub fn subscribe_input_with_activity(
        &mut self,
        id: u64,
        keyboard_active: Arc<AtomicBool>,
        pointer_active: Arc<AtomicBool>,
    ) -> Result<KeyboardSubscription, String> {
        self.subscribe_seat_with_activity(
            id,
            keyboard_active,
            pointer_active,
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub fn subscribe_seat_with_activity(
        &mut self,
        id: u64,
        keyboard_active: Arc<AtomicBool>,
        pointer_active: Arc<AtomicBool>,
        data_device_active: Arc<AtomicBool>,
    ) -> Result<KeyboardSubscription, String> {
        if self.keyboard_subscribers.contains_key(&id) {
            return Err(format!("keyboard subscriber {id} already exists"));
        }
        let (sender, receiver) = mpsc::sync_channel(MAX_PENDING_KEYBOARD_DELIVERIES);
        let sender = KeyboardSender {
            channel: Arc::new(Mutex::new(KeyboardChannel::Open(sender))),
            keyboard_active,
            pointer_active,
            data_device_active,
        };
        self.keyboard_subscribers.insert(id, sender.clone());
        Ok(KeyboardSubscription {
            receiver,
            stop: KeyboardSubscriptionStop {
                stopped: Arc::new(AtomicBool::new(false)),
                sender,
            },
        })
    }

    /// Lend the runtime a client's popup registrations for the life of the
    /// connection. Replacing an existing handle is not an error, though no
    /// road reaches it: client ids are handed out by a counter that never
    /// repeats, so a second lend under one id would be a bug elsewhere rather
    /// than a reconnection.
    pub fn register_popups(&mut self, id: u64, popups: PopupRegistrations) {
        self.popup_registrations.insert(id, popups);
    }

    pub fn unregister_popups(&mut self, id: u64) {
        self.popup_registrations.remove(&id);
    }

    pub fn export_foreign_toplevel(
        &mut self,
        surface: SurfaceKey,
        handle: String,
    ) -> Result<(), String> {
        if self.foreign_exports.contains_key(&handle) {
            return Err("xdg-foreign handle collision".to_string());
        }
        self.foreign_exports.insert(
            handle,
            ForeignExport {
                surface,
                imports: BTreeSet::new(),
            },
        );
        Ok(())
    }

    pub fn import_foreign_toplevel(
        &mut self,
        identity: ForeignImportIdentity,
        handle: &str,
    ) -> Result<bool, String> {
        if self.foreign_imports.contains_key(&identity) {
            return Err(format!(
                "xdg-foreign import {}:{} generation {} is already registered",
                identity.client, identity.object, identity.generation
            ));
        }
        let Some(export) = self.foreign_exports.get_mut(handle) else {
            return Ok(false);
        };
        export.imports.insert(identity);
        self.foreign_imports.insert(identity, handle.to_string());
        Ok(true)
    }

    pub fn destroy_foreign_import(&mut self, identity: ForeignImportIdentity) {
        let Some(handle) = self.foreign_imports.remove(&identity) else {
            return;
        };
        if let Some(export) = self.foreign_exports.get_mut(&handle) {
            export.imports.remove(&identity);
        }
        self.toplevel_parents.retain(|_, relation| {
            !matches!(
                &relation.source,
                ToplevelParentSource::Foreign(current) if *current == identity
            )
        });
    }

    pub fn destroy_foreign_export(&mut self, handle: &str) {
        let (imports, dialogs) = self.invalidate_foreign_exports(&[handle.to_string()]);
        self.queue_foreign_destroyed(imports);
        self.queue_portal_standalone(dialogs);
    }

    pub fn foreign_import_is_live(&self, identity: ForeignImportIdentity) -> bool {
        self.foreign_imports.contains_key(&identity)
    }

    pub fn set_local_parent(
        &mut self,
        child: SurfaceKey,
        parent: Option<SurfaceKey>,
    ) -> Result<Option<SurfaceKey>, ToplevelParentError> {
        self.set_toplevel_parent(child, parent, ToplevelParentSource::Local)
    }

    pub fn set_foreign_parent(
        &mut self,
        identity: ForeignImportIdentity,
        child: SurfaceKey,
    ) -> Result<Option<SurfaceKey>, ToplevelParentError> {
        let parent = self
            .foreign_imports
            .get(&identity)
            .and_then(|handle| self.foreign_exports.get(handle))
            .map(|export| export.surface);
        let Some(parent) = parent else {
            return Ok(None);
        };
        self.set_toplevel_parent(child, Some(parent), ToplevelParentSource::Foreign(identity))
    }

    /// Associate one portal-owned toplevel with the mapped toplevel named by
    /// an xdg-foreign handle. The handle remains the revocation identity: if
    /// its export is destroyed, only relationships established through that
    /// exact handle are removed.
    pub fn set_portal_parent(
        &mut self,
        child: SurfaceKey,
        handle: &str,
        manager: PortalManagerIdentity,
        revision: u64,
    ) -> Result<Option<SurfaceKey>, ToplevelParentError> {
        let parent = self
            .foreign_exports
            .get(handle)
            .map(|export| export.surface)
            .filter(|parent| self.scene.is_mapped(*parent));
        if parent.is_some_and(|parent| self.parent_would_cycle(child, parent)) {
            return Err(ToplevelParentError::InvalidParent);
        }
        let source = ToplevelParentSource::Portal {
            handle: handle.to_string(),
            manager,
            revision,
        };
        match parent {
            Some(parent) => {
                self.toplevel_parents
                    .insert(child, ToplevelParent { source, parent });
            }
            None => {
                self.toplevel_parents.remove(&child);
            }
        }
        self.portal_dialogs.insert(child, PortalDialog { manager });
        self.dragging = None;
        let layout_changed = self.scene.set_portal_dialog(child, parent);
        self.settle(layout_changed)
            .map_err(ToplevelParentError::Failed)?;
        Ok(parent)
    }

    /// Remove only a relationship installed through the portal manager. A
    /// later ordinary or imported parent request replaces that relationship;
    /// dismissing stale portal state must not erase the replacement.
    pub fn dismiss_portal_dialog(
        &mut self,
        child: SurfaceKey,
        manager: PortalManagerIdentity,
    ) -> Result<bool, String> {
        if !self
            .portal_dialogs
            .get(&child)
            .is_some_and(|dialog| dialog.manager == manager)
        {
            return Ok(false);
        }
        self.portal_dialogs.remove(&child);
        if self.toplevel_parents.get(&child).is_some_and(|relation| {
            matches!(
                &relation.source,
                ToplevelParentSource::Portal { manager: current, .. }
                    if *current == manager
            )
        }) {
            self.toplevel_parents.remove(&child);
        }
        let parent = self.toplevel_parent(child);
        let layout_changed = self.scene.clear_portal_dialog(child, parent);
        self.settle(layout_changed)?;
        Ok(true)
    }

    pub fn destroy_portal_manager(&mut self, manager: PortalManagerIdentity) -> Result<(), String> {
        self.toplevel_parents.retain(|_, relation| {
            !matches!(
                &relation.source,
                ToplevelParentSource::Portal { manager: current, .. }
                    if *current == manager
            )
        });
        let children: Vec<SurfaceKey> = self
            .portal_dialogs
            .iter()
            .filter_map(|(child, dialog)| (dialog.manager == manager).then_some(*child))
            .collect();
        let mut layout_changed = false;
        for child in children {
            self.portal_dialogs.remove(&child);
            let parent = self.toplevel_parent(child);
            layout_changed |= self.scene.clear_portal_dialog(child, parent);
        }
        self.settle(layout_changed)
    }

    fn set_toplevel_parent(
        &mut self,
        child: SurfaceKey,
        parent: Option<SurfaceKey>,
        source: ToplevelParentSource,
    ) -> Result<Option<SurfaceKey>, ToplevelParentError> {
        // xdg_toplevel.set_parent defines an unmapped parent as NULL. This
        // also replaces any relationship established through the other
        // protocol, so normalization happens before the shared map is edited.
        let parent = parent.filter(|parent| self.scene.is_mapped(*parent));
        if parent.is_some_and(|parent| self.parent_would_cycle(child, parent)) {
            return Err(ToplevelParentError::InvalidParent);
        }
        let Some(parent) = parent else {
            self.toplevel_parents.remove(&child);
            return Ok(None);
        };
        self.toplevel_parents
            .insert(child, ToplevelParent { source, parent });
        let layout_changed = self.scene.place_toplevel(child, parent);
        self.settle(layout_changed)
            .map_err(ToplevelParentError::Failed)?;
        Ok(Some(parent))
    }

    fn parent_would_cycle(&self, child: SurfaceKey, parent: SurfaceKey) -> bool {
        let mut at = parent;
        for _ in 0..=self.toplevel_parents.len() {
            if at == child {
                return true;
            }
            let Some(relation) = self.toplevel_parents.get(&at) else {
                return false;
            };
            at = relation.parent;
        }
        true
    }

    /// The ancestor at the top of a window's parent chain, or the window
    /// itself when it has none.
    ///
    /// What an addressed `send` names when it refuses: the immediate parent
    /// of a child two deep is refused for the same reason the child was, so
    /// naming it hands the caller a second dead end. Bounded by the retained
    /// relationship count, which `parent_would_cycle` already keeps acyclic —
    /// the bound is belt to that brace, since a cycle here would hang the
    /// compositor's control thread rather than answer.
    fn family_root(&self, key: SurfaceKey) -> SurfaceKey {
        let mut at = key;
        for _ in 0..=self.toplevel_parents.len() {
            let Some(parent) = self.toplevel_parent(at) else {
                return at;
            };
            at = parent;
        }
        at
    }

    fn toplevel_parent(&self, child: SurfaceKey) -> Option<SurfaceKey> {
        self.toplevel_parents
            .get(&child)
            .map(|relation| relation.parent)
    }

    #[cfg(test)]
    pub fn effective_toplevel_parent(&self, child: SurfaceKey) -> Option<SurfaceKey> {
        self.toplevel_parent(child)
    }

    /// Follow mapped children until the highest constrained descendant. A
    /// parent can have multiple auxiliary windows; their mutual order is not
    /// specified, while every one must remain above the ancestor they share.
    fn topmost_parented(&self, key: SurfaceKey) -> SurfaceKey {
        let mut at = key;
        for _ in 0..=self.toplevel_parents.len() {
            let Some(child) = self.toplevel_parents.iter().find_map(|(child, relation)| {
                (relation.parent == at
                    && self.scene.is_mapped(*child)
                    && self.scene.toplevels_overlap_in_group(at, *child))
                .then_some(*child)
            }) else {
                return at;
            };
            at = child;
        }
        at
    }

    fn enforce_parent_focus(&mut self) -> bool {
        let Some(focused) = self.scene.focused() else {
            return false;
        };
        let topmost = self.topmost_parented(focused);
        topmost != focused && self.scene.focus_key(topmost)
    }

    /// A layout operation may move either side of a relationship. Keep the
    /// family on one workspace, while leaving ordinary within-workspace tiling
    /// gestures alone; split tiles do not overlap, and grouped overlap is
    /// governed by the focus constraint below.
    fn enforce_parent_layout(&mut self) -> bool {
        let mut children = BTreeMap::<SurfaceKey, Vec<SurfaceKey>>::new();
        for (child, relation) in &self.toplevel_parents {
            children.entry(relation.parent).or_default().push(*child);
        }
        let mut pending: Vec<SurfaceKey> = children
            .keys()
            .filter(|parent| !self.toplevel_parents.contains_key(parent))
            .copied()
            .collect();
        let mut changed = false;
        // Child-key order is not ancestry order. Walk the cycle-free forest
        // from roots to leaves so a moving parent settles before its child.
        // Each relationship enters `pending` once, keeping repair linear in
        // retained relationship count apart from the bounded map lookups.
        while let Some(parent) = pending.pop() {
            let Some(direct) = children.remove(&parent) else {
                continue;
            };
            for child in direct {
                if self.scene.is_mapped(child)
                    && self.scene.is_mapped(parent)
                    && !self.scene.toplevels_share_workspace(child, parent)
                {
                    changed |= self.scene.place_toplevel(child, parent);
                }
                pending.push(child);
            }
        }
        changed | self.enforce_parent_focus()
    }

    /// Apply xdg-shell's unmapping rule before the scene forgets `surface`:
    /// the surface loses its own parent, while each child inherits that parent
    /// once. Remapping cannot recreate either discarded edge.
    fn reparent_around_unmap(&mut self, surface: SurfaceKey) -> Vec<(SurfaceKey, SurfaceKey)> {
        let removed = self.toplevel_parents.remove(&surface);
        let inherited = removed
            .as_ref()
            .map(|relation| relation.parent)
            .filter(|parent| self.scene.is_mapped(*parent));
        let mut portal_notices = Vec::new();
        if let Some(ToplevelParent {
            source:
                ToplevelParentSource::Portal {
                    manager, revision, ..
                },
            ..
        }) = removed
        {
            portal_notices.push(PortalDialogNotice {
                manager,
                surface: surface.object,
                revision,
            });
        }
        let children: Vec<SurfaceKey> = self
            .toplevel_parents
            .iter()
            .filter_map(|(child, relation)| (relation.parent == surface).then_some(*child))
            .collect();
        let mut reparented = Vec::new();
        for child in children {
            let Some(parent) = inherited else {
                if let Some(ToplevelParent {
                    source:
                        ToplevelParentSource::Portal {
                            manager, revision, ..
                        },
                    ..
                }) = self.toplevel_parents.remove(&child)
                {
                    portal_notices.push(PortalDialogNotice {
                        manager,
                        surface: child.object,
                        revision,
                    });
                }
                continue;
            };
            if let Some(relation) = self.toplevel_parents.get_mut(&child) {
                relation.parent = parent;
                reparented.push((child, parent));
            }
        }
        self.queue_portal_standalone(portal_notices);
        reparented
    }

    fn reparent_around_client(&mut self, client: u64) -> Vec<(SurfaceKey, SurfaceKey)> {
        let snapshot = self.toplevel_parents.clone();
        let mut next = BTreeMap::new();
        let mut reparented = Vec::new();
        let mut portal_notices = Vec::new();
        for (child, mut relation) in snapshot
            .iter()
            .map(|(child, relation)| (*child, relation.clone()))
        {
            if child.client == client {
                continue;
            }
            let mut parent = relation.parent;
            for _ in 0..=snapshot.len() {
                if parent.client != client {
                    break;
                }
                let Some(ancestor) = snapshot.get(&parent) else {
                    parent = relation.parent;
                    break;
                };
                parent = ancestor.parent;
            }
            if parent.client == client || !self.scene.is_mapped(parent) {
                if let ToplevelParentSource::Portal {
                    manager, revision, ..
                } = relation.source
                {
                    portal_notices.push(PortalDialogNotice {
                        manager,
                        surface: child.object,
                        revision,
                    });
                }
                continue;
            }
            if parent != relation.parent {
                relation.parent = parent;
                reparented.push((child, parent));
            }
            next.insert(child, relation);
        }
        self.toplevel_parents = next;
        self.queue_portal_standalone(portal_notices);
        reparented
    }

    fn queue_foreign_destroyed(&mut self, identities: Vec<ForeignImportIdentity>) {
        let mut by_client: BTreeMap<u64, Vec<ForeignImportIdentity>> = BTreeMap::new();
        for identity in identities {
            by_client.entry(identity.client).or_default().push(identity);
        }
        for (client, identities) in by_client {
            let Some(sender) = self.keyboard_subscribers.get(&client).cloned() else {
                continue;
            };
            match sender.try_send(KeyboardDelivery::ForeignDestroyed(identities)) {
                KeyboardQueueResult::Closed => {
                    self.keyboard_subscribers.remove(&client);
                }
                // Every import one runtime operation invalidates for this
                // client travels in one bounded delivery. A full queue still
                // drops its sender rather than losing a required lifecycle
                // event or blocking the revoking client on a peer socket.
                KeyboardQueueResult::Sent | KeyboardQueueResult::Overflowed => {}
            }
        }
    }

    fn queue_portal_standalone(&mut self, notices: Vec<PortalDialogNotice>) {
        let mut by_client: BTreeMap<u64, Vec<PortalDialogNotice>> = BTreeMap::new();
        for notice in notices {
            by_client
                .entry(notice.manager.client)
                .or_default()
                .push(notice);
        }
        for (client, notices) in by_client {
            let Some(sender) = self.keyboard_subscribers.get(&client).cloned() else {
                continue;
            };
            match sender.try_send(KeyboardDelivery::PortalDialogsStandalone(notices)) {
                KeyboardQueueResult::Closed => {
                    self.keyboard_subscribers.remove(&client);
                }
                KeyboardQueueResult::Sent | KeyboardQueueResult::Overflowed => {}
            }
        }
    }

    fn invalidate_foreign_exports(
        &mut self,
        handles: &[String],
    ) -> (Vec<ForeignImportIdentity>, Vec<PortalDialogNotice>) {
        let mut invalidated = BTreeSet::new();
        let mut invalidated_handles = BTreeSet::new();
        for handle in handles {
            let Some(export) = self.foreign_exports.remove(handle) else {
                continue;
            };
            invalidated_handles.insert(handle.clone());
            invalidated.extend(export.imports);
        }
        let mut notices = Vec::new();
        self.toplevel_parents
            .retain(|child, relation| match &relation.source {
                ToplevelParentSource::Foreign(identity) => !invalidated.contains(identity),
                ToplevelParentSource::Portal {
                    handle,
                    manager,
                    revision,
                } if invalidated_handles.contains(handle) => {
                    notices.push(PortalDialogNotice {
                        manager: *manager,
                        surface: child.object,
                        revision: *revision,
                    });
                    false
                }
                ToplevelParentSource::Portal { .. } => true,
                ToplevelParentSource::Local => true,
            });
        for identity in &invalidated {
            self.foreign_imports.remove(identity);
        }
        (invalidated.into_iter().collect(), notices)
    }

    fn forget_foreign_surface(&mut self, surface: SurfaceKey) {
        self.toplevel_parents.remove(&surface);
        let handles: Vec<String> = self
            .foreign_exports
            .iter()
            .filter(|(_, export)| export.surface == surface)
            .map(|(handle, _)| handle.clone())
            .collect();
        let (imports, dialogs) = self.invalidate_foreign_exports(&handles);
        self.queue_foreign_destroyed(imports);
        self.queue_portal_standalone(dialogs);
    }

    fn forget_foreign_client(&mut self, client: u64) {
        let imports: BTreeSet<ForeignImportIdentity> = self
            .foreign_imports
            .keys()
            .copied()
            .filter(|identity| identity.client == client)
            .collect();
        for identity in &imports {
            let Some(handle) = self.foreign_imports.remove(identity) else {
                continue;
            };
            if let Some(export) = self.foreign_exports.get_mut(&handle) {
                export.imports.remove(identity);
            }
        }
        self.toplevel_parents.retain(|child, relation| {
            child.client != client
                && !matches!(
                    &relation.source,
                    ToplevelParentSource::Foreign(identity) if imports.contains(identity)
                )
        });
        let handles: Vec<String> = self
            .foreign_exports
            .iter()
            .filter(|(_, export)| export.surface.client == client)
            .map(|(handle, _)| handle.clone())
            .collect();
        let (invalidated, dialogs) = self.invalidate_foreign_exports(&handles);
        self.queue_foreign_destroyed(invalidated);
        self.queue_portal_standalone(dialogs);
    }

    /// The clipboard visible to a client that currently owns keyboard focus.
    /// The boolean distinguishes an unfocused client from a focused one with
    /// an empty selection; `wl_data_device.selection(NULL)` is owed only in
    /// the latter case.
    pub fn selection_for_client(&self, id: u64) -> (bool, u64, Option<SelectionSource>) {
        let focused = self
            .keyboard
            .snapshot()
            .focus
            .is_some_and(|surface| surface.client == id);
        (
            focused,
            self.selection_revision,
            focused.then(|| self.selection.clone()).flatten(),
        )
    }

    fn queue_data_delivery(
        &mut self,
        client: u64,
        delivery: KeyboardDelivery,
    ) -> Result<bool, String> {
        let Some(sender) = self.keyboard_subscribers.get(&client).cloned() else {
            return Ok(false);
        };
        match sender.try_send(delivery) {
            KeyboardQueueResult::Sent => Ok(true),
            KeyboardQueueResult::Closed => {
                self.keyboard_subscribers.remove(&client);
                Ok(false)
            }
            KeyboardQueueResult::Overflowed => Ok(false),
        }
    }

    fn queue_transfer_delivery(&mut self, client: u64, delivery: KeyboardDelivery) -> bool {
        let Some(sender) = self.keyboard_subscribers.get(&client).cloned() else {
            return false;
        };
        match sender.try_send_transient(delivery) {
            KeyboardQueueResult::Sent => true,
            KeyboardQueueResult::Closed => {
                self.keyboard_subscribers.remove(&client);
                false
            }
            KeyboardQueueResult::Overflowed => false,
        }
    }

    fn next_selection_revision(&mut self) -> Result<u64, String> {
        self.invalidate_clipboard_hold();
        self.bump_vm_revision()?;
        self.selection_revision = self
            .selection_revision
            .checked_add(1)
            .ok_or_else(|| "selection revision exhausted".to_string())?;
        Ok(self.selection_revision)
    }

    fn queue_selection_update(
        &mut self,
        client: u64,
        update: SelectionUpdate,
    ) -> Result<(), String> {
        let Some(sender) = self.keyboard_subscribers.get(&client).cloned() else {
            return Ok(());
        };
        let result = sender.try_send_selection(KeyboardDelivery::Selection(update));
        match result {
            KeyboardQueueResult::Sent => Ok(()),
            KeyboardQueueResult::Closed => {
                self.keyboard_subscribers.remove(&client);
                Ok(())
            }
            // A client that stopped draining its socket may lose its own
            // clipboard update, but it must not take the shared input reader
            // down. Keyboard, pointer and popup delivery use the same rule.
            KeyboardQueueResult::Overflowed => Ok(()),
        }
    }

    fn queue_selection_for(&mut self, client: u64) -> Result<(), String> {
        let update = SelectionUpdate {
            revision: self.next_selection_revision()?,
            source: self.selection.clone(),
        };
        self.queue_selection_update(client, update)
    }

    fn queue_selection_focus_lost(&mut self, client: u64) -> Result<(), String> {
        let revision = self.next_selection_revision()?;
        let Some(sender) = self.keyboard_subscribers.get(&client).cloned() else {
            return Ok(());
        };
        let result = sender.try_send_selection(KeyboardDelivery::SelectionFocusLost(revision));
        match result {
            KeyboardQueueResult::Sent => Ok(()),
            KeyboardQueueResult::Closed => {
                self.keyboard_subscribers.remove(&client);
                Ok(())
            }
            KeyboardQueueResult::Overflowed => Ok(()),
        }
    }

    /// Replace the one-seat clipboard. Background clients are ignored: td
    /// does not retain the input serial ledger needed to prove the exact
    /// triggering event, so current keyboard ownership is the narrower
    /// authority it can enforce honestly.
    pub fn set_selection(
        &mut self,
        client: u64,
        source: Option<SelectionSource>,
    ) -> Result<Option<SelectionChange>, String> {
        let (focused, _, _) = self.selection_for_client(client);
        if !focused {
            return Ok(None);
        }
        let prior = std::mem::replace(&mut self.selection, source);
        self.owned_selection = None;
        let mut local_cancel = None;
        if let Some(prior) = prior {
            if prior.identity.client == client {
                local_cancel = Some(prior.identity);
            } else {
                self.queue_data_delivery(
                    prior.identity.client,
                    KeyboardDelivery::DataSourceCancelled(prior.identity),
                )?;
            }
        }
        let update = SelectionUpdate {
            revision: self.next_selection_revision()?,
            source: self.selection.clone(),
        };
        Ok(Some(SelectionChange {
            update,
            local_cancel,
        }))
    }

    fn bump_vm_revision(&mut self) -> Result<(), String> {
        self.vm_revision = self
            .vm_revision
            .checked_add(1)
            .ok_or("VM clipboard revision exhausted")?;
        Ok(())
    }

    /// The writer that serves every selection this compositor owns.
    pub(crate) fn clipboard_writer(
        &mut self,
        writer: Option<SyncSender<crate::vm_bridge::ClipboardWrite>>,
    ) {
        self.clipboard_writer = writer;
    }

    pub(crate) fn vm_snapshot(&self) -> Result<u64, &'static str> {
        if self.scene.private_screen()
            || self.resume_withholds()
            || self.keyboard.snapshot().focus.is_none()
        {
            return Err("guest has no ordinary keyboard focus");
        }
        Ok(self.vm_revision)
    }

    pub(crate) fn vm_check(&self, revision: u64) -> Result<(), &'static str> {
        if self.vm_snapshot()? != revision {
            return Err("guest focus, keyboard or selection changed; retry the explicit action");
        }
        Ok(())
    }

    pub(crate) fn vm_put(&mut self, revision: u64, bytes: Vec<u8>) -> Result<(), String> {
        self.vm_check(revision)?;
        crate::vm_wire::text(&bytes)?;
        if bytes.is_empty() {
            return Err("clipboard import needs nonempty text".into());
        }
        let focused = self
            .keyboard
            .snapshot()
            .focus
            .ok_or("no guest focus")?
            .client;
        self.own_selection(
            bytes,
            OwnedKind::Text,
            &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"],
            Some(focused),
        )
    }

    /// Replace the selection with bytes this compositor serves itself,
    /// cancelling the prior source, and tell the focused client, if any.
    fn own_selection(
        &mut self,
        bytes: Vec<u8>,
        kind: OwnedKind,
        mime_types: &[&str],
        focused: Option<u64>,
    ) -> Result<(), String> {
        // Nothing could serve it: refuse rather than take a selection no
        // paste can read.
        if self.clipboard_writer.is_none() {
            return Err("no clipboard writer".into());
        }
        if let Some(prior) = self.selection.take() {
            self.queue_data_delivery(
                prior.identity.client,
                KeyboardDelivery::DataSourceCancelled(prior.identity),
            )?;
        }
        let generation = self.next_selection_revision()?;
        // Client IDs start at one. Zero names only this compositor-owned source.
        let identity = DataSourceIdentity {
            client: 0,
            object: 0,
            generation,
        };
        self.owned_selection = Some(OwnedSelection {
            identity,
            bytes: Arc::new(bytes),
            kind,
        });
        self.selection = Some(SelectionSource {
            identity,
            mime_types: Arc::new(mime_types.iter().map(|mime| mime.to_string()).collect()),
        });
        let Some(focused) = focused else {
            return Ok(());
        };
        self.queue_selection_update(
            focused,
            SelectionUpdate {
                revision: generation,
                source: self.selection.clone(),
            },
        )
    }

    /// Print's picture as the selection, offered as `image/png` alone. It
    /// follows the physical key that chose it rather than a client's
    /// focus, so it is taken with no client focused too, and offered to
    /// the next one that is. `replaces` is the selection when the key was
    /// pressed: a client that copied or cleared something since, while the
    /// picture was encoding, keeps what it chose. An earlier screenshot is
    /// always replaced, so two copies in a row leave the second.
    pub(crate) fn own_png(
        &mut self,
        png: Vec<u8>,
        replaces: Option<DataSourceIdentity>,
    ) -> Result<(), String> {
        let current = self.selection.as_ref().map(|source| source.identity);
        let earlier_picture = self.owned_selection.as_ref().is_some_and(|owned| {
            owned.kind == OwnedKind::Picture && Some(owned.identity) == current
        });
        if current != replaces && !earlier_picture {
            return Err("the clipboard changed while encoding".into());
        }
        let focused = self.keyboard.snapshot().focus.map(|surface| surface.client);
        self.own_selection(png, OwnedKind::Picture, &["image/png"], focused)
    }

    #[cfg(test)]
    pub(crate) fn vm_get(
        &mut self,
        revision: u64,
        file: TransferEndpoint,
    ) -> Result<Option<Arc<Vec<u8>>>, &'static str> {
        self.clipboard_get(
            &crate::allocation::Alloc::new(usize::MAX),
            revision,
            file,
            false,
        )
    }

    pub(crate) fn clipboard_check(&self, revision: u64, desktop: bool) -> Result<(), &'static str> {
        if !desktop {
            return self.vm_check(revision);
        }
        let why = match self.desktop_snapshot() {
            Some(current) if current == revision => return Ok(()),
            Some(_) => "desktop selection changed",
            None => "no ordinary desktop focus",
        };
        Err(why)
    }

    pub(crate) fn clipboard_get(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        revision: u64,
        file: TransferEndpoint,
        desktop: bool,
    ) -> Result<Option<Arc<Vec<u8>>>, &'static str> {
        self.clipboard_check(revision, desktop)?;
        let source = self.selection.clone().ok_or("guest clipboard is empty")?;
        if let Some(owned) = &self.owned_selection {
            if owned.identity == source.identity {
                return match owned.kind {
                    OwnedKind::Text => Ok(Some(Arc::clone(&owned.bytes))),
                    OwnedKind::Picture => Err("guest selection is a picture, not text"),
                };
            }
        }
        let mime = [
            "text/plain;charset=utf-8",
            "text/plain;charset=UTF-8",
            "text/plain",
            "UTF8_STRING",
        ]
        .into_iter()
        .find(|mime| source.mime_types.iter().any(|value| value == mime))
        .ok_or("guest selection has no supported text MIME")?;
        if !self.queue_transfer_delivery(
            source.identity.client,
            KeyboardDelivery::DataSourceSend {
                source: source.identity,
                mime_type: crate::allocation::string_in(admission, mime).map_err(|_| "")?,
                file,
            },
        ) {
            return Err("guest clipboard source unavailable or busy");
        }
        Ok(None)
    }

    /// Clear a selection whose source object is going away. No cancellation
    /// is sent: destroying wl_data_source is the client giving that object up.
    pub fn clear_selection(
        &mut self,
        source: DataSourceIdentity,
        direct_client: Option<u64>,
    ) -> Result<Option<SelectionUpdate>, String> {
        if self.selection.as_ref().map(|current| current.identity) != Some(source) {
            return Ok(None);
        }
        self.selection = None;
        self.owned_selection = None;
        let focused = self.keyboard.snapshot().focus.map(|surface| surface.client);
        if let Some(client) = focused {
            let update = SelectionUpdate {
                revision: self.next_selection_revision()?,
                source: None,
            };
            if direct_client == Some(client) {
                return Ok(Some(update));
            }
            self.queue_selection_update(client, update)?;
        }
        Ok(None)
    }

    pub fn clear_client_selection(&mut self, client: u64) -> Result<(), String> {
        let Some(source) = self.selection.as_ref().map(|source| source.identity) else {
            return Ok(());
        };
        if source.client != client {
            return Ok(());
        }
        self.clear_selection(source, None).map(|_| ())
    }

    /// Hand the receiver's pipe end to the source client. The current
    /// selection is checked again here, after the destination's offer check,
    /// so a queued focus/selection event cannot leave a stale offer usable in
    /// the window before its seat worker processes that event.
    pub fn send_selection_data(
        &mut self,
        receiver: u64,
        source: DataSourceIdentity,
        mime_type: String,
        file: TransferEndpoint,
    ) -> Result<bool, String> {
        if self.selection.as_ref().map(|current| current.identity) != Some(source) {
            return Ok(false);
        }
        if self.keyboard.snapshot().focus.map(|surface| surface.client) != Some(receiver) {
            return Ok(false);
        }
        self.expire_clipboard_hold(std::time::Instant::now());
        if let Some(hold) = self
            .clipboard_control
            .as_mut()
            .and_then(|c| c.hold.as_mut())
        {
            if hold.receiver.client == receiver && hold.source == source {
                if matches!(hold.stage, ClipboardStage::Armed) {
                    hold.stage = ClipboardStage::Held { mime_type, file };
                    return Ok(true);
                }
                if matches!(hold.stage, ClipboardStage::Held { .. }) {
                    return Ok(false);
                }
            }
        }
        if let Some(owned) = &self.owned_selection {
            if owned.identity == source {
                return Ok(self.clipboard_writer.as_ref().is_some_and(|writer| {
                    writer
                        .try_send(crate::vm_bridge::ClipboardWrite {
                            file: file.into_file(),
                            bytes: Arc::clone(&owned.bytes),
                        })
                        .is_ok()
                }));
            }
        }
        Ok(self.queue_transfer_delivery(
            source.client,
            KeyboardDelivery::DataSourceSend {
                source,
                mime_type,
                file,
            },
        ))
    }

    /// Record that a menu is over, on the thread that decided it.
    ///
    /// Both acts, in `dismiss_popup`'s order and for its reasons: the configure
    /// state machine is reset, so a client that ignores the event and repaints
    /// earns `unconfigured_buffer` rather than its menu back, and the record is
    /// set so a chain check turns away a grab nested under it.
    ///
    /// Answers the xdg_popup this surface wears, which the caller carries to
    /// the client's seat thread — the event is addressed to that object, and by
    /// the time it is written the surface may wear another.
    ///
    /// The tracker is locked with the registrations RELEASED, which is a lock
    /// ordering requirement rather than a preference: `Client::dismiss_popup`
    /// reaches for a tracker and then these, so holding these while reaching
    /// for a tracker closes a cycle.
    fn record_dismissal(&mut self, key: SurfaceKey) -> Option<u32> {
        let registrations = self.popup_registrations.get(&key.client)?;
        let (popup, tracker) = registrations
            .lock()
            .ok()?
            .get(&key.object)
            .map(|entry| (entry.popup, Arc::clone(&entry.tracker)))?;
        if let Ok(mut tracker) = tracker.lock() {
            let _ = tracker.unmap();
        }
        let registrations = self.popup_registrations.get(&key.client)?;
        let mut registrations = registrations.lock().ok()?;
        let entry = registrations.get_mut(&key.object)?;
        if entry.popup != popup {
            return None;
        }
        entry.dismissed = true;
        Some(popup)
    }

    /// Whether td has recorded this menu as over. A surface with no
    /// registration answers FALSE rather than true: a runtime driven with no
    /// shell behind it has nothing recorded either way, and refusing there
    /// would leave every popup in the runtime's own tests unpaintable.
    fn popup_dismissed(&self, key: SurfaceKey) -> bool {
        let Some(registrations) = self.popup_registrations.get(&key.client) else {
            return false;
        };
        registrations.lock().map_or(true, |registrations| {
            registrations
                .get(&key.object)
                .is_some_and(|entry| entry.dismissed)
        })
    }

    pub fn unsubscribe_keyboard(&mut self, id: u64) {
        if let Some(sender) = self.keyboard_subscribers.remove(&id) {
            sender.close();
        }
        // A portal connection that ends withdraws its open-with request.
        if let Err(error) = self.withdraw_choice(|identity| identity.client == id) {
            eprintln!("td-compositor: open-with card: {error}");
        }
    }

    pub fn queue_keyboard_delete(&mut self, id: u64, object: u32) -> Result<bool, String> {
        let Some(sender) = self.keyboard_subscribers.get(&id).cloned() else {
            return Ok(false);
        };
        if !sender.keyboard_active.load(Ordering::Acquire)
            && !sender.pointer_active.load(Ordering::Acquire)
        {
            return Ok(false);
        }
        match sender.try_send(KeyboardDelivery::DeleteId(object)) {
            KeyboardQueueResult::Sent => Ok(true),
            KeyboardQueueResult::Closed => Ok(false),
            KeyboardQueueResult::Overflowed => Err(format!(
                "seat event queue overflowed before deleting object {object}"
            )),
        }
    }

    /// Ask a client's seat thread to take one menu down. Silent for a client
    /// that has none subscribed: nobody is left to tell, which is not this
    /// caller's failure.
    ///
    /// NOT gated on the seat being active, where `queue_keyboard_delete` is. A
    /// client owns menus whether or not it ever asked for a `wl_keyboard`, and
    /// an unheard `popup_done` leaves a menu its toolkit will never close.
    ///
    /// An OVERFLOWED queue is dropped rather than reported, which is
    /// `publish_pointer`'s rule and must be. This runs on the shared input
    /// thread: a report that fails takes the device reader down with it, and
    /// the reader is not restarted. `queue_keyboard_delete` returns its
    /// overflow as an error and can, because it runs on the one client's own
    /// dispatch thread and ends that connection alone. Here the same shape
    /// would let one client that has stopped reading its socket fill a bounded
    /// queue and kill the mouse for the whole session — reachable by holding a
    /// menu open and never reading, since nothing disconnects a client for
    /// overflow. A menu left untold is that client's own menu.
    fn queue_popup_done(&mut self, key: SurfaceKey, popup: u32) {
        let Some(sender) = self.keyboard_subscribers.get(&key.client).cloned() else {
            return;
        };
        let delivery = KeyboardDelivery::PopupDone {
            surface: key.object,
            popup,
        };
        if sender.try_send(delivery) == KeyboardQueueResult::Closed {
            self.keyboard_subscribers.remove(&key.client);
        }
    }

    /// Take a chain of grabbing menus down.
    ///
    /// The record and the PIXELS go here and now, so the menu leaves the
    /// screen and the operator has the keyboard back with the click rather
    /// than whenever each client's seat thread next runs. Only the TELLING is
    /// that thread's, because naming the xdg_popup an event goes to needs the
    /// client's own registrations; see `dismiss_from_seat`.
    ///
    /// A client may therefore see its menu gone before it hears why, and one
    /// that maps it back in that window gets a menu holding no grab, refused
    /// its next commit by the flag the event sets. `popup_done` is advice
    /// until the client acts on it, which is the protocol's own shape.
    ///
    /// Every failure is collected rather than returned at the first, for
    /// `pointer_report`'s reason: a chain half told is worse than a chain told
    /// with one error reported, and the grabs are already gone by then.
    fn dismiss_popups(&mut self, keys: &[SurfaceKey]) -> Result<(), String> {
        if keys.is_empty() {
            return Ok(());
        }
        let mut failures = Vec::new();
        let mut telling: Vec<SurfaceKey> = Vec::new();
        for key in keys {
            // Unkillable, and kept. `forget_popup` drops the grab of every
            // mapping that ends and every key here came off `popups_stacked`,
            // so one road or the other always covers this: the key's own unmap
            // below, or — when a parent precedes its own child, which stacking
            // order allows — the parent's cascade, since `drop_popups_of`
            // forgets each child rather than merely removing it. Review read
            // that second road as leaving the grab behind; it does not.
            //
            // It stays because this function's contract is that THESE grabs
            // end, and an invariant holding only as a consequence of another
            // module's unmap is one a later caller can break without ever
            // touching this file.
            self.scene.release_grab(*key);
            // Taken down without a commit of its client's: a step decided
            // for it before applies nothing.
            self.retire_surface(*key);
            // The CASCADE is the scene's answer rather than this caller's: a
            // menu taken down takes its submenus with it, and those are owed
            // the event just as much. Reversed because the scene answers a
            // parent before the children standing on it, and the protocol
            // destroys the children first.
            match self.unmap_popup(*key) {
                // The submenus standing on it, then IT — which is the split
                // the dispatch thread's own take-down makes for the same
                // reason. `unmap_popup` answers the cascade and not the popup
                // named, so a caller that forwarded only its answer would take
                // a menu off the screen and never tell the client whose menu
                // it was.
                Ok(dropped) => {
                    telling.extend(dropped.into_iter().rev());
                    telling.push(*key);
                }
                // Still told. The scene is mutated BEFORE the settle that
                // failed, so this menu is already off the screen; the error is
                // a paint that did not happen, and skipping the event on top
                // of it would leave the client holding a menu nobody can see
                // and no reason to destroy it.
                //
                // The CASCADE is unknown on this arm, and what that costs is
                // uneven: a grabbing submenu is named by the chain in its own
                // right and gets its turn below, while a non-grabbing one
                // reaches this list only through `dropped` and so is not told
                // at all. Recorded rather than fixed — reaching it would mean
                // asking the scene a second question after a failure that says
                // the scene is not answering — and unreachable by a client,
                // since it takes a framebuffer that has stopped settling.
                Err(error) => {
                    failures.push(error);
                    telling.push(*key);
                }
            }
        }
        // Unkillable for the same shape of reason: `unmap_popup` settles, and
        // a settle answers focus — and a menu whose unmap does NOT settle was
        // not drawn, which by `topmost_grab`'s bounds means it held no
        // keyboard and no answer was owed. That argument crosses two modules
        // and one of the bounds is a divergence td may revisit, so the answer
        // is made here rather than inherited.
        if let Err(error) = self.refresh_focus() {
            failures.push(error);
        }
        // DEDUPED, keeping the first mention. The chain arrives in stacking
        // order and td does not force that to agree with ancestry — a client
        // may map a sub-submenu before the submenu it hangs off — so a parent
        // can precede its own child here. Unmapping the parent then cascades
        // over the child and names it, and the child's own turn names it
        // again. Keeping the FIRST mention is what makes this right rather
        // than merely quiet: the cascade puts a child ahead of its parent, so
        // the surviving order is the one the protocol asks for even when the
        // order this was handed is not.
        let mut seen = BTreeSet::new();
        for key in telling {
            if !seen.insert(key) {
                continue;
            }
            // RECORDED here, and the ordering within this call does not
            // matter: a client re-maps a menu by committing, and every commit
            // path takes the runtime lock this call is already holding, so no
            // commit can land between the unmap above and this. What matters is
            // that the record is made HERE at all rather than by the client's
            // seat thread, which holds no such lock — review found td with it
            // there, leaving a gap a commit could paint a menu back through.
            //
            // No registration means no client to tell — a scene driven without
            // a shell, which the runtime's own tests are.
            let Some(popup) = self.record_dismissal(key) else {
                continue;
            };
            self.queue_popup_done(key, popup);
        }
        if failures.is_empty() {
            return Ok(());
        }
        Err(failures.join("; "))
    }

    pub fn wake_layout(&mut self, id: u64) {
        let disconnected = self.subscribers.get(&id).is_some_and(|subscriber| {
            matches!(
                subscriber.wake.try_send(()),
                Err(TrySendError::Disconnected(()))
            )
        });
        if disconnected {
            self.subscribers.remove(&id);
        }
    }

    /// Infallible, and typed so: an overlay publishes before its own paint, so
    /// a `?` here would return with the overlay changed, unpainted and NOT
    /// rolled back — the hazard folding it into the paint exists to avoid.
    fn refresh_layout(&mut self) -> bool {
        let next: BTreeMap<SurfaceKey, ViewLayout> = self
            .scene
            .views(
                self.desktop_dimensions().width,
                self.desktop_dimensions().height,
            )
            .into_iter()
            .map(|view| (view.key, view))
            .collect();
        if self.layout.as_ref() == &next {
            return false;
        }
        self.layout = Arc::new(next);
        true
    }

    fn publish_layout(&mut self) {
        self.subscribers
            .retain(|_, subscriber| match subscriber.wake.try_send(()) {
                Ok(()) | Err(TrySendError::Full(())) => true,
                Err(TrySendError::Disconnected(())) => false,
            });
    }

    fn publish_keyboard(&mut self, events: Vec<RoutedKeyboardEvent>) -> Result<(), String> {
        if events.iter().any(|event| {
            matches!(
                event.event,
                crate::keyboard::KeyboardEvent::Leave { .. }
                    | crate::keyboard::KeyboardEvent::Enter { .. }
            )
        }) {
            self.invalidate_clipboard_hold();
        }
        if !events.is_empty() {
            self.bump_vm_revision()?;
        }
        let leaving = events.iter().find_map(|event| match event.event {
            crate::keyboard::KeyboardEvent::Leave { surface } => Some(surface.client),
            _ => None,
        });
        let entering = events.iter().find_map(|event| match event.event {
            crate::keyboard::KeyboardEvent::Enter { surface, .. } => Some(surface.client),
            _ => None,
        });
        let client_changed = leaving != entering;
        let mut failures = Vec::new();
        for event in events {
            let transition = match event.event {
                crate::keyboard::KeyboardEvent::Leave { surface } if client_changed => {
                    Some((false, surface.client))
                }
                crate::keyboard::KeyboardEvent::Enter { surface, .. } if client_changed => {
                    Some((true, surface.client))
                }
                _ => None,
            };
            if let Some((true, client)) = transition {
                if let Err(error) = self.queue_selection_for(client) {
                    failures.push(error);
                }
            }
            self.publish_keyboard_event(event);
            if let Some((false, client)) = transition {
                if let Err(error) = self.queue_selection_focus_lost(client) {
                    failures.push(error);
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }

    fn publish_keyboard_event(&mut self, event: RoutedKeyboardEvent) {
        let client = event.event.surface().client;
        let result = self
            .keyboard_subscribers
            .get(&client)
            .map(|sender| sender.try_send_event(event));
        // Overflow remains registered so deletion cannot bypass queued events.
        if matches!(result, Some(KeyboardQueueResult::Closed)) {
            self.keyboard_subscribers.remove(&client);
        }
    }

    fn refresh_focus(&mut self) -> Result<(), String> {
        if let Some(compound) = self.compound_settle.as_mut() {
            compound.focus = true;
            return Ok(());
        }
        // No keyboard or pointer enter, leave or motion reaches a client
        // while a suspend's lock is owed; the lock refreshes focus itself.
        if self.resume_withholds() {
            return Ok(());
        }
        // Every step runs whatever the one before it did, as `settle`'s own
        // steps do and for its reason: the cursor settle below is OWED, so a
        // `?` above it loses the drop outright rather than deferring it. The
        // failures either half can report — a keyboard or pointer revision
        // exhausted — are exactly the moments a stale cursor would be least
        // explicable.
        if self.desktop.attached {
            let paused = !self.desktop_available();
            if paused && !self.desktop.paused {
                self.bump_vm_revision()?;
                self.release_viewer_controls()?;
            }
            self.desktop.paused = paused;
        }
        let mut failures = Vec::new();
        match self.keyboard.set_focus(self.keyboard_target()) {
            Ok(keyboard) => {
                if let Err(error) = self.publish_keyboard(keyboard) {
                    failures.push(error);
                }
            }
            Err(error) => failures.push(error),
        }
        let (hover, grab) = self.routed_pointer_targets();
        match self.pointer.refresh(hover, grab) {
            Ok(pointer) => self.publish_pointer(pointer),
            Err(error) => failures.push(error),
        }
        // Focus moves here with no pointer report to carry it: a window
        // closing under a stationary pointer, a workspace switch, a client
        // disconnecting. Painted rather than deferred because `settle` makes
        // its paint BEFORE this runs, and what would otherwise be left on
        // screen is a departed client's cursor.
        if self.settle_cursor() {
            if let Err(error) = self.repaint() {
                failures.push(error);
            }
            // Logged: an observer that went away fails nothing it did not ask.
            if let Err(error) = self.publish_application_cursor() {
                eprintln!("td-compositor: application cursor: {error}");
            }
        }
        if failures.is_empty() {
            return Ok(());
        }
        Err(failures.join("; "))
    }

    /// Where the keyboard points. The active portal dialog and its topmost
    /// grabbing popup own the seat before any application surface. Without a
    /// dialog, a grabbing menu takes it from the window underneath for as long
    /// as it holds one, which is the protocol's rule and not a preference:
    /// "the top most grabbing popup will always have keyboard focus".
    /// Everything else is the layout's focused tile.
    ///
    /// Popups are in no layout, so this is an OVERRIDE rather than a focus
    /// the layout could hold. `scene.focused()` keeps naming the window
    /// underneath throughout, which is what the menu closing falls back to
    /// with no second record to keep in step.
    ///
    /// The launcher and cheat sheet still stop keys at the input layer rather
    /// than moving this target. The portal dialog differs because it is a
    /// client surface owed keyboard enter/leave while it enforces modality.
    fn keyboard_target(&self) -> Option<SurfaceKey> {
        if self.scene.private_screen() && !self.desktop_available() {
            return None;
        }
        let size = self.desktop_dimensions();
        if let Some(dialog) = self.scene.portal_modal() {
            return self
                .scene
                .topmost_grab(size.width, size.height)
                .or(Some(dialog));
        }
        self.scene
            .topmost_grab(size.width, size.height)
            .or_else(|| self.scene.focused().map(|key| self.topmost_parented(key)))
    }

    /// Point the scene at the client the pointer model now focuses, so a
    /// cursor that client set is dropped the moment focus leaves it. Answers
    /// whether anything on screen changed.
    ///
    /// Called from BOTH places that focus is recomputed. A pointer report
    /// settles its own, since most reports change no focus and owe no paint;
    /// `refresh_focus` covers every change that arrives without one.
    fn settle_cursor(&mut self) -> bool {
        self.scene.focus_cursor(
            self.pointer
                .snapshot()
                .focus
                .map(|target| target.surface.client),
        )
    }

    fn routed_pointer_targets(&self) -> (Option<PointerTarget>, Option<PointerTarget>) {
        if self.scene.locked() && self.desktop_available() {
            return self.pointer_targets();
        }
        if self.scene.private_screen() {
            return (None, None);
        }
        if !self.scene.modal() {
            return self.pointer_targets();
        }
        let (_, grab) = self.pointer_targets();
        (None, grab)
    }

    fn pointer_targets(&self) -> (Option<PointerTarget>, Option<PointerTarget>) {
        let (hover, grab) = self.scene.pointer_targets(
            self.pointer.grab_surface(),
            self.desktop_dimensions().width,
            self.desktop_dimensions().height,
        );
        (
            hover.map(|point| PointerTarget {
                surface: point.key,
                x: point.x,
                y: point.y,
            }),
            grab.map(|point| PointerTarget {
                surface: point.key,
                x: point.x,
                y: point.y,
            }),
        )
    }

    fn publish_pointer(&mut self, frames: Vec<RoutedPointerFrame>) {
        for frame in frames {
            let client = frame.client;
            let result = self
                .keyboard_subscribers
                .get(&client)
                .map(|sender| sender.try_send_pointer(frame));
            if matches!(result, Some(KeyboardQueueResult::Closed)) {
                self.keyboard_subscribers.remove(&client);
            }
        }
    }
}

fn surface_rgb_at(surface: &Surface, x: usize, y: usize) -> Option<[u8; 3]> {
    if x >= surface.width() || y >= surface.height() {
        return None;
    }
    let offset = y
        .checked_mul(surface.width())?
        .checked_add(x)?
        .checked_mul(4)?;
    let pixel = surface
        .linear_bytes()?
        .get(offset..offset.checked_add(3)?)?;
    let [blue, green, red] = <[u8; 3]>::try_from(pixel).ok()?;
    Some([red, green, blue])
}

fn rgb_diagnostic(rgb: Option<[u8; 3]>) -> String {
    match rgb {
        Some([red, green, blue]) => format!("{red:02x}{green:02x}{blue:02x}"),
        None => "none".to_string(),
    }
}

/// Keeps the lock surface's rows on root's latest `1a` answer. The
/// authority worker calls in holding no lock and takes the runtime's
/// alone. A failed repaint stays owed, as any other.
pub(crate) fn watch_login(runtime: &Arc<Mutex<Runtime>>, login: &crate::authority::Login) {
    login.watch_runtime(runtime);
    let runtime = Arc::downgrade(runtime);
    login.watch(move |answer| {
        let Some(runtime) = runtime.upgrade() else {
            return;
        };
        let followed = match runtime.lock() {
            Ok(mut runtime) => runtime.follow_login(answer),
            Err(_) => Err("runtime lock poisoned".into()),
        };
        if let Err(error) = followed {
            eprintln!("td-compositor: lock surface: {error}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keyboard::MOD_ALT as TEST_MOD_ALT;
    use crate::keyboard::{KeyState, KeyboardEvent, MOD_SHIFT};
    use crate::layout::{Direction, Presentation};
    use crate::pointer::{PointerButtonState, PointerEvent};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::TryRecvError;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// Only a public paint submitted while a lock is owed counts, each
    /// suspend starts its own count, and without resume detection nothing
    /// is counted.
    #[test]
    fn resume_frames_count_owed_paints_per_suspend() {
        let mut frames = ResumeFrames::default();
        frames.submitted(None);
        assert_eq!(frames.state(None), (0, 0));
        frames.submitted(Some((false, 0)));
        assert_eq!(frames.state(Some((false, 0))), (0, 0));
        // A suspend is seen: the count is for it, from zero.
        assert_eq!(frames.state(Some((true, 1))), (1, 0));
        frames.submitted(Some((true, 1)));
        frames.submitted(Some((true, 1)));
        // The lock made: later paints are not counted, the count stays.
        frames.submitted(Some((false, 1)));
        assert_eq!(frames.state(Some((false, 1))), (1, 2));
        // The next suspend counts again from zero, even unread in between.
        frames.submitted(Some((true, 2)));
        assert_eq!(frames.state(Some((false, 2))), (2, 1));
        assert_eq!(frames.state(Some((false, 3))), (3, 0));
    }

    const APPLICATION_CONTENT_RGBS: [[u8; 3]; 2] = [[0xff, 0x00, 0xff], [0x00, 0xff, 0x00]];

    struct Cleanup(PathBuf);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn surface(color: [u8; 4]) -> Surface {
        Surface::from_shm_pixels(100, 100, color.repeat(10_000), SHM_XRGB8888).unwrap()
    }

    fn application_content_surface() -> Surface {
        let mut pixels = Vec::with_capacity(40_000);
        for _ in 0..100 {
            pixels.extend([0xff, 0x00, 0xff, 0].repeat(50));
            pixels.extend([0x00, 0xff, 0x00, 0].repeat(50));
        }
        Surface::from_shm_pixels(100, 100, pixels, SHM_XRGB8888).unwrap()
    }

    fn reversed_application_content_surface() -> Surface {
        let mut pixels = Vec::with_capacity(40_000);
        for _ in 0..100 {
            pixels.extend([0x00, 0xff, 0x00, 0].repeat(50));
            pixels.extend([0xff, 0x00, 0xff, 0].repeat(50));
        }
        Surface::from_shm_pixels(100, 100, pixels, SHM_XRGB8888).unwrap()
    }

    fn transparent_application_content_surface() -> Surface {
        let opaque = application_content_surface();
        let mut pixels = opaque.linear_bytes().expect("shm test fixture").to_vec();
        for alpha in pixels.iter_mut().skip(3).step_by(4) {
            *alpha = 0;
        }
        Surface::from_shm_pixels(opaque.width(), opaque.height(), pixels, SHM_ARGB8888).unwrap()
    }

    fn lend_application_resources(runtime: &mut Runtime, client: u64) {
        let resources = Arc::new(ClientResourceHighWater::default());
        resources.observe_objects(17);
        resources.observe_shm(3, 8_192);
        resources.observe_frame_callbacks(4);
        resources.observe_cached_commits(2);
        resources.observe_deferred(7, 320);
        resources.observe_copied(BufferCharge::shm(40_000));
        runtime
            .register_client_resources(client, resources)
            .unwrap();
    }

    /// What a client lends the runtime, for a test that drives a dismissal
    /// with no shell behind it. Without it the runtime has no way to address
    /// the event and tells nobody, which is the right answer for a scene
    /// driven bare and the wrong one for a test about being told.
    ///
    /// The xdg_popup object is the surface id plus an offset, so an assertion
    /// that confuses the two fails rather than passing by coincidence.
    fn lend_popups(runtime: &mut Runtime, client: u64, surfaces: &[u32]) -> PopupRegistrations {
        let map: BTreeMap<u32, PopupRegistration> = surfaces
            .iter()
            .map(|surface| {
                (
                    *surface,
                    PopupRegistration {
                        popup: surface.saturating_add(POPUP_OBJECT_OFFSET),
                        tracker: Arc::new(Mutex::new(ConfigureTracker::new())),
                        dismissed: false,
                    },
                )
            })
            .collect();
        let registrations: PopupRegistrations = Arc::new(Mutex::new(map));
        runtime.register_popups(client, Arc::clone(&registrations));
        registrations
    }

    const POPUP_OBJECT_OFFSET: u32 = 1_000;

    fn press(time: u32) -> PointerButtonInput {
        PointerButtonInput {
            time,
            button: POINTER_BUTTON_LEFT,
            state: PointerButtonState::Pressed,
        }
    }

    fn release(time: u32) -> PointerButtonInput {
        PointerButtonInput {
            time,
            button: POINTER_BUTTON_LEFT,
            state: PointerButtonState::Released,
        }
    }

    /// `recv_event` without the wait. Every keyboard event is published
    /// synchronously inside the runtime call that caused it, so by the time
    /// that call returns the channel either holds the event or never will —
    /// and a test whose subject is a focus that may not happen must say so
    /// rather than block. `recv_event` is right for the tests that expect an
    /// event unconditionally and would hang only if the compositor broke.
    fn taken_event(receiver: &Receiver<KeyboardDelivery>) -> KeyboardEvent {
        match receiver.try_recv() {
            Ok(KeyboardDelivery::Event(event)) => event.event,
            Ok(KeyboardDelivery::Pointer(frame)) => {
                panic!("unexpected pointer frame for client {}", frame.client)
            }
            Ok(KeyboardDelivery::DeleteId(id)) => panic!("unexpected queued delete_id for {id}"),
            Ok(KeyboardDelivery::PopupDone { surface, .. }) => {
                panic!("unexpected menu dismissal for surface {surface}")
            }
            Ok(
                KeyboardDelivery::Selection(_)
                | KeyboardDelivery::SelectionFocusLost(_)
                | KeyboardDelivery::DataSourceCancelled(_)
                | KeyboardDelivery::DataSourceSend { .. }
                | KeyboardDelivery::ForeignDestroyed(_)
                | KeyboardDelivery::PortalDialogsStandalone(_)
                | KeyboardDelivery::PortalChoice(..),
            ) => {
                panic!("unexpected data-device delivery")
            }
            Err(error) => panic!("no keyboard event was published: {error}"),
        }
    }

    fn recv_event(receiver: &Receiver<KeyboardDelivery>) -> RoutedKeyboardEvent {
        match receiver.recv().unwrap() {
            KeyboardDelivery::Event(event) => event,
            KeyboardDelivery::Pointer(frame) => {
                panic!("unexpected pointer frame for client {}", frame.client);
            }
            KeyboardDelivery::DeleteId(id) => {
                panic!("unexpected queued delete_id for {id}");
            }
            KeyboardDelivery::PopupDone { surface, .. } => {
                panic!("unexpected menu dismissal for surface {surface}");
            }
            KeyboardDelivery::Selection(_)
            | KeyboardDelivery::SelectionFocusLost(_)
            | KeyboardDelivery::DataSourceCancelled(_)
            | KeyboardDelivery::DataSourceSend { .. }
            | KeyboardDelivery::ForeignDestroyed(_)
            | KeyboardDelivery::PortalDialogsStandalone(_)
            | KeyboardDelivery::PortalChoice(..) => {
                panic!("unexpected data-device delivery");
            }
        }
    }

    /// Bounded, not a bare `recv`: a compositor that stops emitting an event
    /// a test expects should FAIL it, not wedge the whole binary — which is
    /// how a mutation of the modal pointer path presented before this.
    fn recv_pointer(receiver: &Receiver<KeyboardDelivery>) -> RoutedPointerFrame {
        match receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("expected a pointer delivery")
        {
            KeyboardDelivery::Pointer(frame) => frame,
            KeyboardDelivery::Event(event) => {
                panic!("unexpected keyboard event revision {}", event.revision);
            }
            KeyboardDelivery::DeleteId(id) => {
                panic!("unexpected queued delete_id for {id}");
            }
            KeyboardDelivery::PopupDone { surface, .. } => {
                panic!("unexpected menu dismissal for surface {surface}");
            }
            KeyboardDelivery::Selection(_)
            | KeyboardDelivery::SelectionFocusLost(_)
            | KeyboardDelivery::DataSourceCancelled(_)
            | KeyboardDelivery::DataSourceSend { .. }
            | KeyboardDelivery::ForeignDestroyed(_)
            | KeyboardDelivery::PortalDialogsStandalone(_)
            | KeyboardDelivery::PortalChoice(..) => {
                panic!("unexpected data-device delivery");
            }
        }
    }

    #[test]
    fn commands_repaint_the_file_backed_output() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 2,
                },
                surface([4, 5, 6, 0]),
            )
            .unwrap();
        let second_focused = fs::read(&cleanup.0).unwrap();
        runtime.command(Command::Focus(Direction::Left)).unwrap();
        let first_focused = fs::read(&cleanup.0).unwrap();
        assert_ne!(first_focused, second_focused);
    }

    /// A cursor outlives its owner only until focus is next answered, and
    /// focus is answered by more than a pointer report. A client that
    /// disconnects under a STATIONARY pointer sends no report at all, so
    /// without this the dead client's cursor stays on screen until the
    /// operator happens to move the mouse.
    #[test]
    fn a_departing_client_takes_its_cursor_with_it_without_moving_the_pointer() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-cursor-departure-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 200, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        runtime
            .set_cursor(
                1,
                Some(CursorRequest {
                    surface: 1,
                    hotspot_x: 0,
                    hotspot_y: 0,
                }),
            )
            .unwrap();
        runtime
            .commit_cursor(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                Surface::from_shm_pixels(4, 4, vec![9; 4 * 4 * 4], SHM_XRGB8888).unwrap(),
                (0, 0),
            )
            .unwrap();
        assert_eq!(runtime.cursor_image(), Some((0, 0, 4, 4)));

        // No pointer report between the two: the client simply goes away.
        runtime.remove_client(1).unwrap();
        assert_eq!(runtime.cursor_image(), None);
    }

    /// An attach's contents and its offset are ONE commit, so they reach the
    /// screen in one paint. Applied in two calls they would draw the new image
    /// under the old hotspot for a frame — a cursor that jumps and settles,
    /// which is exactly what double-buffering exists to prevent.
    #[test]
    fn one_cursor_commit_applies_its_pixels_and_its_offset_in_one_paint() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-cursor-offset-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 200, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        let cursor = SurfaceKey {
            client: 1,
            object: 2,
        };
        runtime
            .set_cursor(
                1,
                Some(CursorRequest {
                    surface: cursor.object,
                    hotspot_x: 5,
                    hotspot_y: 6,
                }),
            )
            .unwrap();
        let image = || Surface::from_shm_pixels(8, 8, vec![0x5a; 8 * 8 * 4], SHM_XRGB8888).unwrap();
        let _ = runtime.take_writes();

        runtime.commit_cursor(cursor, image(), (2, 3)).unwrap();
        assert_eq!(
            runtime.take_writes().len(),
            1,
            "one cursor commit painted more than one frame"
        );
        assert_eq!(runtime.cursor_image(), Some((3, 3, 8, 8)));

        // A NULL attach carries an offset like any other. Nothing is drawn
        // while the surface has no pixels, so the move is invisible until the
        // next frame arrives — and it is still there when it does.
        runtime.detach_cursor(cursor, (1, 1)).unwrap();
        assert_eq!(runtime.cursor_image(), None);
        assert_eq!(
            runtime.take_writes().len(),
            1,
            "taking a cursor's pixels away painted more than one frame"
        );
        runtime.commit_cursor(cursor, image(), (0, 0)).unwrap();
        assert_eq!(runtime.cursor_image(), Some((2, 2, 8, 8)));
    }

    /// Destroying the cursor surface alone changes NO layout and no focus, so
    /// the paint it owes rides on `settle` repainting unconditionally rather
    /// than on the `layout_changed` it returns. That is worth pinning against
    /// the output itself: routing the cursor drop through that return value
    /// instead would publish a layout update to every client for a change no
    /// layout had, and reading it off the framebuffer is what says the paint
    /// happens without it.
    #[test]
    fn destroying_a_cursor_surface_repaints_without_claiming_a_layout_change() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-cursor-destroy-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 200, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        let cursor_surface = 2;
        runtime
            .set_cursor(
                1,
                Some(CursorRequest {
                    surface: cursor_surface,
                    hotspot_x: 0,
                    hotspot_y: 0,
                }),
            )
            .unwrap();
        runtime
            .commit_cursor(
                SurfaceKey {
                    client: 1,
                    object: cursor_surface,
                },
                Surface::from_shm_pixels(8, 8, vec![0x5a; 8 * 8 * 4], SHM_XRGB8888).unwrap(),
                (0, 0),
            )
            .unwrap();
        runtime.flush_paint().unwrap();
        let with_cursor = fs::read(&cleanup.0).unwrap();

        runtime
            .remove(SurfaceKey {
                client: 1,
                object: cursor_surface,
            })
            .unwrap();
        assert_eq!(runtime.cursor_image(), None);
        // The image is off the SCREEN, not merely out of the scene's slot,
        // and nothing further was needed to put it there.
        let without_cursor = fs::read(&cleanup.0).unwrap();
        assert_ne!(with_cursor, without_cursor);
    }

    #[test]
    fn many_pointer_reports_owe_one_paint_and_the_flush_takes_it() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-deferred-paint-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.repaint().unwrap();
        runtime.take_writes();
        assert!(!runtime.paint_pending());

        for step in 0..16 {
            runtime
                .pointer_frame(step, 1, 0, &[], PointerScroll::default())
                .unwrap();
        }
        assert!(runtime.paint_pending());
        assert_eq!(runtime.take_writes(), vec![]);

        runtime.flush_paint().unwrap();
        assert!(!runtime.paint_pending());
        assert_eq!(runtime.take_writes().len(), 1);

        // A second flush owes nothing and must not touch the device.
        runtime.flush_paint().unwrap();
        assert_eq!(runtime.take_writes(), vec![]);
    }

    #[test]
    fn unchanged_subsurface_configuration_owes_no_compound_settlement() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-subsurface-noop-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let root = SurfaceKey {
            client: 1,
            object: 10,
        };

        runtime.begin_compound_commit().unwrap();
        runtime
            .configure_subsurfaces(root, &[], vec![None])
            .unwrap();
        assert!(matches!(
            runtime.compound_settle,
            Some(CompoundSettle {
                paint: true,
                focus: true,
                ..
            })
        ));
        runtime.finish_compound_commit().unwrap();

        runtime.begin_compound_commit().unwrap();
        runtime
            .configure_subsurfaces(root, &[], vec![None])
            .unwrap();
        assert!(matches!(
            runtime.compound_settle,
            Some(CompoundSettle {
                paint: false,
                paint_contents: false,
                focus: false,
                layout_changed: false,
                application_ready: None,
            })
        ));
        runtime.finish_compound_commit().unwrap();
    }

    #[test]
    fn a_tiling_command_rewrites_the_whole_image() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-command-resend-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.repaint().unwrap();
        runtime.take_writes();

        runtime
            .pointer_frame(1, 30, 30, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        let banded = runtime.take_writes();
        assert_eq!(banded.len(), 1);
        assert!(banded.iter().all(|(_, length)| *length < 120 * 4 * 80));

        // The repair a user can reach for when foreign pixels are on screen.
        runtime.command(Command::Focus(Direction::Left)).unwrap();
        assert_eq!(runtime.take_writes(), vec![(0, 120 * 4 * 80)]);
    }

    #[test]
    fn a_paint_reports_that_fbdev_completed_rather_than_queued() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-submission-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        // `None` first, so `Presented` below is an answer a paint gave rather
        // than the value the field happened to start at. An earlier version of
        // this test defaulted the field to `Presented` and passed even when
        // the assignment was deleted.
        assert_eq!(runtime.last_submission(), None);

        runtime.repaint().unwrap();
        // fbdev's submit IS its completion: `write` returns when the bytes are
        // the device's and there is no later event. A KMS backend answers
        // `Queued` here and completes at the page flip, which is the whole
        // reason `paint` returns a value rather than `()`.
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));

        runtime
            .pointer_frame(1, 30, 30, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));
    }

    fn clipboard_fixture() -> (
        Cleanup,
        Runtime,
        Receiver<KeyboardDelivery>,
        DataSourceIdentity,
        u64,
    ) {
        let cleanup = Cleanup(std::env::temp_dir().join(format!(
            "td-runtime-hold-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
        )));
        let mut runtime =
            Runtime::headless(Framebuffer::test_file(&cleanup.0, 120, 80, 480).unwrap(), 7);
        let (events, _) = runtime.subscribe_keyboard(1).unwrap().split();
        let source_key = SurfaceKey {
            client: 1,
            object: 10,
        };
        runtime.commit(source_key, surface([1, 2, 3, 0])).unwrap();
        let source = DataSourceIdentity {
            client: 1,
            object: 20,
            generation: 1,
        };
        runtime
            .set_selection(
                1,
                Some(SelectionSource {
                    identity: source,
                    mime_types: Arc::new(vec!["text/plain".into()]),
                }),
            )
            .unwrap()
            .unwrap();
        let receiver = SurfaceKey {
            client: 2,
            object: 30,
        };
        runtime.commit(receiver, surface([4, 5, 6, 0])).unwrap();
        runtime.control_focus(receiver).unwrap();
        let window = runtime.scene.handle(receiver).unwrap();
        while events.try_recv().is_ok() {}
        (cleanup, runtime, events, source, window)
    }

    fn clipboard_endpoint() -> (std::os::unix::net::UnixStream, TransferEndpoint) {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        (
            reader,
            TransferEndpoint::from_file(std::fs::File::from(std::os::fd::OwnedFd::from(writer))),
        )
    }

    #[test]
    fn desktop_question_evicts_old_answers_and_distinguishes_failure() {
        let mut prompt = crate::screenshot::Prompt::new();
        for byte in b'a'..=b'd' {
            prompt.question[0] = byte;
            prompt.complete(&[byte]);
            assert!(prompt.success);
        }
        prompt.finish(b"Timed out");
        assert!(!prompt.success);
        assert_eq!(
            prompt.history.map(|turn| (turn[0], turn[256])),
            [(b'b', b'b'), (b'c', b'c'), (b'd', b'd')]
        );
    }

    #[test]
    fn desktop_question_needs_enter_and_drops_on_escape() {
        use std::io::Read;
        use std::os::unix::net::UnixStream;
        let (_cleanup, mut rt, _events, source, _) = clipboard_fixture();
        let (launcher, queue) = crate::authority::Queued::launcher();
        rt.set_desktop_launcher(Some(launcher.desktop_programs()));
        rt.enable_agent_capture();
        let key = SurfaceKey {
            client: 1,
            object: 10,
        };
        rt.set_title(key, "Firefox".into()).unwrap();
        let mut public = vec![0; 120 * 80 * 4];
        rt.scene.render_screenshot(&mut public, 120, 80, 480);
        assert!(rt.screenshot(ScreenshotAction::Ask).unwrap());
        assert!(rt.screenshot(ScreenshotAction::Submit).unwrap());
        assert!(queue.program().is_none());
        assert!(rt.screenshot(ScreenshotAction::Type(b'a')).unwrap());
        assert!(!rt.agent_waiting());
        assert!(!rt.attach_desktop());
        assert!(rt.screenshot(ScreenshotAction::Submit).unwrap());
        assert!(matches!(
            queue.program(),
            Some(crate::authority::Program::Agent)
        ));
        let runtime = Mutex::new(rt);
        let fetch = |version| {
            let (server, mut client) = UnixStream::pair().unwrap();
            client.write_all(&[version]).unwrap();
            crate::screenshot::deliver(server, &runtime).unwrap();
            let mut response = Vec::new();
            client.read_to_end(&mut response).unwrap();
            response
        };
        assert_eq!(fetch(1), [1]);
        let response = fetch(8);
        assert_eq!(response[8], b'a');
        let end = 2572 + u32::from_be_bytes(response[2568..2572].try_into().unwrap()) as usize;
        assert!(std::str::from_utf8(&response[2572..end])
            .unwrap()
            .contains("Firefox"));
        assert_eq!(&response[end..end + 4], &120u32.to_be_bytes());
        assert_eq!(&response[end + 4..end + 8], &80u32.to_be_bytes());
        assert_eq!(
            &response[end + 8..],
            public
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[2], p[1], p[0]])
                .collect::<Vec<_>>()
        );
        assert_eq!(fetch(1), [0]);
        assert!(fetch(8).is_empty());
        let id = u64::from_be_bytes(response[..8].try_into().unwrap());
        let (server, mut client) = UnixStream::pair().unwrap();
        client.write_all(&[7]).unwrap();
        client.write_all(&id.to_be_bytes()).unwrap();
        client.write_all(&[b'x'; 512]).unwrap();
        crate::screenshot::deliver(server, &runtime).unwrap();
        let mut ack = [0];
        client.read_exact(&mut ack).unwrap();
        assert_eq!(ack, [1]);
        let mut rt = runtime.into_inner().unwrap();
        assert_eq!(rt.prompt_mut().unwrap().answer(), &[b'x'; 512]);
        rt.prompt_action(ScreenshotAction::CopyAnswer).unwrap();
        assert_eq!(rt.prompt_mut().unwrap().copied, Some(false));
        rt.answer_agent(id + 1, b"stale", true).unwrap();
        assert!(!rt.preview_agent(id + 1, b"stale").unwrap());
        assert!(rt.preview_agent(id, b"ans").unwrap());
        assert_eq!(rt.prompt_mut().unwrap().answer(), b"ans");
        assert_eq!(rt.prompt_mut().unwrap().history, [[0; 768]; 3]);
        assert!(rt.prompt_mut().unwrap().pending.is_some());
        assert!(!rt.screenshot(ScreenshotAction::Pause).unwrap());
        assert!(!rt.scene.modal());
        rt.dragging = Some(Drag {
            key: SurfaceKey {
                client: 1,
                object: 10,
            },
            held_by_alt: false,
            press: (0, 0),
            escaped: false,
        });
        assert!(rt.preview_agent(id, b"answ").unwrap());
        rt.answer_agent(id, b"answer", true).unwrap();
        rt.dragging = None;
        assert!(rt.screenshot(ScreenshotAction::Ask).unwrap());
        assert_eq!(rt.prompt_mut().unwrap().answer(), b"answer");
        assert_eq!(rt.prompt_mut().unwrap().history[2][0], b'a');
        assert_eq!(&rt.prompt_mut().unwrap().history[2][256..262], b"answer");
        assert!(rt.prompt_mut().unwrap().pending.is_none());
        rt.screenshot(ScreenshotAction::Type(b'b')).unwrap();
        rt.screenshot(ScreenshotAction::Submit).unwrap();
        assert!(rt.agent_waiting());
        assert!(rt.prompt_mut().unwrap().answer().is_empty());
        assert!(!rt.screenshot(ScreenshotAction::Cancel).unwrap());
        assert!(!rt.preview_agent(id, b"late").unwrap());
        assert!(rt.take_agent_capture().is_none());
        assert_eq!(rt.agent_launch(), 2);
        assert_eq!(rt.agent_launch(), 0);
        assert!(rt.prompt_mut().is_none());
        assert_eq!(rt.selection.as_ref().unwrap().identity, source);
    }

    #[test]
    fn desktop_question_reuses_pending_launch_and_yields_to_protected_client() {
        let (_cleanup, mut rt, _events, _, _) = clipboard_fixture();
        let (launcher, queue) = crate::authority::Queued::launcher();
        rt.set_desktop_launcher(Some(launcher.desktop_programs()));
        rt.enable_agent_capture();
        for byte in *b"ab" {
            rt.screenshot(ScreenshotAction::Ask).unwrap();
            rt.screenshot(ScreenshotAction::Type(byte)).unwrap();
            rt.screenshot(ScreenshotAction::Submit).unwrap();
            if byte == b'a' {
                assert!(queue.program().is_some());
                rt.screenshot(ScreenshotAction::Cancel).unwrap();
            }
        }
        assert!(queue.program().is_none());
        assert_eq!(rt.agent_launch(), 1);
        assert_eq!(rt.take_agent_capture().unwrap().1[0], b'b');
        rt.protect_desktop().unwrap();
        assert!(!rt.scene.modal());
        assert!(rt.prompt_mut().is_none());
    }

    #[test]
    fn desktop_question_in_viewer_excludes_lock_and_prompt_and_ends_with_seat() {
        use crate::desktop_wire::{Reply, Request};
        let (mut rt, frames) = recorded(true);
        let enrolled = login(&[1, 1, 7, 7, 7, 7]).current().unwrap();
        rt.first_paint(Some(&enrolled), None).unwrap();
        let (launcher, queue) = crate::authority::Queued::launcher();
        rt.set_desktop_launcher(Some(launcher.desktop_programs()));
        rt.enable_agent_capture();
        assert!(rt.attach_desktop());
        let base = rt.desktop_image().unwrap().unwrap();
        let admission = crate::allocation::Alloc::UNLIMITED;
        let press = |rt: &mut Runtime, code| {
            for down in [true, false] {
                assert_eq!(
                    rt.desktop_input(&admission, Request::Key { code, down })
                        .unwrap(),
                    Reply::Applied
                );
            }
        };
        rt.desktop_key(29, true).unwrap();
        rt.desktop_pointer_buttons(1, PointerScroll::default())
            .unwrap();
        press(&mut rt, 65);
        assert_eq!(rt.desktop.menu_buttons, 1);
        press(&mut rt, 30);
        rt.desktop_input(
            &admission,
            Request::Key {
                code: 29,
                down: false,
            },
        )
        .unwrap();
        assert!(rt.desktop_image().unwrap().unwrap().pixels != base.pixels);
        press(&mut rt, 46);
        press(&mut rt, 31);
        press(&mut rt, 28);
        assert!(matches!(
            queue.program(),
            Some(crate::authority::Program::Agent)
        ));
        let (id, question, frame, _, _) = rt.take_agent_capture().unwrap();
        assert_eq!(&question[..2], b"cs");
        assert!(frame.pixels == base.pixels);
        assert!(rt.keyboard_snapshot().keys.is_empty());
        press(&mut rt, 15);
        assert!(!rt.viewer_asking());
        rt.desktop_input(&admission, Request::ReleaseAll).unwrap();
        assert!(rt.agent_live(id));
        rt.answer_agent(id, b"next prompt", true).unwrap();
        press(&mut rt, 65);
        assert!(rt.viewer_asking());
        rt.clipboard_writer(Some(crate::vm_bridge::start_clipboard_writer().unwrap()));
        rt.desktop_input(
            &admission,
            Request::Key {
                code: 29,
                down: true,
            },
        )
        .unwrap();
        press(&mut rt, 46);
        assert_eq!(
            rt.owned_selection.as_ref().unwrap().bytes.as_slice(),
            b"next prompt"
        );
        rt.detach_desktop().unwrap();
        rt.answer_agent(id, b"late", true).unwrap();
        assert!(rt.prompt_mut().is_none());
        assert!(rt.scene.locked());
        let lock = lock_surface(Some(&enrolled));
        assert!(frames.lock().unwrap().iter().all(|frame| frame == &lock));
    }

    fn screenshot_worker(runtime: &mut Runtime, saves: bool) -> Receiver<Job> {
        let (jobs, receiver) = mpsc::sync_channel(1);
        runtime.enable_screenshots(jobs, saves);
        receiver
    }

    #[test]
    fn print_holds_the_public_scene_without_the_cursor_until_copy_sends_it() {
        let (_cleanup, mut runtime, _events, _source, _window) = clipboard_fixture();
        let jobs = screenshot_worker(&mut runtime, false);
        runtime
            .pointer_frame(1, 30, 30, &[], PointerScroll::default())
            .unwrap();
        let size = runtime.backend.dimensions();
        let (width, height) = (size.width, size.height);
        let mut public = vec![0u8; width * height * 4];
        runtime
            .scene
            .render_screenshot(&mut public, width, height, width * 4);
        let mut ordinary = vec![0u8; width * height * 4];
        runtime
            .scene
            .render(&mut ordinary, width, height, width * 4);
        assert!(public != ordinary, "the cursor is not in a screenshot");

        assert!(runtime.screenshot(ScreenshotAction::Take).unwrap());
        assert!(runtime.scene.modal());
        // The card is on the display, and not in what it holds.
        let mut shown = vec![0u8; width * height * 4];
        runtime
            .scene
            .render_display(&mut shown, width, height, width * 4)
            .unwrap();
        assert!(shown != ordinary, "the card is on the display");
        // No other overlay rises over it, and a session that cannot save
        // keeps the card up on S.
        assert!(!runtime.help(HelpAction::Toggle).unwrap());
        assert!(runtime.launcher(LauncherAction::Open).unwrap().is_none());
        assert!(!runtime.launcher_visible());
        assert!(runtime.screenshot(ScreenshotAction::Save).unwrap());
        assert!(runtime.screenshot(ScreenshotAction::Take).unwrap());
        assert!(jobs.try_recv().is_err());

        assert!(!runtime.screenshot(ScreenshotAction::Copy).unwrap());
        assert!(!runtime.scene.chooser_visible() && !runtime.scene.modal());
        let job = jobs.try_recv().unwrap();
        assert_eq!(job.destination, Destination::Clipboard);
        assert_eq!((job.capture.width, job.capture.height), (width, height));
        assert!(job.capture.pixels == public);
        // Copy again with the card down sends nothing.
        assert!(!runtime.screenshot(ScreenshotAction::Copy).unwrap());
        assert!(jobs.try_recv().is_err());
    }

    #[test]
    fn a_saving_session_sends_save_and_cancel_drops_the_capture() {
        let (_cleanup, mut runtime, _events, _source, _window) = clipboard_fixture();
        let jobs = screenshot_worker(&mut runtime, true);
        assert!(runtime.screenshot(ScreenshotAction::Take).unwrap());
        assert!(!runtime.screenshot(ScreenshotAction::Save).unwrap());
        assert_eq!(jobs.try_recv().unwrap().destination, Destination::Home);
        assert!(runtime.screenshot(ScreenshotAction::Take).unwrap());
        assert!(!runtime.screenshot(ScreenshotAction::Cancel).unwrap());
        assert!(!runtime.scene.chooser_visible());
        assert!(jobs.try_recv().is_err());
    }

    #[test]
    fn print_opens_nothing_without_a_worker_behind_an_overlay_or_on_a_private_screen() {
        let (_cleanup, mut runtime, _events, _source, _window) = clipboard_fixture();
        assert!(!runtime.screenshot(ScreenshotAction::Take).unwrap());
        let _jobs = screenshot_worker(&mut runtime, true);
        assert!(runtime.help(HelpAction::Toggle).unwrap());
        assert!(!runtime.screenshot(ScreenshotAction::Take).unwrap());
        assert!(!runtime.help(HelpAction::Close).unwrap());
        // A lock closes an open card, and with it the capture.
        assert!(runtime.screenshot(ScreenshotAction::Take).unwrap());
        runtime.scene.set_attention(true);
        assert!(!runtime.scene.chooser_visible());
        assert!(!runtime.screenshot(ScreenshotAction::Take).unwrap());
        runtime.scene.set_attention(false);
        assert!(runtime.screenshot(ScreenshotAction::Take).unwrap());
        runtime.scene.lock();
        assert!(!runtime.scene.chooser_visible());
        assert!(!runtime.screenshot(ScreenshotAction::Take).unwrap());
        assert!(runtime.scene.take_chooser().is_none());
    }

    #[test]
    fn audio_start_refusal_keeps_the_queue_unpublished() {
        let (_cleanup, runtime, _events, _source, _window) = clipboard_fixture();
        let runtime = Arc::new(Mutex::new(runtime));
        for limit in 0..2 {
            runtime.lock().unwrap().admission = crate::allocation::Alloc::new(limit);
            let error = crate::audio::start(&runtime, std::path::Path::new("/audio")).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::OutOfMemory);
            assert!(runtime.lock().unwrap().audio.is_none());
        }
    }

    #[test]
    fn pointer_failures_retain_a_prefix_and_reserve_once_per_join() {
        let mut failures = PointerFailures::default();
        let primary = String::with_capacity(8) + "first";
        let denied = crate::allocation::Alloc::new(0);
        failures.record(&denied, primary);
        failures.record(&denied, "lengthy second failure".into());
        failures.record(&denied, "x".into());
        assert_eq!(failures.first.as_deref(), Some("first"));

        let allowed = crate::allocation::Alloc::new(1);
        let mut failures = PointerFailures::default();
        failures.record(&allowed, "first".into());
        failures.record(&allowed, "lengthy second failure".into());
        assert_eq!(
            failures.first.as_deref(),
            Some("first; lengthy second failure")
        );
    }

    /// Without the audio threads a volume key says so, and nothing puts a
    /// field on the bar. With them, a key is queued without waiting, a
    /// repeat with no room is dropped, a reading reaches the bar's field
    /// and a key's outcome its notice, and a thread that went away turns
    /// the next key into `NO AUDIO`.
    #[test]
    fn volume_keys_queue_and_their_outcome_reaches_the_bar() {
        use crate::audio::{Key, Reading};
        let (_cleanup, mut runtime, _events, _source, _window) = clipboard_fixture();
        runtime.admission = crate::allocation::Alloc::new(0);
        runtime.volume(Key::Up).unwrap();
        assert_eq!(runtime.scene.notice(), None);
        assert_eq!(runtime.notice_until, None);
        runtime.admission = crate::allocation::Alloc::new(1);
        runtime.volume(Key::Up).unwrap();
        runtime.admission = crate::allocation::Alloc::UNLIMITED;
        assert_eq!(runtime.scene.notice(), Some("NO AUDIO"));
        runtime.audio_reading(Reading::Unavailable);
        assert_eq!(runtime.audio_shown(), None, "no thread, no field");

        let (keys, queued) = mpsc::sync_channel(1);
        runtime.enable_audio(keys);
        assert_eq!(runtime.audio_shown(), Some(Reading::Unavailable));
        runtime.scene.set_notice(None);
        runtime.volume(Key::Up).unwrap();
        runtime.volume(Key::Up).unwrap();
        assert_eq!(queued.try_recv(), Ok(Key::Up));
        assert!(queued.try_recv().is_err(), "the repeat was dropped");
        assert_eq!(
            runtime.scene.notice(),
            None,
            "a queued key waits for its answer"
        );

        let level = Reading::Level {
            percent: 45,
            muted: false,
        };
        runtime.audio_reading(level);
        assert_eq!(runtime.audio_shown(), Some(level));
        runtime
            .audio_notice(Reading::Level {
                percent: 50,
                muted: true,
            })
            .unwrap();
        assert_eq!(runtime.scene.notice(), Some("MUTED"));
        let deadline = runtime.notice_until;
        runtime.admission = crate::allocation::Alloc::new(0);
        runtime.audio_notice(level).unwrap();
        assert_eq!(runtime.scene.notice(), Some("MUTED"));
        assert_eq!(runtime.notice_until, deadline);
        assert_eq!(runtime.audio_shown(), Some(level));
        runtime.admission = crate::allocation::Alloc::new(1);
        runtime.audio_notice(level).unwrap();
        runtime.admission = crate::allocation::Alloc::UNLIMITED;
        assert_eq!(runtime.scene.notice(), Some("VOLUME 45%"));
        // A key that failed says so, and leaves the field to the watcher.
        runtime.audio_notice(Reading::Unavailable).unwrap();
        assert_eq!(runtime.scene.notice(), Some("NO AUDIO"));
        assert_eq!(runtime.audio_shown(), Some(level));

        drop(queued);
        runtime.volume(Key::Down).unwrap();
        assert_eq!(runtime.scene.notice(), Some("NO AUDIO"));
        assert_eq!(
            runtime.audio_shown(),
            Some(level),
            "the field keeps its last reading"
        );
    }

    #[test]
    fn a_busy_worker_is_said_on_the_bar_and_the_notice_gives_way_to_the_line() {
        let (_cleanup, mut runtime, _events, _source, _window) = clipboard_fixture();
        let (jobs, _receiver) = mpsc::sync_channel(0);
        runtime.enable_screenshots(jobs, false);
        assert!(runtime.screenshot(ScreenshotAction::Take).unwrap());
        // The card stays up holding the same moment, for another try.
        assert!(runtime.screenshot(ScreenshotAction::Copy).unwrap());
        assert!(runtime.scene.chooser_visible() && runtime.scene.modal());
        assert_eq!(runtime.scene.notice(), Some("SCREENSHOT BUSY: TRY AGAIN"));
        // The notice is not in a picture taken while it shows.
        let size = runtime.backend.dimensions();
        let (width, height) = (size.width, size.height);
        let mut noticed = vec![0u8; width * height * 4];
        runtime
            .scene
            .render_screenshot(&mut noticed, width, height, width * 4);
        runtime.scene.set_notice(None);
        let mut plain = vec![0u8; width * height * 4];
        runtime
            .scene
            .render_screenshot(&mut plain, width, height, width * 4);
        assert!(noticed == plain, "the notice is not in a screenshot");
        runtime
            .scene
            .set_notice(Some("SCREENSHOT BUSY: TRY AGAIN".into()));
        // A card put back but not painted is down again, as the adapter
        // takes every error to mean.
        runtime.fail_next_repaint();
        assert!(runtime.screenshot(ScreenshotAction::Copy).is_err());
        assert!(!runtime.scene.chooser_visible() && !runtime.scene.modal());
        assert!(runtime.screenshot(ScreenshotAction::Take).unwrap());
        assert!(!runtime.screenshot(ScreenshotAction::Cancel).unwrap());
        runtime.set_status("LOAD 0.00".into()).unwrap();
        assert!(runtime.scene.notice().is_some(), "not yet expired");
        runtime.notice_until = Some(Instant::now() - Duration::from_millis(1));
        runtime.set_status("LOAD 0.00".into()).unwrap();
        assert_eq!(runtime.scene.notice(), None);
        assert_eq!(runtime.notice_until, None);
        runtime
            .screenshot_notice("SCREENSHOT COPIED".into())
            .unwrap();
        assert_eq!(runtime.scene.notice(), Some("SCREENSHOT COPIED"));
    }

    #[test]
    fn print_s_picture_is_an_image_png_selection_this_compositor_serves() {
        use std::io::Read;
        let (_cleanup, mut runtime, events, source, _window) = clipboard_fixture();
        // No writer, nothing could serve it: refused, the client's source
        // kept.
        assert!(runtime
            .own_png(b"\x89PNG picture".to_vec(), Some(source))
            .unwrap_err()
            .contains("writer"));
        let (writer, writes) = mpsc::sync_channel(2);
        runtime.clipboard_writer(Some(writer));
        // A client copied something after the key: its newer selection
        // stands.
        assert!(runtime
            .own_png(b"\x89PNG picture".to_vec(), None)
            .unwrap_err()
            .contains("changed"));
        assert_eq!(runtime.selection_for_client(2).2.unwrap().identity, source);
        assert!(events.try_recv().is_err());
        runtime
            .own_png(b"\x89PNG picture".to_vec(), Some(source))
            .unwrap();
        // The client source it replaced is cancelled.
        assert!(matches!(
            events.try_recv().unwrap(),
            KeyboardDelivery::DataSourceCancelled(cancelled) if cancelled == source
        ));
        // A second copy queued behind the first recorded the same client
        // source, which the first picture has since replaced: the later
        // picture still wins.
        runtime
            .own_png(b"\x89PNG first".to_vec(), Some(source))
            .unwrap();
        runtime
            .own_png(b"\x89PNG picture".to_vec(), Some(source))
            .unwrap();
        assert!(
            events.try_recv().is_err(),
            "client zero is cancelled to no one"
        );
        let (focused, _, offered) = runtime.selection_for_client(2);
        let offered = offered.unwrap();
        assert!(focused);
        assert_eq!(offered.identity.client, 0);
        assert_eq!(*offered.mime_types, ["image/png".to_string()]);
        // A VM export reads text only.
        let revision = runtime.vm_snapshot().unwrap();
        let (_reader, file) = clipboard_endpoint();
        assert!(runtime
            .vm_get(revision, file)
            .unwrap_err()
            .contains("picture"));
        let (mut reader, file) = clipboard_endpoint();
        assert!(runtime
            .send_selection_data(2, offered.identity, "image/png".into(), file)
            .unwrap());
        let mut write = writes.try_recv().unwrap();
        std::io::Write::write_all(&mut write.file, &write.bytes).unwrap();
        drop(write);
        reader.set_nonblocking(false).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"\x89PNG picture");
        // A client's own selection replaces it.
        let (focused, _, _) = runtime.selection_for_client(2);
        assert!(focused);
        runtime.set_selection(2, None).unwrap();
        assert!(runtime.owned_selection.is_none());
    }

    #[test]
    fn clipboard_hold_routes_one_exact_descriptor_only_on_release() {
        use crate::control::ClipboardAction::{Drop, Release, Status};
        use std::io::{Read, Write};
        let (_cleanup, mut runtime, events, source, window) = clipboard_fixture();
        // An ordinary headless session still routes immediately.
        let (_reader, file) = clipboard_endpoint();
        assert!(runtime
            .send_selection_data(2, source, "text/plain".into(), file)
            .unwrap());
        assert!(matches!(
            events.try_recv().unwrap(),
            KeyboardDelivery::DataSourceSend { .. }
        ));
        assert!(runtime.arm_clipboard_hold(7, window).is_err());
        runtime.enable_clipboard_control().unwrap();
        assert!(runtime.enable_clipboard_control().is_err());
        let armed = runtime.arm_clipboard_hold(7, window).unwrap();
        assert_eq!(
            armed,
            format!(
                "td-clipboard-v1 session={:032x} hold=1 window=@{window} state=armed\n",
                7,
            )
        );
        assert!(runtime.arm_clipboard_hold(7, window).is_err());
        assert!(runtime.clipboard_hold(7, 1, Release).is_err());
        let (mut reader, file) = clipboard_endpoint();
        assert!(runtime
            .send_selection_data(2, source, "text/plain".into(), file)
            .unwrap());
        assert_eq!(events.try_recv().err(), Some(TryRecvError::Empty));
        assert_eq!(
            reader.read(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(runtime
            .clipboard_hold(7, 1, Status)
            .unwrap()
            .ends_with("state=held\n"));
        assert!(runtime.clipboard_hold(8, 1, Drop).is_err());
        assert!(runtime.clipboard_hold(7, 2, Drop).is_err());
        let (mut extra, file) = clipboard_endpoint();
        assert!(!runtime
            .send_selection_data(2, source, "text/plain".into(), file)
            .unwrap());
        assert_eq!(extra.read(&mut [0]).unwrap(), 0);
        assert!(runtime
            .clipboard_hold(7, 1, Release)
            .unwrap()
            .ends_with("state=released\n"));
        let KeyboardDelivery::DataSourceSend {
            source: sent,
            mime_type,
            file,
        } = events.try_recv().unwrap()
        else {
            panic!("no source delivery")
        };
        assert_eq!(sent, source);
        assert_eq!(mime_type, "text/plain");
        let mut writer = file.into_file();
        writer.write_all(b"exact payload").unwrap();
        drop(writer);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"exact payload");
        assert!(runtime.clipboard_hold(7, 1, Release).is_err());
        assert!(runtime.clipboard_hold(7, 1, Drop).is_err());
        assert!(runtime
            .arm_clipboard_hold(7, window)
            .unwrap()
            .contains("hold=2 "));
        assert!(runtime.clipboard_hold(7, 1, Status).is_err());
        assert!(runtime
            .clipboard_hold(7, 2, Drop)
            .unwrap()
            .ends_with("state=dropped\n"));
        runtime.clipboard_control.as_mut().unwrap().number = u64::MAX;
        assert!(runtime.arm_clipboard_hold(7, window).is_err());
        assert!(runtime
            .clipboard_hold(7, 2, Status)
            .unwrap()
            .ends_with("state=dropped\n"));
    }

    #[test]
    fn clipboard_hold_drops_descriptors_on_expiry_invalidation_and_explicit_drop() {
        use crate::control::ClipboardAction::{Drop, Release, Status};
        use std::io::Read;
        for cause in [
            "drop",
            "expiry",
            "focus",
            "selection",
            "source",
            "receiver",
            "attention",
        ] {
            let (_cleanup, mut runtime, _events, source, window) = clipboard_fixture();
            runtime.enable_clipboard_control().unwrap();
            runtime.arm_clipboard_hold(7, window).unwrap();
            let (mut reader, file) = clipboard_endpoint();
            assert!(runtime
                .send_selection_data(2, source, "text/plain".into(), file)
                .unwrap());
            match cause {
                "drop" => {
                    runtime.clipboard_hold(7, 1, Drop).unwrap();
                }
                "expiry" => {
                    let deadline = runtime
                        .clipboard_control
                        .as_ref()
                        .unwrap()
                        .hold
                        .as_ref()
                        .unwrap()
                        .deadline;
                    runtime.expire_clipboard_hold(deadline);
                }
                "focus" => {
                    runtime
                        .control_focus(SurfaceKey {
                            client: 1,
                            object: 10,
                        })
                        .unwrap();
                    runtime
                        .control_focus(SurfaceKey {
                            client: 2,
                            object: 30,
                        })
                        .unwrap();
                }
                "selection" => {
                    runtime.clear_selection(source, None).unwrap();
                }
                "source" => {
                    runtime.remove_client(1).unwrap();
                }
                "receiver" => {
                    runtime.remove_client(2).unwrap();
                }
                "attention" => {
                    runtime.enable_attention(true);
                    assert!(runtime.clipboard_hold(7, 1, Release).is_err());
                    runtime.expire_clipboard_hold(std::time::Instant::now());
                    runtime.enable_attention(false);
                }
                _ => panic!("unknown cause"),
            }
            assert_eq!(reader.read(&mut [0]).unwrap(), 0, "{cause}");
            let state = match cause {
                "drop" => "dropped",
                "expiry" => "expired",
                _ => "invalidated",
            };
            assert!(runtime
                .clipboard_hold(7, 1, Status)
                .unwrap()
                .ends_with(&format!("state={state}\n")));
            assert!(runtime.clipboard_hold(7, 1, Release).is_err());
        }
    }

    #[test]
    fn clipboard_hold_refuses_wrong_authority_and_preserves_armed_state_on_invalid_receive() {
        use crate::control::ClipboardAction::{Release, Status};
        use std::io::Read;
        let (_cleanup, mut runtime, _events, source, window) = clipboard_fixture();
        runtime.headless_output = None;
        assert!(runtime.enable_clipboard_control().is_err());
        runtime.headless_output = Some(crate::headless::OutputStamp {
            session: 7,
            output: 0,
        });
        runtime.enable_attention(true);
        assert!(runtime.enable_clipboard_control().is_err());
        runtime.enable_attention(false);
        runtime.enable_clipboard_control().unwrap();
        assert!(runtime.arm_clipboard_hold(8, window).is_err());
        assert!(runtime.arm_clipboard_hold(7, u64::MAX).is_err());
        let other = runtime
            .scene
            .handle(SurfaceKey {
                client: 1,
                object: 10,
            })
            .unwrap();
        assert!(runtime.arm_clipboard_hold(7, other).is_err());
        runtime.arm_clipboard_hold(7, window).unwrap();
        for (receiver, source) in [
            (1, source),
            (
                2,
                DataSourceIdentity {
                    generation: 2,
                    ..source
                },
            ),
        ] {
            let (mut reader, file) = clipboard_endpoint();
            assert!(!runtime
                .send_selection_data(receiver, source, "text/plain".into(), file)
                .unwrap());
            assert_eq!(reader.read(&mut [0]).unwrap(), 0);
            assert!(runtime
                .clipboard_hold(7, 1, Status)
                .unwrap()
                .ends_with("state=armed\n"));
        }
        let (mut reader, file) = clipboard_endpoint();
        runtime
            .send_selection_data(2, source, "text/plain".into(), file)
            .unwrap();
        runtime.unsubscribe_keyboard(1);
        assert!(runtime.clipboard_hold(7, 1, Release).is_err());
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        assert!(runtime
            .clipboard_hold(7, 1, Status)
            .unwrap()
            .ends_with("state=failed\n"));
    }

    #[test]
    fn clipboard_hold_arm_expires_without_receive_or_status_and_cannot_be_revived() {
        use crate::control::ClipboardAction::Status;
        let (_cleanup, mut runtime, events, source, window) = clipboard_fixture();
        runtime.enable_clipboard_control().unwrap();
        runtime.arm_clipboard_hold(7, window).unwrap();
        let deadline = runtime
            .clipboard_control
            .as_ref()
            .unwrap()
            .hold
            .as_ref()
            .unwrap()
            .deadline;
        runtime.expire_clipboard_hold(deadline);
        assert!(runtime
            .clipboard_hold(7, 1, Status)
            .unwrap()
            .ends_with("state=expired\n"));
        let (_reader, file) = clipboard_endpoint();
        assert!(runtime
            .send_selection_data(2, source, "text/plain".into(), file)
            .unwrap());
        assert!(matches!(
            events.try_recv().unwrap(),
            KeyboardDelivery::DataSourceSend { .. }
        ));
        assert!(runtime
            .arm_clipboard_hold(7, window)
            .unwrap()
            .contains("hold=2 "));
        assert_eq!(runtime.clipboard_control.as_ref().unwrap().number, 2);
    }

    #[test]
    fn clipboard_hold_same_client_surface_focus_aba_invalidates_armed_and_held() {
        use crate::control::ClipboardAction::{Release, Status};
        use std::io::Read;
        for held in [false, true] {
            let (_cleanup, mut runtime, events, source, window) = clipboard_fixture();
            let original = SurfaceKey {
                client: 2,
                object: 30,
            };
            let other = SurfaceKey {
                client: 2,
                object: 31,
            };
            runtime.commit(other, surface([7, 8, 9, 0])).unwrap();
            runtime.control_focus(original).unwrap();
            runtime.enable_clipboard_control().unwrap();
            runtime.arm_clipboard_hold(7, window).unwrap();
            let (mut reader, file) = clipboard_endpoint();
            if held {
                assert!(runtime
                    .send_selection_data(2, source, "text/plain".into(), file)
                    .unwrap());
            } else {
                drop(file);
            }
            let revision = runtime.selection_revision;
            runtime.control_focus(other).unwrap();
            runtime.control_focus(original).unwrap();
            assert_eq!(
                runtime.selection_revision, revision,
                "same-client offers need no revision"
            );
            assert_eq!(reader.read(&mut [0]).unwrap(), 0);
            assert!(runtime
                .clipboard_hold(7, 1, Status)
                .unwrap()
                .ends_with("state=invalidated\n"));
            assert!(runtime.clipboard_hold(7, 1, Release).is_err());
            assert!(!events
                .try_iter()
                .any(|event| matches!(event, KeyboardDelivery::DataSourceSend { .. })));
        }
    }

    #[test]
    fn clipboard_hold_lifecycle_wait_closes_expired_endpoint_without_control_traffic() {
        use std::io::Read;
        let (_cleanup, mut runtime, _events, source, window) = clipboard_fixture();
        runtime.enable_clipboard_control().unwrap();
        runtime.arm_clipboard_hold(7, window).unwrap();
        let (mut reader, file) = clipboard_endpoint();
        runtime
            .send_selection_data(2, source, "text/plain".into(), file)
            .unwrap();
        runtime
            .clipboard_control
            .as_mut()
            .unwrap()
            .hold
            .as_mut()
            .unwrap()
            .deadline = std::time::Instant::now();
        reader.set_nonblocking(false).unwrap();
        reader
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let (ended, outcome) = mpsc::channel();
        let peer = std::thread::spawn(move || {
            let result = match reader.read(&mut [0]) {
                Ok(0) => Ok(()),
                other => Err(format!("lifecycle did not close held endpoint: {other:?}")),
            };
            ended.send(result).unwrap();
        });
        crate::headless::clipboard_lifetime(&Mutex::new(runtime), outcome).unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn headless_output_identity_counts_only_completed_paints_and_never_wraps() {
        let cleanup = Cleanup(std::env::temp_dir().join(format!(
            "td-runtime-output-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
        )));
        let mut runtime =
            Runtime::headless(Framebuffer::test_file(&cleanup.0, 120, 80, 480).unwrap(), 7);
        let expected = |output, current| {
            format!(
            "td-output-v1 session=00000000000000000000000000000007 output={output} current={current}\n",
        )
        };
        assert_eq!(runtime.observe_output().unwrap(), expected(0, "no"));
        assert_eq!(runtime.observe_output().unwrap(), expected(0, "no"));
        assert!(runtime.take_writes().is_empty());
        runtime.repaint().unwrap();
        assert_eq!(runtime.observe_output().unwrap(), expected(1, "yes"));
        runtime.defer_repaint();
        assert_eq!(runtime.observe_output().unwrap(), expected(1, "no"));
        runtime.begin_compound_commit().unwrap();
        runtime.repaint().unwrap();
        assert_eq!(runtime.observe_output().unwrap(), expected(1, "no"));
        runtime.finish_compound_commit().unwrap();
        assert_eq!(runtime.observe_output().unwrap(), expected(2, "yes"));
        runtime.fail_next_repaint();
        assert!(runtime.repaint().is_err());
        assert_eq!(runtime.observe_output().unwrap(), expected(2, "no"));
        runtime.flush_paint().unwrap();
        assert_eq!(runtime.observe_output().unwrap(), expected(3, "yes"));
        runtime.capture_public_ppm().unwrap();
        assert_eq!(runtime.observe_output().unwrap(), expected(4, "yes"));
        runtime.headless_output.as_mut().unwrap().output = u64::MAX;
        runtime.take_writes();
        assert!(runtime.repaint().is_err());
        assert!(runtime.take_writes().is_empty());
        assert_eq!(runtime.observe_output().unwrap(), expected(u64::MAX, "no"));
        assert!(runtime.capture_public_ppm().is_err());
    }

    #[test]
    fn client_observations_refuse_stale_failed_pending_and_retired_state() {
        let cleanup = Cleanup(std::env::temp_dir().join(format!(
            "td-runtime-client-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
        )));
        let mut runtime =
            Runtime::headless(Framebuffer::test_file(&cleanup.0, 120, 80, 480).unwrap(), 7);
        let key = SurfaceKey {
            client: 3,
            object: 5,
        };
        runtime
            .register_client_resources(3, Arc::new(ClientResourceHighWater::default()))
            .unwrap();
        assert!(runtime
            .register_client_resources(3, Arc::new(ClientResourceHighWater::default()))
            .is_err());
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let handle = runtime.scene.handle(key).unwrap();
        assert!(runtime
            .observe_client(7, handle)
            .unwrap()
            .contains("commit=0 output=1 current=no"));
        assert!(runtime.observe_client(8, handle).is_err());
        assert!(runtime.observe_client(7, handle + 1).is_err());
        let number = runtime.begin_client_commit(3).unwrap();
        assert!(runtime.finish_client_commit(3, Some(2)).is_err());
        runtime.finish_client_commit(3, number).unwrap();
        assert!(runtime.finish_client_commit(3, number).is_err());
        let current = runtime.observe_client(7, handle).unwrap();
        assert!(current.contains("commit=1 output=1 current=yes"));
        runtime
            .register_client_resources(4, Arc::new(ClientResourceHighWater::default()))
            .unwrap();
        let other = runtime.begin_client_commit(4).unwrap();
        runtime.finish_client_commit(4, other).unwrap();
        assert_eq!(runtime.observe_client(7, handle).unwrap(), current);
        runtime.unregister_client_resources(4);
        runtime.begin_compound_commit().unwrap();
        assert!(runtime
            .observe_client(7, handle)
            .unwrap()
            .ends_with("current=no\n"));
        runtime.finish_compound_commit().unwrap();
        runtime.defer_repaint();
        assert!(runtime
            .observe_client(7, handle)
            .unwrap()
            .ends_with("current=no\n"));
        runtime.fail_next_repaint();
        assert!(runtime.repaint().is_err());
        assert!(runtime
            .observe_client(7, handle)
            .unwrap()
            .ends_with("current=no\n"));
        runtime.repaint().unwrap();
        runtime.begin_client_commit(3).unwrap();
        // Even a successful fresh paint cannot repair a failed transaction.
        runtime.capture_public_ppm().unwrap();
        assert!(runtime
            .observe_client(7, handle)
            .unwrap()
            .ends_with("current=no\n"));
        runtime.finish_client_commit(3, Some(2)).unwrap();
        assert!(runtime
            .observe_client(7, handle)
            .unwrap()
            .ends_with("current=yes\n"));
        runtime.headless_commits.get_mut(&3).unwrap().number = u64::MAX;
        let exhausted = runtime.observe_client(7, handle).unwrap();
        assert!(runtime.begin_client_commit(3).is_err());
        assert_eq!(runtime.headless_commits.get(&3).unwrap().number, u64::MAX);
        assert_eq!(runtime.observe_client(7, handle).unwrap(), exhausted);
        runtime.enable_attention(true);
        assert!(runtime.observe_client(7, handle).is_err());
        runtime.enable_attention(false);
        runtime.unregister_client_resources(3);
        assert!(runtime.headless_commits.is_empty());
        assert!(runtime.observe_client(7, handle).is_err());
        assert!(runtime.begin_client_commit(3).is_err());
        runtime.headless_output = None;
        assert_eq!(runtime.begin_client_commit(3).unwrap(), None);
        runtime.finish_client_commit(3, None).unwrap();
        assert!(runtime.observe_client(7, handle).is_err());
    }

    #[test]
    fn input_receipt_counter_refuses_exhaustion_and_out_of_sequence_completion() {
        let cleanup = Cleanup(std::env::temp_dir().join(format!(
            "td-runtime-action-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
        )));
        let mut runtime =
            Runtime::headless(Framebuffer::test_file(&cleanup.0, 120, 80, 480).unwrap(), 7);
        assert!(runtime.prepare_input_action(8).is_err());
        assert_eq!(runtime.prepare_input_action(7).unwrap(), 1);
        assert!(runtime.finish_input_action(2).is_err());
        assert_eq!(runtime.headless_action, 0);
        assert_eq!(
            runtime.finish_input_action(1).unwrap(),
            "td-action-v1 session=00000000000000000000000000000007 action=1\n"
        );
        assert!(runtime.finish_input_action(1).is_err());
        assert_eq!(runtime.prepare_input_action(7).unwrap(), 2);
        runtime.headless_action = u64::MAX;
        assert!(runtime.prepare_input_action(7).is_err());
        assert!(runtime.finish_input_action(0).is_err());
        assert_eq!(runtime.headless_action, u64::MAX);
        assert!(runtime.take_writes().is_empty());
        runtime.headless_output = None;
        assert!(runtime.prepare_input_action(7).is_err());
    }

    #[test]
    fn pending_or_failed_paints_cannot_reuse_an_earlier_submission() {
        let cleanup = Cleanup(std::env::temp_dir().join(format!(
            "td-runtime-stale-submission-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )));
        let mut runtime =
            Runtime::new(Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap());
        runtime.repaint().unwrap();
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));
        runtime.fail_next_repaint();
        assert!(runtime.repaint().is_err());
        assert_eq!(runtime.last_submission(), None);
        runtime.flush_paint().unwrap();
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));

        runtime.defer_repaint();
        assert_eq!(runtime.last_submission(), None);
        runtime.flush_paint().unwrap();
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));

        runtime.begin_compound_commit().unwrap();
        runtime.repaint().unwrap();
        assert_eq!(runtime.last_submission(), None);
        runtime.finish_compound_commit().unwrap();
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));

        runtime.begin_compound_commit().unwrap();
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        assert_eq!(runtime.last_submission(), None);
        runtime.fail_next_repaint();
        assert!(runtime.finish_compound_commit().is_err());
        assert_eq!(runtime.last_submission(), None);
        runtime.fail_next_repaint();
        assert!(runtime.flush_paint().is_err());
        assert_eq!(runtime.last_submission(), None);
        runtime.flush_paint().unwrap();
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));
    }

    fn flips(log: &Mutex<crate::drm::testing::CrtcLog>) -> usize {
        log.lock()
            .unwrap()
            .calls
            .iter()
            .filter(|call| matches!(call, crate::drm::testing::CrtcCall::Flip { .. }))
            .count()
    }

    /// A lease nothing holds ends with the paint that stopped showing its
    /// buffer, not before: on a queued backend that is the flip's
    /// completion. Held again before then, it does not end at all.
    #[test]
    fn a_lease_ends_when_the_paint_without_its_buffer_is_on_glass() {
        let (chain, _log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        runtime
            .register_client_resources(1, Arc::new(ClientResourceHighWater::default()))
            .unwrap();
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        let ceiling = BufferCeiling {
            host_bytes: usize::MAX,
            device_bytes: usize::MAX,
        };
        let buffer = Arc::new(crate::buffer::DmabufBuffer::for_test(8, 8, 4096));
        let show = |runtime: &mut Runtime, serial| {
            let token = runtime
                .lease_dmabuf(1, 60, serial, buffer.charge(), ceiling)
                .unwrap();
            runtime.begin_compound_commit().unwrap();
            runtime
                .commit(key, Surface::dmabuf(Arc::clone(&buffer), Some(token)))
                .unwrap();
            runtime.finish_compound_commit().unwrap();
        };
        let replace = |runtime: &mut Runtime, color| {
            runtime.begin_compound_commit().unwrap();
            runtime.commit(key, surface(color)).unwrap();
            runtime.finish_compound_commit().unwrap();
        };
        show(&mut runtime, 7);
        let first = crate::drm::FIRST_FLIP;
        runtime.output_event(OutputEvent::Presented(first)).unwrap();
        assert_eq!(runtime.leased_bytes(1), 4096);

        replace(&mut runtime, [1, 2, 3, 0]);
        assert!(runtime.take_lease_releases(1).is_empty(), "before its flip");
        assert_eq!(runtime.leased_bytes(1), 4096);
        runtime
            .output_event(OutputEvent::Presented(first.next()))
            .unwrap();
        assert_eq!(
            runtime
                .take_lease_releases(1)
                .into_iter()
                .collect::<Vec<_>>(),
            [(60, 7)]
        );
        assert_eq!(runtime.leased_bytes(1), 0);

        // Shown, replaced, and shown again before the replacing flip lands:
        // the buffer is busy throughout and nothing is given back.
        show(&mut runtime, 8);
        runtime
            .output_event(OutputEvent::Presented(first.next().next()))
            .unwrap();
        replace(&mut runtime, [4, 5, 6, 0]);
        show(&mut runtime, 8);
        for frame in [
            first.next().next().next(),
            first.next().next().next().next(),
        ] {
            runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        }
        assert!(runtime.take_lease_releases(1).is_empty());
        assert_eq!(runtime.leased_bytes(1), 4096);

        // Ended, and committed again before the worker took the release:
        // the release is no longer owed.
        replace(&mut runtime, [7, 8, 9, 0]);
        let next = first.next().next().next().next().next();
        runtime.output_event(OutputEvent::Presented(next)).unwrap();
        assert_eq!(runtime.leased_bytes(1), 0);
        show(&mut runtime, 8);
        assert!(runtime.take_lease_releases(1).is_empty());
        assert_eq!(runtime.leased_bytes(1), 4096);
    }

    /// One flip at a time. A paint requested while one is in flight is OWED,
    /// however many are requested, and the completion takes exactly one.
    #[test]
    fn a_queued_frame_owes_later_paints_until_its_completion_takes_one() {
        let (chain, log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let first = crate::drm::FIRST_FLIP;
        assert_eq!(runtime.last_submission(), Some(Submission::Queued(first)));
        assert_eq!(runtime.frame_in_flight(), Some(first));
        assert_eq!(flips(&log), 1);

        // The pointer is drawn, so each move is a different picture.
        for at in [30, 60] {
            runtime
                .pointer_frame(1, at, at, &[], PointerScroll::default())
                .unwrap();
            runtime.flush_paint().unwrap();
        }
        assert_eq!(flips(&log), 1, "a second flip was queued over the first");
        assert!(runtime.paint_pending());
        assert_eq!(runtime.last_submission(), None);

        runtime.output_event(OutputEvent::Presented(first)).unwrap();
        let second = first.next();
        assert_eq!(flips(&log), 2);
        assert_eq!(runtime.frame_in_flight(), Some(second));
        assert!(!runtime.paint_pending());
        assert_eq!(runtime.last_submission(), Some(Submission::Queued(second)));

        // Nothing owed this time, so the completion settles the answer.
        runtime
            .output_event(OutputEvent::Presented(second))
            .unwrap();
        assert_eq!(flips(&log), 2);
        assert_eq!(runtime.frame_in_flight(), None);
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));
    }

    /// Idle input turns the display off once nothing is in flight; asleep,
    /// every paint is owed rather than flipped, and input wakes it by a
    /// modeset onto the scene as it is then, never the stale front.
    #[test]
    fn idle_input_sleeps_the_display_and_input_wakes_it_with_the_current_scene() {
        use crate::drm::testing::CrtcCall;
        let (chain, log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        // The test chain is a virtual one; give it hardware's limit.
        runtime.set_idle_sleep(Some(crate::drm::IDLE_SLEEP));
        let start = Instant::now();
        runtime.input_activity(start);
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let first = crate::drm::FIRST_FLIP;
        let idle = start + crate::drm::IDLE_SLEEP;
        runtime.display_idle_tick(start + Duration::from_secs(60));
        runtime.display_idle_tick(idle);
        assert!(!runtime.display_asleep(), "slept with a frame in flight");
        runtime.output_event(OutputEvent::Presented(first)).unwrap();
        runtime.display_idle_tick(idle - Duration::from_secs(1));
        assert!(!runtime.display_asleep(), "slept before the idle limit");
        runtime.display_idle_tick(idle);
        assert!(runtime.display_asleep());
        assert_eq!(log.lock().unwrap().calls.last(), Some(&CrtcCall::Off));

        // A client's commit and then a lock (a lid close) while dark: the
        // lock surface is the first frame the wake lights.
        runtime.commit(key, surface([9, 8, 7, 0])).unwrap();
        runtime.scene.lock();
        runtime.owed_damage = Damage::Whole;
        runtime.repaint().unwrap();
        runtime.output_watchdog(idle).unwrap();
        assert_eq!(flips(&log), 1, "a paint reached a dark CRTC");
        assert!(runtime.paint_pending());
        assert_eq!(runtime.last_submission(), None);

        // A wake whose modeset fails stays dark with its paint owed, and
        // the watchdog's next tick lights it.
        log.lock().unwrap().fail_next_set = true;
        assert!(runtime.input_activity(idle + Duration::from_secs(1)));
        assert!(!runtime.display_asleep());
        assert!(runtime.paint_pending());
        assert_eq!(log.lock().unwrap().calls.last(), Some(&CrtcCall::Off));
        runtime.output_watchdog(idle).unwrap();
        assert!(!runtime.input_activity(idle + Duration::from_secs(1)));
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&CrtcCall::Set {
                fb_id: 41,
                cursor: crate::drm::CursorState::Hidden
            })
        );
        assert!(!runtime.paint_pending());
        assert_eq!(runtime.frame_in_flight(), None);
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));
        // The modeset lit the frame rendered after the wake: its pixels are
        // what a re-render of the current, locked, scene gives.
        assert!(runtime.scene.locked());
        let width = runtime.width();
        let height = runtime.height();
        let mut current = vec![0u8; width * height * 4];
        runtime
            .scene
            .render_display(&mut current, width, height, width * 4)
            .unwrap();
        let chain = runtime
            .backend
            .as_any_mut()
            .downcast_mut::<crate::drm::testing::TestChain>()
            .unwrap();
        assert_eq!(chain.front_index(), 0);
        assert_eq!(&chain.buffer(0)[..current.len()], &current[..]);
    }

    /// The menu's `D` sleeps the display at the next tick without waiting
    /// for the idle limit, even on a virtual display, but never under the
    /// trusted screen.
    #[test]
    fn a_requested_sleep_waits_for_the_trusted_screen_to_close() {
        use crate::drm::testing::CrtcCall;
        let (chain, log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        let now = Instant::now();
        runtime.display_idle_tick(now + Duration::from_secs(3600));
        assert!(!runtime.display_asleep(), "a virtual display slept idle");
        runtime.request_display_sleep();
        runtime.scene.set_attention(true);
        runtime.display_idle_tick(now);
        assert!(!runtime.display_asleep(), "slept under the trusted screen");
        runtime.scene.set_attention(false);
        runtime.scene.finish_attention_close();
        runtime.display_idle_tick(now);
        assert!(runtime.display_asleep());
        assert_eq!(log.lock().unwrap().calls.last(), Some(&CrtcCall::Off));
        runtime.input_activity(now);
        assert!(!runtime.display_asleep());
        // Taken once: the next tick leaves the woken display on.
        runtime.display_idle_tick(now);
        assert!(!runtime.display_asleep());

        // Input after the trusted screen closed withdraws a `D` not yet
        // taken; input while it is up (the `D` key's own release) does not.
        runtime.request_display_sleep();
        runtime.input_activity(now);
        runtime.display_idle_tick(now);
        assert!(!runtime.display_asleep(), "input did not withdraw the D");
        runtime.scene.set_attention(true);
        runtime.request_display_sleep();
        runtime.input_activity(now);
        runtime.scene.set_attention(false);
        runtime.scene.finish_attention_close();
        runtime.display_idle_tick(now);
        assert!(runtime.display_asleep(), "the D's release withdrew it");
    }

    /// A remote viewer is paced by frames on glass, so attaching one wakes
    /// the display and neither idling nor `D` sleeps it while attached.
    #[test]
    fn an_attached_viewer_keeps_the_display_on() {
        let (chain, _log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        runtime.set_idle_sleep(Some(crate::drm::IDLE_SLEEP));
        let now = Instant::now();
        runtime.request_display_sleep();
        runtime.display_idle_tick(now);
        assert!(runtime.display_asleep());
        assert!(runtime.attach_desktop());
        assert!(!runtime.display_asleep(), "attaching left the display dark");
        runtime.request_display_sleep();
        runtime.display_idle_tick(now + Duration::from_secs(3600));
        assert!(!runtime.display_asleep(), "slept under an attached viewer");
        runtime.detach_desktop().unwrap();
        runtime.display_idle_tick(now);
        assert!(!runtime.display_asleep(), "a dropped D outlived the viewer");
    }

    /// A completion the runtime never queued is refused, and one that
    /// arrives after the watchdog recovered its frame is late, not wrong.
    #[test]
    fn a_stalled_flip_is_recovered_and_its_late_completion_ignored() {
        let (chain, log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        let first = crate::drm::FIRST_FLIP;
        assert!(runtime
            .output_event(OutputEvent::Presented(first.next()))
            .is_err());

        let queued = Instant::now();
        runtime.output_watchdog(queued).unwrap();
        assert_eq!(runtime.frame_in_flight(), Some(first), "recovered early");

        let late = queued + FLIP_DEADLINE + Duration::from_secs(1);
        log.lock().unwrap().fail_next_set = true;
        runtime.output_watchdog(late).unwrap();
        assert_eq!(
            runtime.frame_in_flight(),
            Some(first),
            "a failed recovery released it"
        );

        runtime.output_watchdog(late).unwrap();
        assert_eq!(
            log.lock().unwrap().calls.last(),
            Some(&crate::drm::testing::CrtcCall::Set {
                fb_id: 42,
                cursor: crate::drm::CursorState::Hidden
            })
        );
        assert_eq!(runtime.frame_in_flight(), None);
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));
        runtime.output_event(OutputEvent::Presented(first)).unwrap();
        assert_eq!(runtime.frame_in_flight(), None);
        // Accepted late once: the kernel sends one completion per flip.
        assert!(runtime.output_event(OutputEvent::Presented(first)).is_err());
        assert!(runtime
            .output_event(OutputEvent::Presented(first.next()))
            .is_err());
    }

    /// The realistic late completion: a paint was owed across the stall, so
    /// recovery queues the next frame at once and the recovered frame's
    /// completion arrives while THAT one is in flight.
    #[test]
    fn a_late_completion_behind_the_next_frame_does_not_release_it() {
        let (chain, _log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        runtime
            .pointer_frame(1, 30, 30, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        assert!(runtime.paint_pending());
        let first = crate::drm::FIRST_FLIP;
        let second = first.next();
        let late = Instant::now() + FLIP_DEADLINE + Duration::from_secs(1);
        runtime.output_watchdog(late).unwrap();
        assert_eq!(runtime.frame_in_flight(), Some(second));

        runtime.output_event(OutputEvent::Presented(first)).unwrap();
        assert_eq!(
            runtime.frame_in_flight(),
            Some(second),
            "the late one released the next"
        );
        runtime
            .output_event(OutputEvent::Presented(second))
            .unwrap();
        assert_eq!(runtime.frame_in_flight(), None);
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));
    }

    /// Recovery failing is retried, and ends the watchdog only in a row.
    #[test]
    fn repeated_failed_recoveries_are_an_error_only_in_a_row() {
        let (chain, log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        let late = Instant::now() + FLIP_DEADLINE + Duration::from_secs(1);
        for _ in 1..MAX_FAILED_RECOVERIES {
            log.lock().unwrap().fail_next_set = true;
            runtime.output_watchdog(late).unwrap();
        }
        log.lock().unwrap().fail_next_set = true;
        assert!(runtime.output_watchdog(late).is_err());
        assert_eq!(runtime.frame_in_flight(), Some(crate::drm::FIRST_FLIP));
    }

    /// A burst of late completions after more stalls than are remembered,
    /// as a paused guest delivers: every one is late, none is unknown, and
    /// the frame in flight is untouched until its own arrives.
    #[test]
    fn late_completions_beyond_the_remembered_stalls_are_still_late() {
        let (chain, _log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        let mut stalled = Vec::new();
        for at in 0..=MAX_RECOVERED_FRAMES {
            // Relative motion: alternate, so the pointer never pins at an edge.
            let at = if at % 2 == 0 { 7 } else { -7 };
            runtime
                .pointer_frame(1, at, at, &[], PointerScroll::default())
                .unwrap();
            runtime.flush_paint().unwrap();
            stalled.push(runtime.frame_in_flight().unwrap());
            let late = Instant::now() + FLIP_DEADLINE + Duration::from_secs(1);
            runtime.output_watchdog(late).unwrap();
        }
        let current = runtime.frame_in_flight().unwrap();
        for frame in stalled {
            runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        }
        assert_eq!(runtime.frame_in_flight(), Some(current));
        assert!(runtime
            .output_event(OutputEvent::Presented(current.next()))
            .is_err());
    }

    /// The count is per stalled frame and consecutive: a completion, or a
    /// recovery that succeeds, starts it again.
    #[test]
    fn a_completion_or_a_recovery_resets_the_failed_recovery_count() {
        let (chain, log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        for (at, heal) in [(30, "completion"), (60, "recovery")] {
            runtime
                .pointer_frame(1, at, at, &[], PointerScroll::default())
                .unwrap();
            runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
            runtime.flush_paint().unwrap();
            let late = Instant::now() + FLIP_DEADLINE + Duration::from_secs(1);
            for _ in 1..MAX_FAILED_RECOVERIES {
                log.lock().unwrap().fail_next_set = true;
                runtime.output_watchdog(late).unwrap();
            }
            let stalled = runtime.frame_in_flight().unwrap();
            match heal {
                "completion" => runtime
                    .output_event(OutputEvent::Presented(stalled))
                    .unwrap(),
                _ => runtime.output_watchdog(late).unwrap(),
            }
            assert_eq!(runtime.frame_in_flight(), None, "{heal}");
        }
        // Two more failures on a fresh stall are still below the limit.
        runtime
            .pointer_frame(1, 90, 90, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        let late = Instant::now() + FLIP_DEADLINE + Duration::from_secs(1);
        for _ in 1..MAX_FAILED_RECOVERIES {
            log.lock().unwrap().fail_next_set = true;
            runtime.output_watchdog(late).unwrap();
        }
        assert!(runtime.frame_in_flight().is_some());
    }

    /// A paint the completion owes and fails is a failed paint, not a failed
    /// completion: the completion is accepted, the paint stays owed, and the
    /// watchdog's next tick takes it.
    #[test]
    fn an_owed_paint_that_fails_after_a_completion_stays_owed_for_the_watchdog() {
        let (chain, log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        runtime
            .pointer_frame(1, 30, 30, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        log.lock().unwrap().fail_next_flip = true;
        runtime
            .output_event(OutputEvent::Presented(crate::drm::FIRST_FLIP))
            .unwrap();
        assert_eq!(runtime.frame_in_flight(), None);
        assert!(runtime.paint_pending());

        runtime.output_watchdog(Instant::now()).unwrap();
        assert_eq!(
            runtime.frame_in_flight(),
            Some(crate::drm::FIRST_FLIP.next())
        );
        assert!(!runtime.paint_pending());
    }

    /// fbdev never queues, so every completion is one it cannot place.
    #[test]
    fn a_backend_that_never_queued_refuses_every_completion() {
        let cleanup = Cleanup(std::env::temp_dir().join(format!(
            "td-runtime-no-queue-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )));
        let mut runtime =
            Runtime::new(Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap());
        runtime.repaint().unwrap();
        assert!(runtime
            .output_event(OutputEvent::Presented(crate::drm::FIRST_FLIP))
            .is_err());
        runtime
            .output_watchdog(Instant::now() + FLIP_DEADLINE + Duration::from_secs(1))
            .unwrap();
    }

    /// Under a backend that queues, readiness and cursor evidence wait for
    /// the completion of the paint that shows them, and are judged against
    /// what reached the glass rather than what was composed.
    #[test]
    fn application_evidence_waits_for_its_frame_to_reach_the_glass() {
        let (chain, _log) = crate::drm::testing::chain(800, 600);
        let mut runtime = Runtime::new(chain);
        let (wake, ready) = mpsc::sync_channel(1);
        let (cursor_wake, cursor_ready) = mpsc::sync_channel(1);
        runtime
            .watch_application_with_cursor(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
                cursor_wake,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
        let key = SurfaceKey {
            client: 7,
            object: 11,
        };
        lend_application_resources(&mut runtime, key.client);
        runtime
            .set_application_id(key, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(key, Some(application_content_surface()), None, None)
            .unwrap();
        assert_eq!(
            ready.try_recv(),
            Err(TryRecvError::Empty),
            "readiness was published while its frame was only queued"
        );
        let shown = runtime.frame_in_flight().unwrap();
        runtime.output_event(OutputEvent::Presented(shown)).unwrap();
        assert_eq!(ready.try_recv().unwrap().content_pixels, [5_000; 2]);

        while let Some(frame) = runtime.frame_in_flight() {
            runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        }
        let cursor = SurfaceKey {
            client: key.client,
            object: 31,
        };
        // Inside a compound, as every wl_surface.commit is: the repaint is
        // only owed to the compound, and the evidence must name its paint.
        runtime.begin_compound_commit().unwrap();
        runtime
            .set_cursor(
                cursor.client,
                Some(CursorRequest {
                    surface: cursor.object,
                    hotspot_x: 1,
                    hotspot_y: 2,
                }),
            )
            .unwrap();
        runtime
            .commit_cursor(
                cursor,
                Surface::from_shm_pixels(4, 5, vec![9; 4 * 5 * 4], SHM_XRGB8888).unwrap(),
                (0, 0),
            )
            .unwrap();
        assert_eq!(
            cursor_ready.try_recv(),
            Err(TryRecvError::Empty),
            "cursor evidence named a paint the compound had not made"
        );
        runtime.finish_compound_commit().unwrap();
        assert_eq!(cursor_ready.try_recv(), Err(TryRecvError::Empty));
        // A paint owed when the cursor's frame lands, as under a client that
        // animates: the evidence is sent then, not put off to a quiet frame.
        let drawn = runtime.frame_in_flight().unwrap();
        // Whole damage flips even an unchanged frame, so the owed paint is
        // queued rather than answered on the spot.
        runtime.owed_damage = Damage::Whole;
        runtime.defer_repaint();
        runtime.output_event(OutputEvent::Presented(drawn)).unwrap();
        assert!(runtime.frame_in_flight().is_some());
        assert_eq!(
            cursor_ready.try_recv().unwrap(),
            ApplicationCursorEvidence {
                app_id: "org.mozilla.firefox".to_string(),
                width: 4,
                height: 5,
            }
        );
    }

    /// What each commit asked of the cursor plane, in order: `None` for a
    /// clear and the corner for an image. Commits that left the plane as it
    /// was are skipped.
    fn cursor_calls(log: &Mutex<crate::drm::testing::CrtcLog>) -> Vec<Option<(i32, i32)>> {
        log.lock()
            .unwrap()
            .calls
            .iter()
            .filter_map(crate::drm::testing::CrtcCall::cursor)
            .map(|cursor| match cursor {
                crate::drm::CursorState::Hidden => None,
                crate::drm::CursorState::Shown { x, y, .. } => Some((x, y)),
            })
            .collect()
    }

    /// Complete every frame queued, and those queued by the completions.
    fn land_frames(runtime: &mut Runtime) {
        while let Some(frame) = runtime.frame_in_flight() {
            runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        }
    }

    /// A runtime on a 120x80 chain with a 64-pixel cursor plane, one window
    /// mapped and its frame landed, so the plane shows td's cross.
    fn plane_runtime() -> (Runtime, Arc<Mutex<crate::drm::testing::CrtcLog>>) {
        let (chain, log) = crate::drm::testing::chain_with_cursor(120, 80, 64);
        let mut runtime = Runtime::new(chain);
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        land_frames(&mut runtime);
        (runtime, log)
    }

    #[test]
    fn gpu_reset_before_or_during_wake_withholds_keys_and_receipts() {
        use crate::output::ResetState::*;
        for during in [false, true] {
            let (mut runtime, log) = plane_runtime();
            let now = Instant::now();
            runtime.request_display_sleep();
            runtime.display_idle_tick(now);
            let before = log.lock().unwrap().calls.len();
            if during {
                log.lock().unwrap().reset_on_set = Some(InProgress);
            } else {
                log.lock().unwrap().reset = InProgress;
            }
            let due = runtime.paints + 1;
            assert!(runtime.input_activity(now));
            assert!(runtime.input_activity(now));
            assert_eq!(
                log.lock().unwrap().calls.len(),
                before + usize::from(during)
            );
            assert!(runtime.backend.completed().is_none());
            assert!(runtime.paint_pending() && runtime.resetting);
            assert!(!runtime.presented.reached(due));
            log.lock().unwrap().reset = Repaint;
            runtime.output_watchdog(now).unwrap();
            if during {
                assert!(runtime.input_activity(now));
                assert!(!runtime.presented.reached(due));
            }
            land_frames(&mut runtime);
            assert!(runtime.presented.reached(due));
            assert!(!runtime.input_activity(now));
        }
    }

    #[test]
    fn gpu_reset_clears_a_stalled_cursor_and_does_not_charge_a_resetting_modeset() {
        use crate::drm::testing::CrtcCall;
        use crate::output::ResetState;
        let (mut runtime, log) = plane_runtime();
        runtime
            .pointer_frame(1, 30, 20, &[], PointerScroll::default())
            .unwrap();
        assert!(runtime.frame_in_flight().is_some());
        assert!(cursor_calls(&log).last().unwrap().is_some());
        {
            let mut driver = log.lock().unwrap();
            driver.reset = ResetState::Repaint;
            driver.fail_next_set = true;
            driver.reset_on_set = Some(ResetState::InProgress);
        }
        let due = Instant::now() + FLIP_DEADLINE;
        runtime.output_watchdog(due).unwrap();
        assert!(runtime.resetting);
        assert!(runtime.frame_in_flight().is_some());
        assert_eq!(runtime.failed_recoveries, 0);
        log.lock().unwrap().reset = ResetState::Repaint;
        runtime.output_watchdog(due).unwrap();
        assert!(log.lock().unwrap().calls.iter().any(|call| matches!(
            call,
            CrtcCall::Set {
                cursor: crate::drm::CursorState::Hidden,
                ..
            }
        )));
        land_frames(&mut runtime);
        assert!(cursor_calls(&log).last().unwrap().is_some());
    }

    #[test]
    fn gpu_reset_that_finishes_inside_a_failed_modeset_does_not_exhaust_retries() {
        let (chain, log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        runtime.repaint().unwrap();
        runtime.failed_recoveries = MAX_FAILED_RECOVERIES - 1;
        log.lock().unwrap().fail_next_set = true;
        log.lock().unwrap().reset_on_set = Some(crate::output::ResetState::Repaint);
        let due = Instant::now() + FLIP_DEADLINE;
        runtime.output_watchdog(due).unwrap();
        assert_eq!(runtime.failed_recoveries, MAX_FAILED_RECOVERIES - 1);
        assert!(!runtime.resetting && runtime.paint_pending());
        runtime.output_watchdog(due).unwrap();
        land_frames(&mut runtime);
        assert_eq!(runtime.failed_recoveries, 0);
    }

    #[test]
    fn gpu_reset_during_stall_recovery_or_query_error_supplies_no_receipt() {
        for fail_query in [false, true] {
            let (chain, log) = crate::drm::testing::chain(120, 80);
            let mut runtime = Runtime::new(chain);
            runtime.repaint().unwrap();
            let due = runtime.current_epoch();
            let frame = runtime.frame_in_flight().unwrap();
            log.lock().unwrap().fail_query = fail_query;
            log.lock().unwrap().reset_on_set = Some(crate::output::ResetState::Repaint);
            assert_eq!(
                runtime
                    .output_watchdog(Instant::now() + FLIP_DEADLINE)
                    .is_err(),
                fail_query
            );
            let late = runtime.output_event_at(OutputEvent::Presented(frame), None);
            if fail_query {
                assert!(late.is_err());
            } else {
                assert!(!late.unwrap());
            }
            assert!(!runtime.presented.reached(due));
            assert!(runtime.backend.completed().is_none());
        }
    }

    #[test]
    fn gpu_reset_repaints_an_idle_screen_and_reloads_the_cursor_after_repair() {
        let (mut runtime, log) = plane_runtime();
        let now = Instant::now();
        let before = flips(&log);
        log.lock().unwrap().reset = crate::output::ResetState::InProgress;
        runtime.output_watchdog(now).unwrap();
        runtime.repaint().unwrap();
        assert!(runtime.paint_pending());
        assert!(runtime.backend.completed().is_none());
        assert_eq!(flips(&log), before);
        log.lock().unwrap().reset = crate::output::ResetState::Repaint;
        runtime.output_watchdog(now).unwrap();
        assert_eq!(flips(&log), before + 1);
        assert!(log.lock().unwrap().recovering);
        assert_eq!(cursor_calls(&log).last(), Some(&None));
        land_frames(&mut runtime);
        assert!(!log.lock().unwrap().recovering);
        assert!(cursor_calls(&log).last().unwrap().is_some());
        assert!(runtime.backend.completed().is_some());
        runtime.output_watchdog(now).unwrap();
        assert_eq!(flips(&log), before + 2);
    }

    #[test]
    fn gpu_reset_retires_the_old_flip_without_a_presentation_receipt() {
        for stalled in [false, true] {
            let (chain, log) = crate::drm::testing::chain(120, 80);
            let mut runtime = Runtime::new(chain);
            runtime.repaint().unwrap();
            let first = runtime.frame_in_flight().unwrap();
            let due = runtime.current_epoch();
            log.lock().unwrap().reset = crate::output::ResetState::Repaint;
            if stalled {
                runtime.output_watchdog(Instant::now()).unwrap();
                runtime
                    .output_watchdog(Instant::now() + FLIP_DEADLINE)
                    .unwrap();
            }
            runtime.output_event(OutputEvent::Presented(first)).unwrap();
            assert!(!runtime.presented.reached(due));
            assert_eq!(runtime.frame_in_flight(), Some(first.next()));
            land_frames(&mut runtime);
            assert!(runtime.presented.reached(due));
        }
    }

    #[test]
    fn gpu_reset_while_dark_waits_for_input() {
        let (mut runtime, log) = plane_runtime();
        let now = Instant::now();
        runtime.request_display_sleep();
        runtime.display_idle_tick(now);
        let before = log.lock().unwrap().calls.len();
        log.lock().unwrap().reset = crate::output::ResetState::Repaint;
        runtime.output_watchdog(now).unwrap();
        assert!(runtime.display_asleep() && runtime.paint_pending());
        assert_eq!(log.lock().unwrap().calls.len(), before);
        assert!(runtime.input_activity(now));
        land_frames(&mut runtime);
        assert!(runtime.backend.completed().is_some());
    }

    /// Motion the cursor plane shows is a position-only commit, with no
    /// paint; motion while one is in flight waits for it and is coalesced;
    /// and the plane shows nothing before a frame without the pointer is on
    /// glass.
    #[test]
    fn pointer_motion_on_the_cursor_plane_is_a_move_and_no_frame() {
        use crate::drm::testing::CrtcCall;
        let (chain, log) = crate::drm::testing::chain_with_cursor(120, 80, 64);
        let mut runtime = Runtime::new(chain);
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        assert_eq!(cursor_calls(&log), [], "shown before its frame landed");
        land_frames(&mut runtime);
        assert_eq!(cursor_calls(&log), [Some((-6, -6))]);
        let (painted, committed) = (runtime.paints, log.lock().unwrap().calls.len());
        for (dx, dy) in [(30, 20), (5, 5)] {
            runtime
                .pointer_frame(1, dx, dy, &[], PointerScroll::default())
                .unwrap();
            runtime.flush_paint().unwrap();
        }
        // The first move is in flight; the second waits for it.
        assert_eq!(cursor_calls(&log)[1..], [Some((24, 14))]);
        land_frames(&mut runtime);
        // Not even a frame identical to the one on glass is rendered.
        assert_eq!(runtime.paints, painted, "pointer motion rendered a frame");
        assert!(!runtime.paint_pending());
        assert_eq!(cursor_calls(&log)[1..], [Some((24, 14)), Some((29, 19))]);
        assert!(log.lock().unwrap().calls[committed..]
            .iter()
            .all(|call| matches!(
                call,
                CrtcCall::Flip {
                    fb_id: None,
                    cursor: Some(_),
                    ..
                }
            )));
    }

    const VSYNC_PERIOD: Duration = Duration::from_micros(16_667);

    /// A 60 Hz vblank the tests land frames on: each completion is the next
    /// vblank, read as it comes, with the runtime's clock 1 ms after.
    struct Vsync {
        base: Instant,
        micros: u64,
        sequence: u32,
    }

    impl Vsync {
        fn last(&self) -> Instant {
            self.base + Duration::from_micros(self.micros)
        }

        /// `deadline` is the margin before the next vblank, to the clock's
        /// microsecond.
        fn assert_deadline(&self, deadline: Instant) {
            let expected = self.last() + VSYNC_PERIOD - crate::frame_clock::CURSOR_COMMIT_MARGIN;
            let apart = deadline
                .saturating_duration_since(expected)
                .max(expected.saturating_duration_since(deadline));
            assert!(
                apart < Duration::from_micros(2),
                "{deadline:?} vs {expected:?}"
            );
        }

        fn land(&mut self, runtime: &mut Runtime) -> usize {
            let mut landed = 0;
            while let Some(frame) = runtime.frame_in_flight() {
                self.micros += 16_667;
                self.sequence += 1;
                runtime.test_now = Some(self.last() + Duration::from_millis(1));
                runtime
                    .output_event_at(
                        OutputEvent::Presented(frame),
                        Some((
                            crate::frame_clock::VblankStamp {
                                micros: 7_000_000 + self.micros,
                                sequence: self.sequence,
                            },
                            self.last(),
                        )),
                    )
                    .unwrap();
                landed += 1;
            }
            landed
        }
    }

    /// A plane runtime on a 60 Hz mode whose frame clock has the phase: a
    /// window mapped and the pointer on the plane, both landed on vblanks.
    fn clocked_plane_runtime() -> (Runtime, Arc<Mutex<crate::drm::testing::CrtcLog>>, Vsync) {
        let (chain, log) = crate::drm::testing::chain_with_cursor(120, 80, 64);
        let mut runtime = Runtime::new(chain.with_period(VSYNC_PERIOD));
        let mut vsync = Vsync {
            base: Instant::now(),
            micros: 0,
            sequence: 500,
        };
        runtime.test_now = Some(vsync.base);
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        // The frame, then the pointer's first image, which goes at once:
        // one vblank is no phase.
        assert_eq!(vsync.land(&mut runtime), 2);
        assert_eq!(cursor_calls(&log), [Some((-6, -6))]);
        assert_eq!(runtime.cursor_deadline, None);
        (runtime, log, vsync)
    }

    fn calls_since(
        log: &Mutex<crate::drm::testing::CrtcLog>,
        from: usize,
    ) -> Vec<crate::drm::testing::CrtcCall> {
        log.lock().unwrap().calls[from..].to_vec()
    }

    /// Motion and a client frame within one refresh interval are ONE commit:
    /// the move waits for the deadline before the next vblank, and the
    /// frame owed first carries it.
    #[test]
    fn motion_and_a_client_frame_in_one_interval_are_one_commit() {
        use crate::drm::testing::CrtcCall;
        let (mut runtime, log, mut vsync) = clocked_plane_runtime();
        let from = log.lock().unwrap().calls.len();
        runtime
            .pointer_frame(1, 30, 20, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        assert_eq!(
            calls_since(&log, from),
            [],
            "the move went before the deadline"
        );
        vsync.assert_deadline(runtime.cursor_deadline.unwrap());
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([4, 5, 6, 0]),
            )
            .unwrap();
        let calls = calls_since(&log, from);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(matches!(
            calls[0],
            CrtcCall::Flip {
                fb_id: Some(_),
                cursor: Some(crate::drm::CursorState::Shown { x: 24, y: 14, .. }),
                ..
            }
        ));
        // The deadline finds the move gone with the frame.
        let deadline = runtime.cursor_deadline.unwrap_or(vsync.last());
        runtime.test_now = Some(deadline);
        runtime.frame_clock_tick(deadline);
        assert_eq!(vsync.land(&mut runtime), 1);
        assert_eq!(calls_since(&log, from).len(), 1);
    }

    /// Motion alone is at most one commit per vblank, each at the deadline
    /// before it, coalescing every move since the last.
    #[test]
    fn motion_alone_is_at_most_one_commit_per_vblank() {
        use crate::drm::testing::CrtcCall;
        let (mut runtime, log, mut vsync) = clocked_plane_runtime();
        let (from, painted) = (log.lock().unwrap().calls.len(), runtime.paints);
        for (dx, dy) in [(30, 20), (5, 5), (1, 1)] {
            runtime
                .pointer_frame(1, dx, dy, &[], PointerScroll::default())
                .unwrap();
            runtime.flush_paint().unwrap();
        }
        assert_eq!(calls_since(&log, from), []);
        let deadline = runtime.cursor_deadline.unwrap();
        runtime.test_now = Some(deadline - Duration::from_millis(1));
        runtime.frame_clock_tick(deadline - Duration::from_millis(1));
        assert_eq!(
            calls_since(&log, from),
            [],
            "a tick before the deadline committed"
        );
        runtime.test_now = Some(deadline);
        runtime.frame_clock_tick(deadline);
        assert_eq!(cursor_calls(&log)[1..], [Some((30, 20))]);
        // In flight: more motion waits for the vblank, then the next deadline.
        runtime
            .pointer_frame(1, 2, 2, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        assert_eq!(calls_since(&log, from).len(), 1);
        assert_eq!(vsync.land(&mut runtime), 1);
        assert_eq!(
            calls_since(&log, from).len(),
            1,
            "a move went before its deadline"
        );
        let deadline = runtime.cursor_deadline.unwrap();
        vsync.assert_deadline(deadline);
        runtime.test_now = Some(deadline);
        runtime.frame_clock_tick(deadline);
        assert_eq!(cursor_calls(&log)[1..], [Some((30, 20)), Some((32, 22))]);
        assert!(calls_since(&log, from).iter().all(|call| matches!(
            call,
            CrtcCall::Flip {
                fb_id: None,
                cursor: Some(_),
                ..
            }
        )));
        assert_eq!(runtime.paints, painted, "motion rendered a frame");
    }

    /// A move inside the margin before the vblank goes at once: waiting
    /// would only make the vblank after.
    #[test]
    fn motion_inside_the_margin_commits_at_once() {
        let (mut runtime, log, vsync) = clocked_plane_runtime();
        runtime.test_now = Some(vsync.last() + VSYNC_PERIOD - Duration::from_millis(1));
        runtime
            .pointer_frame(1, 30, 20, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        assert_eq!(cursor_calls(&log)[1..], [Some((24, 14))]);
        assert_eq!(runtime.cursor_deadline, None);
    }

    /// A clear is never put off for the frame clock, even with a move's
    /// deadline pending: the clear is committed at its request.
    #[test]
    fn a_clear_is_not_put_off_by_the_frame_clock() {
        let moved = || {
            let (mut runtime, log, _vsync) = clocked_plane_runtime();
            runtime
                .pointer_frame(1, 30, 20, &[], PointerScroll::default())
                .unwrap();
            runtime.flush_paint().unwrap();
            assert!(runtime.cursor_deadline.is_some());
            (runtime, log)
        };
        // A repaint's clear goes with its commit.
        let (mut runtime, log) = moved();
        runtime.set_cursor(1, None).unwrap();
        assert_eq!(cursor_calls(&log).last(), Some(&None), "the clear waited");
        assert_eq!(runtime.cursor_deadline, None);
        // A clear staged with no paint, as a withheld resume's or a still-lit
        // sleep's, replacing the move: flushed at once.
        let (mut runtime, log) = moved();
        let commits = log.lock().unwrap().calls.len();
        runtime.backend.hide_cursor();
        runtime.flush_cursor();
        assert_eq!(log.lock().unwrap().calls.len(), commits + 1);
        assert_eq!(cursor_calls(&log).last(), Some(&None), "the clear waited");
        assert_eq!(runtime.cursor_deadline, None);
    }

    /// Motion does not delay a client: its frame is queued at its commit,
    /// not behind a cursor commit, and its callbacks are answered at the
    /// first vblank.
    #[test]
    fn motion_does_not_delay_a_clients_frame_callbacks() {
        let (mut runtime, _log, mut vsync) = clocked_plane_runtime();
        let (_wake, _stop) = runtime.subscribe(1).unwrap().split();
        runtime
            .pointer_frame(1, 30, 20, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([4, 5, 6, 0]),
            )
            .unwrap();
        assert!(!runtime.paint_pending(), "the client's frame waited");
        let now = runtime.clock_now();
        assert!(runtime.pace_frame_callbacks(1, vec![40], now).is_empty());
        assert_eq!(vsync.land(&mut runtime), 1);
        let now = runtime.clock_now();
        assert_eq!(runtime.take_presented_callbacks(1, now).0, [40]);
    }

    /// A private screen clears the plane at the request, in or before the
    /// commit of the frame that shows it, and takes no motion; the plane
    /// shows again only once the public frame after it is on glass.
    #[test]
    fn a_private_screen_clears_the_cursor_plane_until_the_public_frame_lands() {
        use crate::drm::testing::CrtcCall;
        let (mut runtime, log) = plane_runtime();
        let origin = crate::input::test_origin();
        runtime.enable_attention(true);
        let before = log.lock().unwrap().calls.len();
        runtime.attention(&origin, true).unwrap();
        let opened = log.lock().unwrap().calls[before..].to_vec();
        assert!(
            matches!(
                opened.first(),
                Some(CrtcCall::Flip {
                    cursor: Some(crate::drm::CursorState::Hidden),
                    ..
                })
            ),
            "the attention screen was queued without the plane's clear: {opened:?}"
        );
        land_frames(&mut runtime);
        runtime
            .pointer_frame(1, 7, 7, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        land_frames(&mut runtime);
        assert_eq!(cursor_calls(&log).last(), Some(&None));

        runtime.attention(&origin, false).unwrap();
        assert!(runtime.frame_in_flight().is_some());
        assert_eq!(
            cursor_calls(&log).last(),
            Some(&None),
            "shown over the attention screen still on glass"
        );
        land_frames(&mut runtime);
        assert!(matches!(cursor_calls(&log).last(), Some(Some(_))));
    }

    /// Under a viewport the pointer scales with the scene, so the frame
    /// draws it and the plane is cleared with it; without one the plane
    /// takes it back once a frame without it lands.
    #[test]
    fn a_viewport_draws_the_pointer_into_the_frame() {
        let (mut runtime, log) = plane_runtime();
        let admission = crate::allocation::Alloc::UNLIMITED;
        let viewport = crate::desktop_viewport::Viewport::new(
            &admission,
            crate::output::OutputDimensions {
                width: 640,
                height: 480,
            },
            runtime.backend.dimensions(),
        )
        .unwrap();
        runtime.install_desktop_viewport(Some(viewport), 1).unwrap();
        assert_eq!(cursor_calls(&log).last(), Some(&None));
        assert!(!runtime.scene.pointer_on_plane());
        land_frames(&mut runtime);
        let painted = runtime.paints;
        runtime
            .pointer_frame(1, 9, 9, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        land_frames(&mut runtime);
        assert!(
            runtime.paints > painted,
            "a drawn pointer moved without a frame"
        );
        assert_eq!(cursor_calls(&log).last(), Some(&None));

        runtime.install_desktop_viewport(None, 2).unwrap();
        assert_eq!(cursor_calls(&log).last(), Some(&None));
        land_frames(&mut runtime);
        assert!(matches!(cursor_calls(&log).last(), Some(Some(_))));
    }

    /// The off commit clears the cursor plane with the CRTC, nothing shows
    /// while it is dark, and the plane shows again only after the frame
    /// that wakes it.
    #[test]
    fn a_sleeping_display_clears_the_cursor_plane_until_its_wake_lands() {
        use crate::drm::testing::CrtcCall;
        let (mut runtime, log) = plane_runtime();
        let now = Instant::now();
        runtime.request_display_sleep();
        runtime.display_idle_tick(now);
        assert!(runtime.display_asleep());
        let slept = log.lock().unwrap().calls.clone();
        assert_eq!(
            slept.last(),
            Some(&CrtcCall::Off),
            "the display did not go dark"
        );
        assert!(runtime.input_activity(now));
        assert!(!runtime.display_asleep());
        land_frames(&mut runtime);
        let woke = log.lock().unwrap().calls[slept.len()..].to_vec();
        let lit = woke.iter().position(|call| {
            *call
                == CrtcCall::Set {
                    fb_id: 41,
                    cursor: crate::drm::CursorState::Hidden,
                }
        });
        let shown = woke.iter().position(|call| {
            matches!(
                call,
                CrtcCall::Flip {
                    cursor: Some(crate::drm::CursorState::Shown { .. }),
                    ..
                }
            )
        });
        assert!(
            matches!((lit, shown), (Some(lit), Some(shown)) if lit < shown),
            "the cursor plane was shown before the wake lit the CRTC: {woke:?}"
        );
    }

    /// A refused cursor change gives the pointer back to the frame for
    /// good: the plane is cleared by the frame repainted with the pointer,
    /// and later motion paints and asks nothing of the plane.
    #[test]
    fn a_refused_cursor_request_draws_the_pointer_into_the_frame() {
        let (mut runtime, log) = plane_runtime();
        let painted = runtime.paints;
        log.lock().unwrap().fail_next_cursor = true;
        runtime
            .pointer_frame(1, 9, 9, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        assert_eq!(runtime.scene.cursor_plane(), None);
        assert_eq!(runtime.paints, painted + 1);
        land_frames(&mut runtime);
        assert_eq!(cursor_calls(&log).last(), Some(&None), "left showing");
        let asked = cursor_calls(&log).len();
        runtime
            .pointer_frame(1, 9, 9, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        land_frames(&mut runtime);
        assert_eq!(runtime.paints, painted + 2);
        assert_eq!(
            cursor_calls(&log).len(),
            asked,
            "a refused plane was asked again"
        );
    }

    /// On the cursor plane a client's cursor is evidence once the plane
    /// shows it: once the commit carrying it lands, which staging it does
    /// not prove. A plane that refuses it leaves the evidence to the frame
    /// that draws it.
    #[test]
    fn cursor_evidence_on_the_plane_follows_the_plane() {
        for refused in [false, true] {
            let (chain, log) = crate::drm::testing::chain_with_cursor(400, 300, 64);
            let mut runtime = Runtime::new(chain);
            let (wake, ready) = mpsc::sync_channel(1);
            let (cursor_wake, cursor_ready) = mpsc::sync_channel(1);
            runtime
                .watch_application_with_cursor(
                    "org.mozilla.firefox".to_string(),
                    APPLICATION_CONTENT_RGBS,
                    wake,
                    cursor_wake,
                    Arc::new(AtomicBool::new(false)),
                )
                .unwrap();
            let key = SurfaceKey {
                client: 7,
                object: 11,
            };
            lend_application_resources(&mut runtime, key.client);
            runtime
                .set_application_id(key, "org.mozilla.firefox")
                .unwrap();
            runtime
                .apply_commit(key, Some(application_content_surface()), None, None)
                .unwrap();
            land_frames(&mut runtime);
            assert_eq!(ready.try_recv().unwrap().content_pixels, [5_000; 2]);
            let cursor = SurfaceKey {
                client: key.client,
                object: 31,
            };
            log.lock().unwrap().fail_next_cursor = refused;
            runtime.begin_compound_commit().unwrap();
            runtime
                .set_cursor(
                    cursor.client,
                    Some(CursorRequest {
                        surface: cursor.object,
                        hotspot_x: 1,
                        hotspot_y: 2,
                    }),
                )
                .unwrap();
            runtime
                .commit_cursor(
                    cursor,
                    Surface::from_shm_pixels(4, 5, vec![9; 4 * 5 * 4], SHM_XRGB8888).unwrap(),
                    (0, 0),
                )
                .unwrap();
            assert_eq!(cursor_ready.try_recv(), Err(TryRecvError::Empty));
            runtime.finish_compound_commit().unwrap();
            assert_eq!(
                cursor_ready.try_recv(),
                Err(TryRecvError::Empty),
                "evidence before the commit showing the cursor landed ({refused})"
            );
            if refused {
                assert_eq!(runtime.scene.cursor_plane(), None);
            } else {
                let last = log
                    .lock()
                    .unwrap()
                    .calls
                    .iter()
                    .filter_map(crate::drm::testing::CrtcCall::cursor)
                    .next_back();
                assert!(matches!(
                    last,
                    Some(crate::drm::CursorState::Shown {
                        hot_x: 1,
                        hot_y: 2,
                        ..
                    })
                ));
            }
            land_frames(&mut runtime);
            let evidence = ApplicationCursorEvidence {
                app_id: "org.mozilla.firefox".to_string(),
                width: 4,
                height: 5,
            };
            assert_eq!(cursor_ready.try_recv().unwrap(), evidence, "{refused}");
        }
    }

    /// A cursor too large for the plane hands the pointer back to the frame,
    /// and its evidence waits for the frame that draws it to land.
    #[test]
    fn cursor_evidence_after_a_hand_over_to_the_frame_waits_for_it() {
        let (chain, log) = crate::drm::testing::chain_with_cursor(400, 300, 64);
        let mut runtime = Runtime::new(chain);
        let (wake, ready) = mpsc::sync_channel(1);
        let (cursor_wake, cursor_ready) = mpsc::sync_channel(1);
        runtime
            .watch_application_with_cursor(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
                cursor_wake,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
        let key = SurfaceKey {
            client: 7,
            object: 11,
        };
        lend_application_resources(&mut runtime, key.client);
        runtime
            .set_application_id(key, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(key, Some(application_content_surface()), None, None)
            .unwrap();
        land_frames(&mut runtime);
        assert_eq!(ready.try_recv().unwrap().content_pixels, [5_000; 2]);
        assert!(matches!(cursor_calls(&log).last(), Some(Some(_))));
        runtime
            .set_cursor(
                key.client,
                Some(CursorRequest {
                    surface: 31,
                    hotspot_x: 0,
                    hotspot_y: 0,
                }),
            )
            .unwrap();
        let side = 65;
        runtime
            .commit_cursor(
                SurfaceKey {
                    client: key.client,
                    object: 31,
                },
                Surface::from_shm_pixels(side, side, vec![9; side * side * 4], SHM_XRGB8888)
                    .unwrap(),
                (0, 0),
            )
            .unwrap();
        assert_eq!(cursor_calls(&log).last(), Some(&None));
        assert!(runtime.frame_in_flight().is_some());
        assert_eq!(
            cursor_ready.try_recv(),
            Err(TryRecvError::Empty),
            "evidence named a cursor neither the plane nor a landed frame shows"
        );
        land_frames(&mut runtime);
        assert_eq!(
            cursor_ready.try_recv().unwrap(),
            ApplicationCursorEvidence {
                app_id: "org.mozilla.firefox".to_string(),
                width: side,
                height: side,
            }
        );
    }

    /// Readiness whose frame lands while the attention overlay covers the
    /// window is refused then, and not lost: closing the overlay re-scans the
    /// candidates, so an idle application that commits nothing more is still
    /// found ready.
    #[test]
    fn readiness_covered_when_its_frame_lands_is_found_when_uncovered() {
        let (chain, _log) = crate::drm::testing::chain(800, 600);
        let mut runtime = Runtime::new(chain);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let key = SurfaceKey {
            client: 7,
            object: 11,
        };
        lend_application_resources(&mut runtime, key.client);
        runtime
            .set_application_id(key, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(key, Some(application_content_surface()), None, None)
            .unwrap();
        let origin = crate::input::test_origin();
        runtime.enable_attention(true);
        runtime.attention(&origin, true).unwrap();
        while let Some(frame) = runtime.frame_in_flight() {
            runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        }
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));

        runtime.attention(&origin, false).unwrap();
        while let Some(frame) = runtime.frame_in_flight() {
            runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        }
        assert_eq!(ready.try_recv().unwrap().content_pixels, [5_000; 2]);
    }

    fn unlock_request() -> crate::authority::consent::Request {
        use crate::authority::consent::{Operation, Request, Role};
        Request::new(
            [1; 32],
            1000,
            Operation::Unlock {
                role: Role::Primary,
            },
        )
        .unwrap()
    }

    #[test]
    fn a_refused_prompt_spends_the_attention_lifetimes_attempt() {
        let (chain, _) = crate::drm::testing::chain(800, 600);
        let mut runtime = Runtime::new(chain);
        let origin = crate::input::test_origin();
        runtime.enable_attention(true);
        runtime.attention(&origin, true).unwrap();
        let request = unlock_request();
        runtime.admission = crate::allocation::Alloc::new(0);
        assert!(runtime
            .begin_attention_presentation(&origin, request.clone(), None)
            .err()
            .unwrap()
            .is_empty());
        assert!(runtime.scene.attention_request().is_none());
        assert!(runtime
            .begin_attention_presentation(&origin, request, None)
            .err()
            .unwrap()
            .contains("exact operation step"));
    }

    /// A trusted prompt under a backend that queues is presented only once
    /// ITS paint is on glass: not at submission, and not at the completion
    /// of the flip that was already in flight when it was prepared.
    #[test]
    fn a_trusted_prompt_waits_for_its_own_frame() {
        let (chain, log) = crate::drm::testing::chain(800, 600);
        let mut runtime = Runtime::new(chain);
        let origin = crate::input::test_origin();
        runtime.enable_attention(true);
        runtime.attention(&origin, true).unwrap();
        let overlay = runtime.frame_in_flight().unwrap();
        let request = unlock_request();
        runtime.admission = crate::allocation::Alloc::new(1);
        let presentation = runtime
            .begin_attention_presentation(&origin, request.clone(), None)
            .unwrap();
        assert!(presentation.wait(Instant::now()).is_err());

        runtime
            .output_event(OutputEvent::Presented(overlay))
            .unwrap();
        let prompt = runtime.frame_in_flight().unwrap();
        assert_ne!(prompt, overlay);
        assert!(
            presentation.wait(Instant::now()).is_err(),
            "the overlay's completion stood in for the prompt's"
        );

        log.lock().unwrap().reset = crate::output::ResetState::Repaint;
        runtime.output_watchdog(Instant::now()).unwrap();
        assert!(!runtime
            .output_event_at(OutputEvent::Presented(prompt), None)
            .unwrap());
        assert!(presentation.wait(Instant::now()).is_err());
        land_frames(&mut runtime);
        presentation.wait(Instant::now()).unwrap();
        let receipt = runtime.finish_attention_presentation(presentation).unwrap();
        assert_eq!(receipt.into_request(), request);
    }

    /// An attention screen set while a flip is in flight is owed, and on
    /// glass only once its own paint completes, not the earlier flip.
    #[test]
    fn notice_confirmations_keep_their_own_completion_cutoff() {
        let clock = Arc::new(PresentationClock::default());
        let deferred = clock.notice(2);
        clock.publish_at(1, Some(10));
        assert!(!deferred.answers(30));
        clock.publish_at(2, Some(20));
        assert!(!deferred.answers(19));
        assert!(!deferred.answers(20));
        assert!(deferred.answers(21));
        let synchronous = clock.notice(2);
        assert!(!synchronous.answers(20));
        assert!(synchronous.answers(21));
        clock.publish_at(3, Some(40));
        assert!(deferred.answers(21));
        assert!(synchronous.answers(21));
        let unreadable = clock.notice(4);
        clock.publish_at(4, None);
        assert!(!unreadable.answers(u128::MAX));
    }

    #[test]
    fn an_attention_screen_is_on_glass_only_with_its_own_frame() {
        let (chain, _log) = crate::drm::testing::chain(800, 600);
        let mut runtime = Runtime::new(chain);
        let origin = crate::input::test_origin();
        runtime.enable_attention(true);
        runtime.attention(&origin, true).unwrap();
        let overlay = runtime.frame_in_flight().unwrap();
        let shown = runtime
            .attention_notice(&origin, crate::attention::Notice::LoginKeys)
            .unwrap();
        assert!(!shown.on_glass());
        runtime
            .output_event(OutputEvent::Presented(overlay))
            .unwrap();
        assert!(!shown.on_glass(), "the overlay's completion stood in");
        let screen = runtime.frame_in_flight().unwrap();
        assert_ne!(screen, overlay);
        runtime
            .output_event(OutputEvent::Presented(screen))
            .unwrap();
        assert!(shown.on_glass());
    }

    /// A prompt withdrawn while its frame is in flight is no receipt, and
    /// one whose frame never lands is withdrawn when the wait gives up.
    #[test]
    fn a_trusted_prompt_that_does_not_land_is_no_receipt() {
        let (chain, _log) = crate::drm::testing::chain(800, 600);
        let mut runtime = Runtime::new(chain);
        let origin = crate::input::test_origin();
        runtime.enable_attention(true);
        runtime.attention(&origin, true).unwrap();
        while let Some(frame) = runtime.frame_in_flight() {
            runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        }

        let withdrawn = runtime
            .begin_attention_presentation(&origin, unlock_request(), None)
            .unwrap();
        runtime.drain_attention(&origin).unwrap();
        while let Some(frame) = runtime.frame_in_flight() {
            runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        }
        withdrawn.wait(Instant::now()).unwrap();
        assert!(runtime.finish_attention_presentation(withdrawn).is_err());

        runtime.attention(&origin, false).unwrap();
        runtime.attention(&origin, true).unwrap();
        while let Some(frame) = runtime.frame_in_flight() {
            runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        }
        let stalled = runtime
            .begin_attention_presentation(&origin, unlock_request(), None)
            .unwrap();
        assert!(runtime.scene.attention_request().is_some());
        assert!(stalled.wait(Instant::now()).is_err());
        let request = stalled.request().clone();
        assert!(
            runtime.finish_attention_presentation(stalled).is_err(),
            "a visible prompt whose paint is not on glass was receipted"
        );
        runtime.abandon_attention_presentation(&request);
        assert!(runtime.scene.attention_request().is_none());
        assert!(runtime.paint_pending());
    }

    /// A prompt whose paint fails is no presentation, and is withdrawn. One
    /// whose flip stalls lands by the watchdog's recovery, which reads the
    /// CRTC back before calling the frame shown, so it is a receipt.
    #[test]
    fn a_failed_prompt_is_withdrawn_and_a_recovered_one_lands() {
        let (chain, log) = crate::drm::testing::chain(800, 600);
        let mut runtime = Runtime::new(chain);
        let origin = crate::input::test_origin();
        runtime.enable_attention(true);
        runtime.attention(&origin, true).unwrap();
        while let Some(frame) = runtime.frame_in_flight() {
            runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        }
        log.lock().unwrap().fail_next_flip = true;
        assert!(runtime
            .begin_attention_presentation(&origin, unlock_request(), None)
            .is_err());
        assert!(runtime.scene.attention_request().is_none());
        assert!(runtime.paint_pending());

        runtime.attention(&origin, false).unwrap();
        runtime.attention(&origin, true).unwrap();
        while let Some(frame) = runtime.frame_in_flight() {
            runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        }
        let request = unlock_request();
        let presentation = runtime
            .begin_attention_presentation(&origin, request.clone(), None)
            .unwrap();
        assert!(presentation.wait(Instant::now()).is_err());
        let late = Instant::now() + FLIP_DEADLINE + Duration::from_secs(1);
        runtime.output_watchdog(late).unwrap();
        presentation.wait(Instant::now()).unwrap();
        let receipt = runtime.finish_attention_presentation(presentation).unwrap();
        assert_eq!(receipt.into_request(), request);
    }

    /// Frame callbacks are answered at once when their commit's paint is on
    /// glass, held while it is in flight, and handed back in order once it
    /// lands, with the client's configure worker woken to send them.
    #[test]
    fn frame_callbacks_wait_for_the_paint_that_shows_their_commit() {
        let (chain, _log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        let (wake, _stop) = runtime.subscribe(3).unwrap().split();
        assert!(wake.try_recv().is_ok(), "the subscription is primed");
        let now = Instant::now();
        assert_eq!(runtime.pace_frame_callbacks(3, vec![40], now), [40]);

        runtime
            .pointer_frame(1, 10, 10, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        let shown = runtime.frame_in_flight().unwrap();
        assert!(runtime
            .pace_frame_callbacks(3, vec![50, 51], now)
            .is_empty());
        assert_eq!(runtime.paced_frame_callbacks(3), 2);
        assert_eq!(
            runtime.take_presented_callbacks(3, now + Duration::from_secs(1)),
            (vec![], None),
            "only presentation can release callbacks for an in-flight paint"
        );
        while wake.try_recv().is_ok() {}

        runtime.output_event(OutputEvent::Presented(shown)).unwrap();
        assert!(wake.try_recv().is_ok(), "the landing woke the worker");
        // Due now, but behind held ones: queued, so they stay in order.
        assert!(runtime.pace_frame_callbacks(3, vec![52], now).is_empty());
        assert_eq!(runtime.take_presented_callbacks(3, now).0, [50, 51, 52]);
        // Taken but not yet written: still counted, and not overtaken.
        assert_eq!(runtime.paced_frame_callbacks(3), 3);
        assert!(runtime.pace_frame_callbacks(3, vec![54], now).is_empty());
        runtime.presented_callbacks_sent(3, 3);
        assert_eq!(runtime.paced_frame_callbacks(3), 1);
        let (shown, deadline) = runtime.take_presented_callbacks(3, now);
        assert!(shown.is_empty());
        assert_eq!(
            runtime.take_presented_callbacks(3, deadline.unwrap()).0,
            [54]
        );
        runtime.presented_callbacks_sent(3, 1);
        assert_eq!(runtime.paced_frame_callbacks(3), 0);

        runtime
            .pointer_frame(1, -10, -10, &[], PointerScroll::default())
            .unwrap();
        runtime.flush_paint().unwrap();
        assert!(runtime.pace_frame_callbacks(3, vec![53], now).is_empty());
        assert_eq!(runtime.paced_frame_callbacks(3), 1);

        runtime.unsubscribe(3);
        assert_eq!(runtime.paced_frame_callbacks(3), 0);
    }

    #[test]
    fn repeated_callbacks_on_an_idle_output_wait_without_painting() {
        let (chain, _log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        let (_wake, _stop) = runtime.subscribe(3).unwrap().split();
        let now = Instant::now();
        assert_eq!(runtime.pace_frame_callbacks(3, vec![40], now), [40]);
        assert!(runtime.pace_frame_callbacks(3, vec![41], now).is_empty());
        assert!(runtime.pace_frame_callbacks(3, vec![42], now).is_empty());
        let (early, deadline) = runtime.take_presented_callbacks(3, now);
        assert!(early.is_empty());
        let deadline = deadline.unwrap();
        assert_eq!(deadline - now, Duration::from_nanos(16_666_666));
        let (_, still_waiting) =
            runtime.take_presented_callbacks(3, deadline - Duration::from_nanos(1));
        assert_eq!(still_waiting, Some(deadline));
        assert_eq!(
            runtime.take_presented_callbacks(3, deadline),
            (vec![41, 42], None)
        );
        runtime.presented_callbacks_sent(3, 2);
        assert_eq!(
            runtime.take_presented_callbacks(3, deadline),
            (vec![], None)
        );
        assert!(runtime.frame_in_flight().is_none());
        assert_eq!(runtime.paints, 0);
    }

    #[test]
    fn identical_repaints_do_not_supply_a_refresh_tick() {
        let (chain, _log) = crate::drm::testing::chain(120, 80);
        let mut runtime = Runtime::new(chain);
        let (_wake, _stop) = runtime.subscribe(3).unwrap().split();
        let now = Instant::now();
        runtime.repaint().unwrap();
        let frame = runtime.frame_in_flight().unwrap();
        runtime.output_event(OutputEvent::Presented(frame)).unwrap();
        assert_eq!(runtime.pace_frame_callbacks(3, vec![40], now), [40]);
        runtime.repaint().unwrap();
        assert_eq!(runtime.last_submission(), Some(Submission::Presented));
        assert!(runtime.frame_in_flight().is_none());
        assert!(runtime.pace_frame_callbacks(3, vec![41], now).is_empty());
    }

    /// The wait is made without the runtime lock: a completion delivered
    /// under that lock on another thread is what releases it.
    #[test]
    fn a_prompt_waiter_does_not_hold_the_runtime_lock() {
        let (chain, _log) = crate::drm::testing::chain(800, 600);
        let runtime = Arc::new(Mutex::new(Runtime::new(chain)));
        let origin = crate::input::test_origin();
        let presentation = {
            let mut runtime = runtime.lock().unwrap();
            runtime.enable_attention(true);
            runtime.attention(&origin, true).unwrap();
            while let Some(frame) = runtime.frame_in_flight() {
                runtime.output_event(OutputEvent::Presented(frame)).unwrap();
            }
            runtime
                .begin_attention_presentation(&origin, unlock_request(), None)
                .unwrap()
        };
        let waiter = std::thread::spawn(move || {
            presentation
                .wait(Instant::now() + Duration::from_secs(10))
                .map(|()| presentation)
        });
        let prompt = runtime.lock().unwrap().frame_in_flight().unwrap();
        runtime
            .lock()
            .unwrap()
            .output_event(OutputEvent::Presented(prompt))
            .unwrap();
        let presentation = waiter.join().unwrap().unwrap();
        runtime
            .lock()
            .unwrap()
            .finish_attention_presentation(presentation)
            .unwrap();
    }

    #[test]
    fn a_failed_paint_keeps_the_whole_output_owed_for_the_next_one() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-owed-damage-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.repaint().unwrap();
        runtime.take_writes();

        // The repair gesture, with the paint it asks for failing. The debt is
        // the runtime's now rather than the backend's shadow copy, so this is
        // what pins that it is cleared only on success: hoisting the clear
        // above the paint leaves the next frame a band instead of the whole
        // image, and nothing else in the suite notices.
        runtime.fail_next_repaint();
        assert!(runtime.command(Command::Focus(Direction::Left)).is_err());
        runtime.clear_repaint_failure();
        assert_eq!(runtime.take_writes(), vec![]);

        runtime.repaint().unwrap();
        assert_eq!(runtime.take_writes(), vec![(0, 120 * 4 * 80)]);
    }

    #[test]
    fn a_failed_flush_leaves_the_paint_owed_so_teardown_retries_it() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-failed-flush-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.repaint().unwrap();
        runtime.take_writes();

        runtime
            .pointer_frame(1, 5, 5, &[], PointerScroll::default())
            .unwrap();
        runtime.fail_next_repaint();
        assert!(runtime.flush_paint().is_err());
        // Settling on a failed paint would close the device showing the pointer
        // where it no longer is, with nothing left to say so.
        assert!(runtime.paint_pending());
        assert_eq!(runtime.take_writes(), vec![]);

        runtime.flush_paint().unwrap();
        assert!(!runtime.paint_pending());
        assert_eq!(runtime.take_writes().len(), 1);
    }

    #[test]
    fn a_failed_repaint_owes_the_screen_even_when_no_pointer_moved() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-failed-repaint-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.fail_next_repaint();
        assert!(runtime.repaint().is_err());
        assert!(runtime.paint_pending());
        runtime.flush_paint().unwrap();
        assert!(!runtime.paint_pending());
    }

    #[test]
    fn a_repaint_from_another_source_settles_the_deferred_pointer_paint() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-settled-paint-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime
            .pointer_frame(1, 4, 4, &[], PointerScroll::default())
            .unwrap();
        assert!(runtime.paint_pending());
        runtime
            .commit(
                SurfaceKey {
                    client: 1,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        // The commit painted the scene the motion had already updated.
        assert!(!runtime.paint_pending());
        runtime.take_writes();
        runtime.flush_paint().unwrap();
        assert_eq!(runtime.take_writes(), vec![]);
    }

    #[test]
    fn launcher_actions_repaint_without_mutating_layout() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-launcher-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 640, 240, 640 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.repaint().unwrap();
        let layout = runtime.layout_snapshot();
        let hidden = fs::read(&cleanup.0).unwrap();

        assert_eq!(runtime.launcher(LauncherAction::Open).unwrap(), None);
        let first = fs::read(&cleanup.0).unwrap();
        assert_ne!(first, hidden);
        assert!(Arc::ptr_eq(&layout, &runtime.layout_snapshot()));

        assert_eq!(runtime.launcher(LauncherAction::Previous).unwrap(), None);
        let second = fs::read(&cleanup.0).unwrap();
        assert_ne!(second, first);
        assert_eq!(runtime.launcher(LauncherAction::Activate).unwrap(), None);
        assert_eq!(fs::read(&cleanup.0).unwrap(), hidden);

        runtime.launcher(LauncherAction::Open).unwrap();
        assert_eq!(
            runtime.launcher(LauncherAction::Activate).unwrap(),
            Some(LaunchRequest::Terminal)
        );
        assert_eq!(fs::read(&cleanup.0).unwrap(), hidden);
    }

    #[test]
    fn launcher_repaint_failure_restores_visibility_and_activation() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-launcher-failure-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 640, 240, 640 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.repaint().unwrap();
        runtime.launcher(LauncherAction::Open).unwrap();
        assert!(runtime.launcher_visible());

        runtime.framebuffer_for_test().fail_next_paint();
        assert!(runtime.launcher(LauncherAction::Activate).is_err());
        assert!(runtime.launcher_visible());
        assert_eq!(
            runtime.launcher(LauncherAction::Activate).unwrap(),
            Some(LaunchRequest::Terminal)
        );
        assert!(!runtime.launcher_visible());
    }

    #[test]
    fn layout_notifications_are_bounded_deduplicated_and_stoppable() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-subscription-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe(7).unwrap();
        let (receiver, stop) = subscription.split();
        receiver.try_recv().unwrap();

        runtime
            .commit(
                SurfaceKey {
                    client: 7,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        runtime
            .commit(
                SurfaceKey {
                    client: 7,
                    object: 2,
                },
                surface([4, 5, 6, 0]),
            )
            .unwrap();
        receiver.try_recv().unwrap();
        assert!(receiver.try_recv().is_err());

        let tiled = runtime.layout_snapshot();
        assert!(Arc::ptr_eq(&tiled, &runtime.layout_snapshot()));
        // A command that changes nothing about the arrangement: these two are
        // already side by side in a split container, so asking for that again
        // must not republish.
        runtime
            .command(Command::SetPresentation(Presentation::Split))
            .unwrap();
        assert!(Arc::ptr_eq(&tiled, &runtime.layout_snapshot()));
        assert!(receiver.try_recv().is_err());
        runtime.command(Command::ToggleFullscreen).unwrap();
        let fullscreen = runtime.layout_snapshot();
        assert!(!Arc::ptr_eq(&tiled, &fullscreen));
        assert!(Arc::ptr_eq(&fullscreen, &runtime.layout_snapshot()));
        receiver.try_recv().unwrap();

        runtime.wake_layout(7);
        runtime.wake_layout(7);
        receiver.try_recv().unwrap();
        assert!(receiver.try_recv().is_err());

        stop.stop();
        receiver.recv().unwrap();
        assert!(stop.is_stopped());
        runtime.unsubscribe(7);
    }

    /// `Super+q` asks the window the keyboard would reach, once per
    /// surface until its configure worker takes it, and never behind an
    /// overlay, on a private screen or for a toplevel that went.
    #[test]
    fn super_q_queues_one_close_for_the_window_the_keyboard_reaches() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-close").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 320, 240, 320 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (receiver, stop) = runtime.subscribe(7).unwrap().split();
        receiver.try_recv().unwrap();
        let key = |object| SurfaceKey { client: 7, object };
        // Nothing focused, nothing asked.
        assert!(!runtime.close_focused());
        assert!(runtime.take_close_requests(7).is_empty());
        runtime.commit(key(1), surface([1, 2, 3, 0])).unwrap();
        runtime.commit(key(2), surface([4, 5, 6, 0])).unwrap();
        while receiver.try_recv().is_ok() {}
        let focused = runtime.scene.focused().unwrap();
        assert!(runtime.close_focused());
        // Asked twice before the worker runs is one event, and the worker
        // is woken to send it.
        assert!(runtime.close_focused());
        receiver.try_recv().unwrap();
        assert_eq!(runtime.take_close_requests(7), [focused.object]);
        assert!(runtime.take_close_requests(7).is_empty());

        // The visible tab of a group, and a fullscreen window, are the
        // focused tile.
        runtime
            .command(Command::SetPresentation(Presentation::Tabbed))
            .unwrap();
        runtime.command(Command::Focus(Direction::Left)).unwrap();
        let tab = runtime.scene.focused().unwrap();
        assert!(runtime.close_focused());
        assert_eq!(runtime.take_close_requests(7), [tab.object]);
        runtime.command(Command::ToggleFullscreen).unwrap();
        assert!(runtime.close_focused());
        assert_eq!(runtime.take_close_requests(7), [tab.object]);
        runtime.command(Command::ToggleFullscreen).unwrap();

        // A mapped child dialog over the focused window is what the
        // keyboard reaches, so it is what is asked.
        let other = if tab == key(1) { key(2) } else { key(1) };
        assert_eq!(runtime.set_local_parent(other, Some(tab)), Ok(Some(tab)));
        runtime.focus_surface(tab).unwrap();
        assert!(runtime.close_focused());
        assert_eq!(runtime.take_close_requests(7), [other.object]);

        // Nothing behind an overlay or on a private screen.
        assert!(runtime.help(HelpAction::Toggle).unwrap());
        assert!(!runtime.close_focused());
        assert!(!runtime.help(HelpAction::Close).unwrap());
        runtime.launcher(LauncherAction::Open).unwrap();
        assert!(runtime.launcher_visible());
        assert!(!runtime.close_focused());
        runtime.launcher(LauncherAction::Close).unwrap();
        let (jobs, _queued) = mpsc::sync_channel(1);
        runtime.enable_screenshots(jobs, false);
        assert!(runtime.screenshot(ScreenshotAction::Take).unwrap());
        assert!(!runtime.close_focused());
        assert!(!runtime.screenshot(ScreenshotAction::Cancel).unwrap());
        runtime.scene.set_attention(true);
        assert!(!runtime.close_focused());
        runtime.scene.set_attention(false);

        // A toplevel that went takes its queued close with it, and so does
        // a client that went.
        assert!(runtime.close_focused());
        runtime.forget_toplevel_state(other).unwrap();
        assert!(runtime.take_close_requests(7).is_empty());
        assert!(runtime.close_focused());
        runtime.unsubscribe(7);
        assert!(runtime.take_close_requests(7).is_empty());
        stop.stop();

        runtime.scene.lock();
        assert!(!runtime.close_focused());
        assert!(runtime.take_close_requests(7).is_empty());
    }

    /// `xdg_toplevel.set_fullscreen` from YouTube's fullscreen button: the
    /// window in use takes the screen and its configure worker is woken; a
    /// background window may not; only the fullscreen window can leave it;
    /// and nothing changes behind the attention screen.
    #[test]
    fn a_client_may_fullscreen_only_the_window_in_use() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-client-fullscreen").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 320, 240, 320 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (receiver, stop) = runtime.subscribe(7).unwrap().split();
        receiver.try_recv().unwrap();
        let key = |object| SurfaceKey { client: 7, object };
        runtime.commit(key(1), surface([1, 2, 3, 0])).unwrap();
        runtime.commit(key(2), surface([4, 5, 6, 0])).unwrap();
        while receiver.try_recv().is_ok() {}
        let in_use = runtime.scene.focused().unwrap();
        let other = if in_use == key(1) { key(2) } else { key(1) };
        let fullscreen = |runtime: &Runtime, key| {
            runtime
                .layout_snapshot()
                .get(&key)
                .is_some_and(|view| view.fullscreen)
        };

        assert!(!runtime.client_fullscreen(other, true).unwrap());
        assert!(
            !fullscreen(&runtime, other),
            "a background window took the screen"
        );
        assert!(receiver.try_recv().is_err(), "a refusal republished");

        assert!(runtime.client_fullscreen(in_use, true).unwrap());
        assert!(fullscreen(&runtime, in_use));
        receiver.try_recv().unwrap();

        assert!(!runtime.client_fullscreen(other, false).unwrap());
        assert!(fullscreen(&runtime, in_use), "another window ended it");
        assert!(runtime.client_fullscreen(in_use, false).unwrap());
        assert!(!fullscreen(&runtime, in_use));
        receiver.try_recv().unwrap();

        runtime.scene.set_attention(true);
        assert!(!runtime.client_fullscreen(in_use, true).unwrap());
        runtime.scene.set_attention(false);
        assert!(
            !fullscreen(&runtime, in_use),
            "the arrangement changed behind the attention screen"
        );
        runtime.unsubscribe(7);
        stop.stop();
    }

    /// What the backend knows is on glass equals a full render of the scene.
    fn shows_full_render(runtime: &Runtime) -> bool {
        let Some(view) = runtime.backend.completed() else {
            return false;
        };
        let mut full = vec![0u8; view.stride * view.height];
        runtime
            .scene
            .render(&mut full, view.width, view.height, view.stride);
        full.chunks_exact(view.stride)
            .zip(view.pixels.chunks_exact(view.stride))
            .all(|(rendered, held)| rendered[..view.width * 4] == held[..view.width * 4])
    }

    /// Refill `key` (100x100 XRGB) with `color` inside `rect` and commit it.
    fn refill_rect(runtime: &mut Runtime, key: SurfaceKey, color: u8, rect: [i32; 4]) {
        let mut damage = DamageRegion::default();
        damage.add(crate::buffer::DamageRect::from_request(
            rect[0], rect[1], rect[2], rect[3],
        ));
        let damage = damage.clipped(100, 100);
        runtime
            .refill_surface(key, 100, 100, SHM_XRGB8888, |pixels| {
                for rect in damage.rects() {
                    for y in rect.y0..rect.y1 {
                        let row = usize::try_from(y).unwrap() * 400;
                        let x0 = usize::try_from(rect.x0).unwrap() * 4;
                        let x1 = usize::try_from(rect.x1).unwrap() * 4;
                        pixels[row + x0..row + x1].fill(color);
                    }
                }
                Ok(())
            })
            .unwrap()
            .unwrap();
        runtime
            .apply_contents(key, Some(Contents::Refilled(damage)), None, None)
            .unwrap();
    }

    #[test]
    fn a_replacement_dmabuf_damages_the_output_only_when_its_copy_lands() {
        use crate::buffer::DmabufBuffer;
        let dir = crate::temp_dir::TempDir::new("td-runtime-dmabuf-clip").unwrap();
        let fb = Framebuffer::test_file(&dir.path().join("fb"), 240, 240, 240 * 4).unwrap();
        let runtime = Mutex::new(Runtime::new(fb));
        let key = SurfaceKey {
            client: 1,
            object: 4,
        };
        let make = |value| {
            let path = dir.path().join(format!("plane-{value}"));
            std::fs::write(&path, vec![value; 100 * 100 * 4]).unwrap();
            Arc::new(DmabufBuffer::over_file(
                100,
                100,
                std::fs::File::open(path).unwrap(),
            ))
        };
        let mut copier = crate::copier::FileCopier::default();
        let copy = |copier: &mut crate::copier::FileCopier| {
            assert_eq!(
                crate::copier::copy_once(&runtime, key.client, copier).unwrap(),
                crate::copier::Turn::Copied
            );
        };
        let first = make(11);
        let second = make(27);
        let ceiling = BufferCeiling {
            host_bytes: usize::MAX,
            device_bytes: usize::MAX,
        };
        {
            let mut rt = runtime.lock().unwrap();
            rt.register_client_resources(key.client, Arc::new(ClientResourceHighWater::default()))
                .unwrap();
            let token = rt
                .lease_dmabuf(key.client, 60, 7, first.charge(), ceiling)
                .unwrap();
            let contents = rt.dmabuf_contents(key, &first, Some(&token), &DamageRegion::default());
            rt.apply_contents(key, Some(contents), None, None).unwrap();
        }
        copy(&mut copier);
        {
            let mut rt = runtime.lock().unwrap();
            assert_eq!(rt.clipped_paints, 1);
            let _ = rt.take_writes();
            let damage = DamageRegion::whole(10, 10);
            rt.begin_compound_commit().unwrap();
            let token = rt
                .lease_dmabuf(key.client, 61, 8, second.charge(), ceiling)
                .unwrap();
            let contents = rt.dmabuf_contents(key, &second, Some(&token), &damage);
            rt.apply_contents(key, Some(contents), None, None).unwrap();
            assert_eq!(rt.owed_clip, Some(DamageRegion::default()));
            assert_eq!(rt.copy_pending(key), Some((damage, false)));
            assert!(rt.take_lease_releases(key.client).is_empty());
            rt.finish_compound_commit().unwrap();
            assert_eq!(rt.clipped_paints, 2);
            assert!(rt.take_writes().is_empty());
            assert_eq!(
                rt.take_lease_releases(key.client)
                    .into_iter()
                    .collect::<Vec<_>>(),
                [(60, 7)]
            );
            assert_eq!(rt.surface_bytes(key).unwrap()[0], 11);
            assert!(shows_full_render(&rt));
        }
        copy(&mut copier);
        let mut rt = runtime.lock().unwrap();
        assert_eq!(rt.clipped_paints, 3);
        assert!(rt.take_lease_releases(key.client).is_empty());
        let pixels = rt.surface_bytes(key).unwrap();
        assert_eq!(pixels[0], 27);
        assert_eq!(pixels[40], 11);
        assert!(shows_full_render(&rt));
    }

    /// A refilled commit redraws only its damage into the retained frame,
    /// and the frame still equals a full render. Any other request since
    /// the last paint, a failed paint, or an overlay makes the paint whole.
    #[test]
    fn a_refilled_commit_redraws_only_its_damage() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-clip").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 240, 240, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let window = SurfaceKey {
            client: 1,
            object: 4,
        };
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        assert_eq!(runtime.clipped_paints, 0, "a first map was clipped");
        refill_rect(&mut runtime, window, 9, [10, 10, 20, 20]);
        assert_eq!(runtime.clipped_paints, 1);
        assert!(shows_full_render(&runtime));
        // A refill that changed the pointer's pixels too: the drawn cross
        // over the damage is redrawn whole.
        runtime.scene.move_pointer(30, 50, 240, 240);
        runtime.repaint().unwrap();
        refill_rect(&mut runtime, window, 7, [0, 0, 100, 100]);
        assert_eq!(runtime.clipped_paints, 2);
        assert!(shows_full_render(&runtime));
        // A failed paint leaves the target unknown: the next is whole.
        runtime.fail_next_repaint();
        runtime.begin_compound_commit().unwrap();
        refill_rect(&mut runtime, window, 5, [0, 0, 4, 4]);
        assert!(runtime.finish_compound_commit().is_err());
        refill_rect(&mut runtime, window, 6, [0, 0, 4, 4]);
        assert_eq!(
            runtime.clipped_paints, 2,
            "a paint after a failure was clipped"
        );
        assert!(shows_full_render(&runtime));
        // Inside a compound, a refill alone is clipped, and anything else
        // the compound settles makes it whole.
        runtime.begin_compound_commit().unwrap();
        refill_rect(&mut runtime, window, 4, [5, 5, 4, 4]);
        runtime.finish_compound_commit().unwrap();
        assert_eq!(runtime.clipped_paints, 3);
        runtime.begin_compound_commit().unwrap();
        refill_rect(&mut runtime, window, 3, [5, 5, 4, 4]);
        runtime
            .set_window_geometry(
                window,
                Some(WindowGeometry {
                    x: 1,
                    y: 1,
                    width: 90,
                    height: 90,
                }),
            )
            .unwrap();
        runtime.finish_compound_commit().unwrap();
        assert_eq!(runtime.clipped_paints, 3, "a crop was clipped");
        assert!(shows_full_render(&runtime));
        // A copied commit settles the ordinary way, whatever refills join it.
        runtime.begin_compound_commit().unwrap();
        runtime
            .apply_commit(window, Some(surface([8, 8, 8, 0])), None, None)
            .unwrap();
        refill_rect(&mut runtime, window, 1, [5, 5, 4, 4]);
        runtime.finish_compound_commit().unwrap();
        assert_eq!(runtime.clipped_paints, 3, "a copied commit was clipped");
        assert!(shows_full_render(&runtime));
        // An overlay up is drawn whole.
        assert!(runtime.help(HelpAction::Toggle).unwrap());
        refill_rect(&mut runtime, window, 2, [5, 5, 4, 4]);
        assert_eq!(
            runtime.clipped_paints, 3,
            "a paint under an overlay was clipped"
        );
        assert!(shows_full_render(&runtime));
        dir.cleanup().unwrap();
    }

    /// A paint that ends a launch changes the bar as it paints, so it is
    /// drawn whole however little the refill owing it named.
    #[test]
    fn a_paint_that_ends_a_launch_is_drawn_whole() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-clip-launch").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 240, 240, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.set_launcher_table(crate::launcher_table::tests::image());
        let window = SurfaceKey {
            client: 1,
            object: 4,
        };
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        runtime.launch_application("firefox", || Ok(())).unwrap();
        assert!(runtime.scene.launch().is_some());
        assert!(shows_full_render(&runtime));
        runtime
            .set_application_id(window, "org.mozilla.firefox")
            .unwrap();
        runtime.begin_compound_commit().unwrap();
        refill_rect(&mut runtime, window, 9, [10, 10, 20, 20]);
        runtime.finish_compound_commit().unwrap();
        assert!(runtime.scene.launch().is_none());
        assert_eq!(
            runtime.clipped_paints, 0,
            "a paint ending a launch was clipped"
        );
        assert!(shows_full_render(&runtime));
        dir.cleanup().unwrap();
    }

    /// Under a backend that queues, refills coalesce into the paint the
    /// completion takes, clipped to their union; a request among them makes
    /// that paint whole.
    #[test]
    fn coalesced_refills_paint_their_union_unless_something_else_changed() {
        let (chain, _log) = crate::drm::testing::chain(240, 240);
        let mut runtime = Runtime::new(chain);
        let window = SurfaceKey {
            client: 1,
            object: 4,
        };
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        land_frames(&mut runtime);
        refill_rect(&mut runtime, window, 9, [0, 0, 10, 10]);
        refill_rect(&mut runtime, window, 8, [50, 50, 10, 10]);
        refill_rect(&mut runtime, window, 7, [90, 0, 10, 10]);
        land_frames(&mut runtime);
        assert_eq!(
            runtime.clipped_paints, 2,
            "the owed refills were not clipped"
        );
        assert!(shows_full_render(&runtime));
        refill_rect(&mut runtime, window, 6, [0, 0, 10, 10]);
        runtime.scene.move_pointer(20, 20, 240, 240);
        runtime.defer_repaint();
        refill_rect(&mut runtime, window, 5, [50, 50, 10, 10]);
        land_frames(&mut runtime);
        assert_eq!(runtime.clipped_paints, 3, "a deferred request was clipped");
        assert!(shows_full_render(&runtime));
        // A status change while refills are owed behind a flip.
        refill_rect(&mut runtime, window, 3, [0, 0, 10, 10]);
        refill_rect(&mut runtime, window, 2, [50, 50, 10, 10]);
        runtime.set_status("changed".to_string()).unwrap();
        land_frames(&mut runtime);
        assert_eq!(runtime.clipped_paints, 4, "a status change was clipped");
        assert!(shows_full_render(&runtime));
        // An ordinary commit settling while a paint is owed.
        refill_rect(&mut runtime, window, 4, [0, 0, 10, 10]);
        runtime
            .apply_commit(window, Some(surface([8, 8, 8, 0])), None, None)
            .unwrap();
        land_frames(&mut runtime);
        assert_eq!(runtime.clipped_paints, 5, "a copied commit was clipped");
        assert!(shows_full_render(&runtime));
    }

    /// A refill is a commit of the same window: a tile keeps its handle and
    /// place and repaints, a menu keeps its stacking and takes its new
    /// placement, and a dismissed menu is never written.
    #[test]
    fn refilled_contents_commit_like_a_copy_of_the_same_shape() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-refill").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 240, 240, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let window = SurfaceKey {
            client: 1,
            object: 4,
        };
        let (menu, submenu) = (
            SurfaceKey {
                client: 1,
                object: 20,
            },
            SurfaceKey {
                client: 1,
                object: 21,
            },
        );
        let registrations = lend_popups(&mut runtime, 1, &[menu.object, submenu.object]);
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        let handle = runtime.scene.handle(window);
        let placed = runtime.scene.tiled_placements(240, 240);
        let fill = |color: u8| {
            move |pixels: &mut [u8]| {
                pixels.fill(color);
                Ok(())
            }
        };
        runtime
            .refill_surface(window, 100, 100, SHM_XRGB8888, fill(9))
            .unwrap()
            .unwrap();
        runtime
            .apply_contents(
                window,
                Some(Contents::Refilled(DamageRegion::whole(100, 100))),
                None,
                None,
            )
            .unwrap();
        assert_eq!(runtime.scene.handle(window), handle);
        assert_eq!(runtime.scene.tiled_placements(240, 240), placed);
        let shown = std::fs::read(dir.path().join("fb")).unwrap();
        assert!(
            shown.as_chunks::<4>().0.contains(&[9, 9, 9, 0]),
            "a refilled tile was not repainted"
        );
        // Another shape is not refilled.
        assert!(runtime
            .refill_surface(window, 100, 99, SHM_XRGB8888, fill(1))
            .is_none());
        assert!(runtime
            .refill_surface(window, 100, 100, SHM_ARGB8888, fill(1))
            .is_none());

        let placement = |x| PopupPlacement {
            parent: window,
            x,
            y: 7,
            width: 10,
            height: 10,
        };
        let menu_pixels =
            || Surface::from_shm_pixels(10, 10, [7u8, 8, 9, 0].repeat(100), SHM_XRGB8888).unwrap();
        for key in [menu, submenu] {
            runtime
                .commit_popup(key, Some(menu_pixels()), placement(5), None, None)
                .unwrap();
        }
        runtime
            .refill_surface(menu, 10, 10, SHM_XRGB8888, fill(3))
            .unwrap()
            .unwrap();
        runtime
            .commit_popup_contents(
                menu,
                Some(Contents::Refilled(DamageRegion::whole(100, 100))),
                placement(6),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            runtime.popup_stack(),
            [menu, submenu],
            "a refill raised the menu"
        );
        assert_eq!(runtime.popup_placement(menu), Some(placement(6)));

        // Dismissed but still mapped, as a poisoned take-down leaves it.
        registrations
            .lock()
            .unwrap()
            .get_mut(&menu.object)
            .unwrap()
            .dismissed = true;
        assert!(runtime
            .refill_surface(menu, 10, 10, SHM_XRGB8888, fill(4))
            .is_none());
        assert_eq!(runtime.surface_bytes(menu), Some(&[3u8; 400][..]));
        dir.cleanup().unwrap();
    }

    /// The application observer scans a refilled surface as it scanned a
    /// copied one: a blank first frame, then the content in place.
    #[test]
    fn application_evidence_reads_a_refilled_surface() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-refill-ready").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 240, 240, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        let (cursor_wake, _cursor_ready) = mpsc::sync_channel(1);
        runtime
            .watch_application_with_cursor(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
                cursor_wake,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
        let key = SurfaceKey {
            client: 7,
            object: 11,
        };
        lend_application_resources(&mut runtime, key.client);
        runtime
            .set_application_id(key, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(key, Some(surface([1, 2, 3, 0])), None, None)
            .unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));
        let content = application_content_surface();
        let content = content.linear_bytes().unwrap();
        runtime
            .refill_surface(key, 100, 100, SHM_XRGB8888, |pixels| {
                pixels.copy_from_slice(content);
                Ok(())
            })
            .unwrap()
            .unwrap();
        runtime
            .apply_contents(
                key,
                Some(Contents::Refilled(DamageRegion::whole(100, 100))),
                None,
                None,
            )
            .unwrap();
        assert_eq!(ready.try_recv().unwrap().content_pixels, [5_000; 2]);
        dir.cleanup().unwrap();
    }

    /// A grabbing menu holds the keyboard but is not a window, so the close
    /// goes to the window under it; the portal's modal dialog is what the
    /// keyboard reaches over its application, so the close cancels it.
    #[test]
    fn super_q_skips_a_menu_and_takes_the_portal_dialog_first() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-close-modal").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 240, 240, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let application = SurfaceKey {
            client: 1,
            object: 4,
        };
        let menu = SurfaceKey {
            client: 1,
            object: 20,
        };
        let dialog = SurfaceKey {
            client: 2,
            object: 6,
        };
        let _registrations = lend_popups(&mut runtime, 1, &[menu.object]);
        runtime.commit(application, surface([1, 2, 3, 0])).unwrap();
        runtime.grab_popup(menu).unwrap();
        let placement = PopupPlacement {
            parent: application,
            x: 5,
            y: 7,
            width: 10,
            height: 10,
        };
        let paint =
            Surface::from_shm_pixels(10, 10, [7u8, 8, 9, 0].repeat(100), SHM_XRGB8888).unwrap();
        runtime
            .commit_popup(menu, Some(paint), placement, None, None)
            .unwrap();
        assert_eq!(runtime.keyboard_target(), Some(menu));
        assert!(runtime.close_focused());
        assert_eq!(runtime.take_close_requests(1), [application.object]);
        runtime.unmap_popup(menu).unwrap();

        runtime.commit(dialog, surface([4, 5, 6, 0])).unwrap();
        runtime
            .export_foreign_toplevel(application, "close-parent".to_string())
            .unwrap();
        let manager = PortalManagerIdentity {
            client: 2,
            object: 20,
            generation: 1,
        };
        assert_eq!(
            runtime.set_portal_parent(dialog, "close-parent", manager, 1),
            Ok(Some(application))
        );
        runtime.focus_surface(application).unwrap();
        assert_eq!(runtime.scene.portal_modal(), Some(dialog));
        assert!(runtime.close_focused());
        assert!(runtime.take_close_requests(1).is_empty());
        assert_eq!(runtime.take_close_requests(2), [dialog.object]);
    }

    #[test]
    fn pixel_refreshes_and_pointer_motion_do_not_publish_layout() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-refresh-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe(9).unwrap();
        let (receiver, stop) = subscription.split();
        receiver.try_recv().unwrap();
        let key = SurfaceKey {
            client: 9,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        receiver.try_recv().unwrap();
        let layout = runtime.layout_snapshot();
        runtime.commit(key, surface([4, 5, 6, 0])).unwrap();
        runtime
            .pointer_frame(1, 1, 1, &[], PointerScroll::default())
            .unwrap();
        assert!(Arc::ptr_eq(&layout, &runtime.layout_snapshot()));
        assert!(receiver.try_recv().is_err());
        stop.stop();
        runtime.unsubscribe(9);
    }

    #[test]
    fn keyboard_events_follow_focus_across_clients_and_commands() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-keyboard-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = runtime.subscribe_keyboard(1).unwrap();
        let second = runtime.subscribe_keyboard(2).unwrap();
        let (first_events, first_stop) = first.split();
        let (second_events, second_stop) = second.split();
        let first_key = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second_key = SurfaceKey {
            client: 2,
            object: 20,
        };

        runtime.commit(first_key, surface([1, 2, 3, 0])).unwrap();
        assert!(matches!(
            recv_event(&first_events).event,
            KeyboardEvent::Enter {
                surface,
                ref keys
            } if surface == first_key && keys.is_empty()
        ));
        assert!(matches!(
            recv_event(&first_events).event,
            KeyboardEvent::Modifiers {
                surface,
                state: ModifierState {
                    depressed: 0,
                    latched: 0,
                    locked: 0,
                    group: 0,
                }
            } if surface == first_key
        ));

        runtime.commit(second_key, surface([4, 5, 6, 0])).unwrap();
        assert_eq!(
            recv_event(&first_events).event,
            KeyboardEvent::Leave { surface: first_key }
        );
        assert!(matches!(
            recv_event(&second_events).event,
            KeyboardEvent::Enter { surface, .. } if surface == second_key
        ));
        recv_event(&second_events);

        runtime
            .key(KeyInput {
                time: 33,
                key: 30,
                state: KeyState::Pressed,
            })
            .unwrap();
        let modifiers = ModifierState {
            depressed: MOD_SHIFT,
            ..ModifierState::default()
        };
        runtime.modifiers(modifiers).unwrap();
        assert!(matches!(
            recv_event(&second_events).event,
            KeyboardEvent::Key {
                surface,
                input: KeyInput {
                    time: 33,
                    key: 30,
                    state: KeyState::Pressed
                }
            } if surface == second_key
        ));
        assert!(matches!(
            recv_event(&second_events).event,
            KeyboardEvent::Modifiers {
                surface,
                state
            } if surface == second_key && state == modifiers
        ));

        runtime.command(Command::Focus(Direction::Left)).unwrap();
        assert_eq!(
            recv_event(&second_events).event,
            KeyboardEvent::Leave {
                surface: second_key
            }
        );
        assert!(matches!(
            recv_event(&first_events).event,
            KeyboardEvent::Enter {
                surface,
                ref keys
            } if surface == first_key && keys == &[30]
        ));
        assert!(matches!(
            recv_event(&first_events).event,
            KeyboardEvent::Modifiers {
                surface,
                state
            } if surface == first_key && state == modifiers
        ));

        first_stop.stop();
        second_stop.stop();
        runtime.unsubscribe_keyboard(1);
        runtime.unsubscribe_keyboard(2);
    }

    #[test]
    fn a_full_transient_transfer_queue_does_not_poison_the_source_channel() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let sender = KeyboardSender {
            channel: Arc::new(Mutex::new(KeyboardChannel::Open(sender))),
            keyboard_active: Arc::new(AtomicBool::new(false)),
            pointer_active: Arc::new(AtomicBool::new(false)),
            data_device_active: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(
            sender.try_send_transient(KeyboardDelivery::DeleteId(7)),
            KeyboardQueueResult::Sent
        );
        assert_eq!(
            sender.try_send_transient(KeyboardDelivery::DeleteId(8)),
            KeyboardQueueResult::Overflowed
        );
        assert!(matches!(
            *sender.channel.lock().unwrap(),
            KeyboardChannel::Open(_)
        ));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            KeyboardDelivery::DeleteId(7)
        ));
        assert_eq!(
            sender.try_send_transient(KeyboardDelivery::DeleteId(9)),
            KeyboardQueueResult::Sent
        );
    }

    #[test]
    fn a_stalled_data_client_cannot_fail_shared_input_or_another_copy() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        sender.send(KeyboardDelivery::DeleteId(7)).unwrap();
        let sender = KeyboardSender {
            channel: Arc::new(Mutex::new(KeyboardChannel::Open(sender))),
            keyboard_active: Arc::new(AtomicBool::new(false)),
            pointer_active: Arc::new(AtomicBool::new(false)),
            data_device_active: Arc::new(AtomicBool::new(true)),
        };
        let path = std::env::temp_dir().join(format!(
            "td-runtime-selection-overflow-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let framebuffer = Framebuffer::test_file(&path, 1, 1, 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.keyboard_subscribers.insert(7, sender);

        runtime
            .queue_selection_update(
                7,
                SelectionUpdate {
                    revision: 1,
                    source: None,
                },
            )
            .unwrap();
        runtime.queue_selection_focus_lost(7).unwrap();
        assert!(!runtime
            .queue_data_delivery(7, KeyboardDelivery::DeleteId(8))
            .unwrap());
        assert!(!runtime.queue_transfer_delivery(7, KeyboardDelivery::DeleteId(9)));

        fs::remove_file(path).unwrap();
    }

    #[test]
    fn pointer_frames_follow_hit_testing_and_implicit_grab_across_clients() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-pointer-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first_active = Arc::new(AtomicBool::new(true));
        let second_active = Arc::new(AtomicBool::new(true));
        let first = runtime
            .subscribe_input_with_activity(
                1,
                Arc::new(AtomicBool::new(false)),
                Arc::clone(&first_active),
            )
            .unwrap();
        let second = runtime
            .subscribe_input_with_activity(
                2,
                Arc::new(AtomicBool::new(false)),
                Arc::clone(&second_active),
            )
            .unwrap();
        let (first_events, first_stop) = first.split();
        let (second_events, second_stop) = second.split();
        let first_key = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second_key = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first_key, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second_key, surface([4, 5, 6, 0])).unwrap();
        let layout = runtime.layout_snapshot();
        let first_rect = layout.get(&first_key).unwrap().rect;
        let second_rect = layout.get(&second_key).unwrap().rect;

        runtime
            .pointer_frame(
                10,
                i32::try_from(first_rect.x.saturating_add(2)).unwrap(),
                i32::try_from(first_rect.y.saturating_add(3)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(
            recv_pointer(&first_events).events,
            vec![PointerEvent::Enter {
                target: PointerTarget {
                    surface: first_key,
                    x: 2,
                    y: 3,
                },
            }]
        );

        let press = PointerButtonInput {
            time: 11,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        runtime
            .pointer_frame(11, 0, 0, &[press], PointerScroll::default())
            .unwrap();
        assert_eq!(
            recv_pointer(&first_events).events,
            vec![PointerEvent::Button {
                surface: first_key,
                input: press,
            }]
        );

        let dx = i32::try_from(second_rect.x)
            .unwrap()
            .saturating_sub(i32::try_from(first_rect.x.saturating_add(2)).unwrap())
            .saturating_add(1);
        let dy = i32::try_from(second_rect.y)
            .unwrap()
            .saturating_sub(i32::try_from(first_rect.y.saturating_add(3)).unwrap())
            .saturating_add(1);
        runtime
            .pointer_frame(12, dx, dy, &[], PointerScroll::default())
            .unwrap();
        assert!(matches!(
            recv_pointer(&first_events).events.as_slice(),
            [PointerEvent::Motion { time: 12, target }]
                if target.surface == first_key
        ));
        assert!(second_events.try_recv().is_err());

        let release = PointerButtonInput {
            time: 13,
            button: 272,
            state: PointerButtonState::Released,
        };
        runtime
            .pointer_frame(13, 0, 0, &[release], PointerScroll::default())
            .unwrap();
        assert_eq!(
            recv_pointer(&first_events).events,
            vec![
                PointerEvent::Button {
                    surface: first_key,
                    input: release,
                },
                PointerEvent::Leave { surface: first_key },
            ]
        );
        assert!(matches!(
            recv_pointer(&second_events).events.as_slice(),
            [PointerEvent::Enter { target }] if target.surface == second_key
        ));

        first_active.store(false, Ordering::Release);
        runtime.unmap(first_key).unwrap();
        assert!(first_events.try_recv().is_err());
        first_stop.stop();
        second_stop.stop();
        runtime.unsubscribe_keyboard(1);
        runtime.unsubscribe_keyboard(2);
    }

    /// A commit that carries its input region alongside the pixels that MAP the
    /// surface keeps it. The scene refuses a region for a surface it holds no
    /// pixels for, so the order inside one commit is load-bearing here and
    /// nowhere else: applied first, the region of every window that opens the
    /// ordinary way would be dropped and the client would answer clicks it had
    /// asked to be excluded from.
    #[test]
    fn a_first_commit_keeps_the_region_it_arrived_with() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-first-region-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 300, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = SurfaceKey {
            client: 1,
            object: 10,
        };
        // A hole over the corner the probe below aims at, which is the only way
        // to tell a region that took from one that was dropped.
        let mut region = crate::scene::InputRegion::new();
        assert!(region.add(0, 0, 100, 100));
        assert!(region.subtract(0, 0, 20, 20));
        runtime
            .apply_commit(
                key,
                Some(surface([1, 2, 3, 0])),
                Some(Some(Arc::new(region))),
                None,
            )
            .unwrap();

        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        let probe = |runtime: &mut Runtime, x: usize, y: usize| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            runtime
                .pointer_frame(
                    10,
                    i32::try_from(rect.x.saturating_add(x)).unwrap() - at_x,
                    i32::try_from(rect.y.saturating_add(y)).unwrap() - at_y,
                    &[],
                    PointerScroll::default(),
                )
                .unwrap();
            runtime.scene.pointer_targets(None, 240, 300).0
        };
        // Inside the region, then inside the hole in it. Both, because a region
        // that was DROPPED answers everywhere and one that swallowed the whole
        // surface answers nowhere.
        assert!(probe(&mut runtime, 40, 40).is_some_and(|point| point.key == key));
        assert_eq!(
            probe(&mut runtime, 4, 4),
            None,
            "a hole the client asked for answered the pointer anyway"
        );
    }

    /// What one commit carries is applied in one go. Before, the pixels settled
    /// and then the geometry did, so a frame — and any click the input thread
    /// routed while the lock was free between them — went through the new buffer
    /// under the PREVIOUS crop. One paint now, and the aim it leaves is already
    /// the new one.
    ///
    /// The other two shapes are asserted here because merging the calls could
    /// have cost them what they had: an input region moves nothing on screen and
    /// must still paint nothing, and a crop on a surface with no pixels is on no
    /// screen yet.
    #[test]
    fn one_commit_applies_its_pixels_and_its_crop_in_one_paint() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-atomic-crop-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 300, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime
            .subscribe_input_with_activity(
                1,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        let key = SurfaceKey {
            client: 1,
            object: 10,
        };

        runtime
            .set_window_geometry(
                key,
                Some(WindowGeometry {
                    x: 20,
                    y: 20,
                    width: 30,
                    height: 30,
                }),
            )
            .unwrap();
        assert!(
            runtime.take_writes().is_empty(),
            "a crop with no pixels under it reached the screen"
        );

        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let _ = runtime.take_writes();

        runtime
            .apply_commit(
                key,
                Some(surface([4, 5, 6, 0])),
                Some(None),
                Some(WindowGeometry {
                    x: 10,
                    y: 12,
                    width: 60,
                    height: 60,
                }),
            )
            .unwrap();
        assert_eq!(
            runtime.take_writes().len(),
            1,
            "one commit painted more than one frame"
        );

        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        runtime
            .pointer_frame(
                10,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(3)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(
            recv_pointer(&events).events,
            vec![PointerEvent::Enter {
                target: PointerTarget {
                    surface: key,
                    x: 12,
                    y: 15,
                },
            }]
        );

        let mut region = crate::scene::InputRegion::new();
        assert!(region.add(0, 0, 200, 200));
        let _ = runtime.take_writes();
        runtime
            .apply_commit(key, None, Some(Some(Arc::new(region))), None)
            .unwrap();
        assert!(
            runtime.take_writes().is_empty(),
            "an input region alone repainted the screen"
        );

        stop.stop();
        runtime.unsubscribe_keyboard(1);
    }

    /// A pointer arrives in the coordinates the CLIENT measures itself in,
    /// which under a window geometry are not the tile's. Proved through the
    /// runtime rather than only at the scene because DESIGN.md's rule is that
    /// pointer behaviour is what a client RECEIVES: the shift has to survive
    /// the hit test, the focus bookkeeping and the published event.
    #[test]
    fn a_pointer_enters_a_cropped_window_where_the_clients_own_margin_says() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-geometry-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        // Tall and wide enough for the whole 100x100 buffer to be inside its
        // tile, since this test aims at pixels a shorter one would not have.
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 300, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime
            .subscribe_input_with_activity(
                1,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        let key = SurfaceKey {
            client: 1,
            object: 10,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        let goto = |runtime: &mut Runtime, x: usize, y: usize| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            runtime.pointer_frame(
                10,
                i32::try_from(rect.x.saturating_add(x)).unwrap() - at_x,
                i32::try_from(rect.y.saturating_add(y)).unwrap() - at_y,
                &[],
                PointerScroll::default(),
            )
        };
        // Over the part of the buffer the crop below takes away, so the
        // geometry has to reach the aim as well as the paint.
        goto(&mut runtime, 70, 70).unwrap();
        assert_eq!(
            recv_pointer(&events).events,
            vec![PointerEvent::Enter {
                target: PointerTarget {
                    surface: key,
                    x: 70,
                    y: 70,
                },
            }]
        );

        // The two margins DIFFER, so an axis swapped anywhere along the way is
        // a different answer rather than the same one.
        let _ = runtime.take_writes();
        runtime
            .set_window_geometry(
                key,
                Some(WindowGeometry {
                    x: 10,
                    y: 12,
                    width: 60,
                    height: 60,
                }),
            )
            .unwrap();
        // Both halves of the settle, with nothing else moving: the screen is
        // repainted, and the pointer is told it left a window it is still
        // standing on — because the pixels it was over are no longer drawn.
        assert!(
            !runtime.take_writes().is_empty(),
            "a new crop never reached the screen"
        );
        assert_eq!(
            recv_pointer(&events).events,
            vec![PointerEvent::Leave { surface: key }]
        );

        goto(&mut runtime, 2, 3).unwrap();
        assert_eq!(
            recv_pointer(&events).events,
            vec![PointerEvent::Enter {
                target: PointerTarget {
                    surface: key,
                    x: 12,
                    y: 15,
                },
            }]
        );

        stop.stop();
        runtime.unsubscribe_keyboard(1);
    }

    #[test]
    fn a_drag_released_over_a_middle_trades_the_two_windows() {
        // The gesture end to end, in the frames it arrives in: press a band,
        // move to the MIDDLE of another window, release. What the operator
        // sees before letting go is the trade already made, and the release
        // keeps it.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-drop-swap-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let keys: Vec<SurfaceKey> = (1..=3)
            .map(|object| SurfaceKey { client: 1, object })
            .collect();
        runtime
            .commit(*keys.first().unwrap(), surface([1, 2, 3, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(1).unwrap(), surface([4, 5, 6, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(2).unwrap(), surface([7, 8, 9, 0]))
            .unwrap();
        runtime
            .drop_below(*keys.get(2).unwrap(), *keys.get(1).unwrap())
            .unwrap();
        let order = |runtime: &Runtime| {
            runtime
                .scene
                .tiled_placements(240, height)
                .iter()
                .map(|placement| placement.key.object)
                .collect::<Vec<_>>()
        };
        let geometry = |runtime: &Runtime| {
            runtime
                .scene
                .tiled_placements(240, height)
                .iter()
                .map(|placement| placement.rect)
                .collect::<Vec<_>>()
        };
        // `H[1, V[2, 3]]`: the pair being traded are in different containers,
        // so a swap that went through a detach would destroy one of them.
        assert_eq!(order(&runtime), [1, 2, 3]);
        let settled = geometry(&runtime);
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, buttons, PointerScroll::default())
                .unwrap();
        };
        let press = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        let release = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Released,
        };

        let handle = {
            let placements = runtime.scene.tiled_placements(240, height);
            let at = placements
                .iter()
                .position(|placement| placement.key.object == 1)
                .unwrap();
            placements.get(at).unwrap().band
        };
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(2)]);

        // The middle of 3's tile, which is the TRADE zone. Read off the
        // screen, which is the only geometry a drag has now.
        let onto = {
            let placements = runtime.scene.tiled_placements(240, height);
            let at = placements
                .iter()
                .position(|placement| placement.key.object == 3)
                .unwrap();
            placements.get(at).unwrap().rect
        };
        goto(
            &mut runtime,
            onto.x + onto.width / 2,
            onto.y + onto.height / 2,
            &[],
        );
        // PROMISED before the release and not taken: the block covers the
        // whole of 3's frame, because a trade really does put the dragged
        // window there — and nothing has moved yet.
        assert!(block(&runtime).is_some(), "the trade promised nothing");
        assert_eq!(order(&runtime), [1, 2, 3], "the block moved a window");

        goto(
            &mut runtime,
            onto.x + onto.width / 2,
            onto.y + onto.height / 2,
            &[release(3)],
        );
        assert_eq!(order(&runtime), [3, 2, 1], "the release did not trade");
        assert_eq!(
            geometry(&runtime),
            settled,
            "a swap moved the tiles instead of what is in them"
        );
        assert_eq!(
            runtime.keyboard_snapshot().focus,
            keys.first().copied(),
            "the window that was dragged is the one focused"
        );
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn a_band_dragged_inside_a_stack_reorders_it_and_leaves_it_stacked() {
        // The seam a scene test cannot reach on its own. A band drop reads
        // its half along the run the band is PART of, and a stack's bands run
        // downward whatever its container does — but the geometry the drop is
        // AIMED at has the dragged window taken out, and taking one out of a
        // stacked pair collapses the stack entirely. So the run has to be read
        // from the tree the drop LANDS in, and only a whole gesture puts the
        // two geometries on either side of the same question.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-stack-drag-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let keys: Vec<SurfaceKey> = (1..=3)
            .map(|object| SurfaceKey { client: 1, object })
            .collect();
        runtime
            .commit(*keys.first().unwrap(), surface([1, 2, 3, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(1).unwrap(), surface([4, 5, 6, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(2).unwrap(), surface([7, 8, 9, 0]))
            .unwrap();
        runtime
            .drop_below(*keys.get(2).unwrap(), *keys.get(1).unwrap())
            .unwrap();
        runtime.command(Command::ToggleGrouped).unwrap();
        // `H[1, V{stacked}[2, 3]]`: a window beside a stacked pair.
        let placements = |runtime: &Runtime| runtime.scene.tiled_placements(240, height);
        let order = |runtime: &Runtime| {
            placements(runtime)
                .iter()
                .map(|placement| placement.key.object)
                .collect::<Vec<_>>()
        };
        let stacked = |runtime: &Runtime| {
            placements(runtime)
                .iter()
                .filter(|placement| placement.run.is_some())
                .count()
        };
        assert_eq!(order(&runtime), [1, 2, 3]);
        assert_eq!(stacked(&runtime), 2, "the pair did not stack");

        let band_of = |runtime: &Runtime, object: u32| {
            let list = placements(runtime);
            let at = list
                .iter()
                .position(|placement| placement.key.object == object)
                .unwrap();
            list.get(at).unwrap().band
        };
        let press = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        let release = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Released,
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, buttons, PointerScroll::default())
                .unwrap()
        };

        // Pick 3 up by its own band — the second in the run — and drop it on
        // 2's, whose aim geometry is the whole top strip of the right-hand
        // tile because the stack collapsed when 3 came out of it.
        let handle = band_of(&runtime, 3);
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(2)]);
        let target = band_of(&runtime, 2);
        // The right-hand quarter of that band and the TOP of it, so the two
        // halves disagree: a run read as the collapsed aim tree's ROW answers
        // "after" where the stack it actually lands in answers "before".
        goto(
            &mut runtime,
            target.x + target.width * 3 / 4,
            target.y + 2,
            &[release(3)],
        );
        assert_eq!(
            order(&runtime),
            [1, 3, 2],
            "the band drop did not reorder the stack"
        );
        assert_eq!(stacked(&runtime), 2, "the drop unstacked the pair");
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn an_alt_press_over_a_button_still_picks_the_window_up() {
        // The buttons take a BARE press, and ALT is the exception: that
        // gesture exists for moving a window from ANYWHERE in it, so the
        // right end of a band must not become the one part of a window that
        // alt-drag cannot start from. The whole contract rests on one `!` in
        // the press arm, and without this test deleting it changes nothing
        // any other test can see.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-alt-button-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let (width, height) = (600, 600);
        let framebuffer = Framebuffer::test_file(&cleanup.0, width, height, width * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = |object| SurfaceKey { client: 1, object };
        for object in 1..=2 {
            runtime.commit(key(object), surface([1, 2, 3, 0])).unwrap();
        }
        let placements = runtime.scene.tiled_placements(width, height);
        let index = placements
            .iter()
            .position(|placement| placement.key == key(1))
            .unwrap();
        let band = placements.get(index).unwrap().band;
        let run = placements.get(index).unwrap().run;
        let slot = *crate::scene::band_buttons(band).unwrap().first().unwrap();

        let alt = |runtime: &mut Runtime, down: bool| {
            runtime
                .modifiers(ModifierState {
                    depressed: if down { TEST_MOD_ALT } else { 0 },
                    ..ModifierState::default()
                })
                .unwrap();
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, buttons, PointerScroll::default())
                .unwrap()
        };
        let press = PointerButtonInput {
            time: 2,
            button: 272,
            state: PointerButtonState::Pressed,
        };

        alt(&mut runtime, true);
        goto(
            &mut runtime,
            slot.x + slot.width / 2,
            slot.y + slot.height / 2,
            &[press],
        );

        assert!(
            runtime.dragging.is_some(),
            "an ALT press on a button did not pick the window up"
        );
        // And it did NOT press the button: the container is as it was.
        assert_eq!(
            runtime
                .scene
                .tiled_placements(width, height)
                .get(index)
                .and_then(|placement| placement.run),
            run,
            "the ALT press ran the button's command as well"
        );
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn pressing_a_band_button_presents_that_container_and_starts_no_drag() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-band-button-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let (width, height) = (600, 600);
        let framebuffer = Framebuffer::test_file(&cleanup.0, width, height, width * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = |object| SurfaceKey { client: 1, object };
        for object in 1..=2 {
            runtime.commit(key(object), surface([1, 2, 3, 0])).unwrap();
        }
        // Focus is on 2, so the press has to MOVE it: a button acts on the
        // container the focused leaf is in, and pressing one on 1's band while
        // 2 was focused would otherwise present 2's.
        assert_eq!(runtime.keyboard_snapshot().focus, Some(key(2)));

        let band = |runtime: &Runtime| {
            let placements = runtime.scene.tiled_placements(width, height);
            let at = placements
                .iter()
                .position(|placement| placement.key == key(1))
                .unwrap();
            placements.get(at).unwrap().band
        };
        let press = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, buttons, PointerScroll::default())
                .unwrap()
        };

        let slots = crate::scene::band_buttons(band(&runtime)).unwrap();
        // The TABBED button, which is neither what the pair is in nor what
        // `ToggleGrouped` would reach for — so nothing but this press could
        // have produced the result.
        let tab = slots.get(1).copied().unwrap();
        assert_eq!(
            crate::scene::BUTTONS.get(1).copied(),
            Some(Presentation::Tabbed)
        );
        goto(
            &mut runtime,
            tab.x + tab.width / 2,
            tab.y + tab.height / 2,
            &[press(2)],
        );

        // Read off the placement, which is where the buttons read it too: a
        // tabbed container is the one whose bands run across.
        assert_eq!(
            runtime
                .scene
                .tiled_placements(width, height)
                .first()
                .and_then(|placement| placement.run),
            Some(crate::layout::Axis::Horizontal),
            "the press did not tab the container"
        );
        assert_eq!(
            runtime.keyboard_snapshot().focus,
            Some(key(1)),
            "the press did not take focus to the band it was on"
        );
        // And no drag is live: a release elsewhere must not move a window.
        assert!(
            runtime.dragging.is_none(),
            "the button press picked the window up as well"
        );
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn dragging_a_band_onto_the_strip_sends_the_window_to_that_workspace() {
        // The gesture proved where DESIGN.md says pointer behaviour is proved:
        // through the real driver, not by calling the scene's aim and commit
        // directly. Everything between a band press and a release on the bar
        // has to hold — the drag threshold, the hit test, focus-follows-mouse
        // on the way up, and the pointer being allowed into the bar's rows at
        // all — and none of that is visible to a scene-level test.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-strip-drop-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let keys: Vec<SurfaceKey> = (1..=2)
            .map(|object| SurfaceKey { client: 1, object })
            .collect();
        runtime
            .commit(*keys.first().unwrap(), surface([1, 2, 3, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(1).unwrap(), surface([4, 5, 6, 0]))
            .unwrap();

        let press = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        let release = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Released,
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, buttons, PointerScroll::default())
                .unwrap()
        };
        let band = |runtime: &Runtime, object: u32| {
            let placements = runtime.scene.tiled_placements(240, height);
            let at = placements
                .iter()
                .position(|placement| placement.key.object == object)
                .unwrap();
            placements.get(at).unwrap().band
        };

        let moved = *keys.first().unwrap();
        assert_eq!(runtime.scene.layout().workspace_of(moved), Some(1));
        assert_eq!(runtime.scene.layout().occupied_workspaces(), [1]);

        // The spare the strip is showing, which is where an operator with one
        // workspace in use has to be able to aim.
        let desks = runtime.scene.desks();
        assert_eq!(desks, [1, 2], "no spare workspace to drag to");
        let (left, cell) = crate::bar::desk_cell(&desks, 2).unwrap();

        let handle = band(&runtime, moved.object);
        // The band's LEFT, which is the drag handle: its right carries the
        // presentation buttons, and a press on one of those starts no drag.
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(1)]);
        assert!(
            runtime.dragging.is_some(),
            "the band press picked nothing up"
        );

        // Up into the cell, which is a real journey across the tiling area and
        // past the threshold rather than a teleport.
        goto(
            &mut runtime,
            left + cell / 2,
            crate::bar::BAR_HEIGHT / 2,
            &[],
        );
        assert!(
            runtime.scene.hint_is_live(),
            "no block promised the workspace under the pointer"
        );

        goto(
            &mut runtime,
            left + cell / 2,
            crate::bar::BAR_HEIGHT / 2,
            &[release(2)],
        );
        assert!(runtime.dragging.is_none(), "the drag outlived its release");
        assert_eq!(runtime.scene.layout().workspace_of(moved), Some(2));
        assert_eq!(runtime.scene.layout().occupied_workspaces(), [1, 2]);
        // Gone from the workspace in view, and the one left behind is what the
        // clients are now configured for.
        let visible: Vec<u32> = runtime
            .scene
            .tiled_placements(240, height)
            .iter()
            .map(|placement| placement.key.object)
            .collect();
        assert_eq!(visible, [2]);
        assert!(!runtime.scene.hint_is_live(), "the block was stranded");
        runtime.scene.layout().check_invariants().unwrap();
    }

    /// A press on the bar's audio field asks for the sound panel, only with
    /// the authority and never twice, and reaches no client; a vertical
    /// notch over it steps the volume instead of switching workspace, under
    /// the gates a workspace notch has. The volume's own notice keeps the
    /// field; another notice, a sideways tilt, a client's grab and the line
    /// beside it leave the wheel to the strip.
    #[test]
    fn the_bars_audio_field_opens_the_panel_and_its_wheel_steps_the_volume() {
        use crate::audio::{Key, Reading};
        let dir = crate::temp_dir::TempDir::new("td-runtime-audio-field").unwrap();
        let (width, height) = (640usize, 480usize);
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), width, height, width * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let goto = |runtime: &mut Runtime,
                    x: usize,
                    y: usize,
                    buttons: &[PointerButtonInput],
                    scroll: PointerScroll| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime.pointer_frame(1, dx, dy, buttons, scroll).unwrap()
        };
        let still = PointerScroll::default();
        let away = PointerScroll {
            vertical: 1,
            horizontal: 0,
        };
        let toward = PointerScroll {
            vertical: -1,
            horizontal: 0,
        };
        runtime
            .set_bar_status(crate::bar::Status {
                text: "UP 00:01  VOL 45%  1970-01-01 00:00:00 UTC".into(),
                audio: Some(10..17),
            })
            .unwrap();
        let place = |runtime: &Runtime, launch: Option<&str>| {
            let left = crate::bar::status_left(&runtime.scene.desks(), launch);
            (
                left + crate::text::Text::width("UP 00:01  ") + 1,
                crate::bar::BAR_HEIGHT / 2,
            )
        };
        let field = place(&runtime, None);
        let uptime = (field.0 - crate::text::Text::width("UP 00:01  "), field.1);
        let (keys, queued) = mpsc::sync_channel(4);
        runtime.enable_audio(keys);

        // No authority, no panel: the SOUND entry is not shown either.
        goto(&mut runtime, field.0, field.1, &[press(1)], still);
        assert_eq!(runtime.pointer_launch(), None);
        goto(&mut runtime, field.0, field.1, &[release(1)], still);

        runtime.set_launcher_authority(true);
        let before = runtime.pointer_snapshot().revision;
        goto(&mut runtime, field.0, field.1, &[press(2)], still);
        assert_eq!(
            runtime.pointer_snapshot().revision,
            before,
            "the press on the field reached a client"
        );
        assert!(runtime.dragging.is_none());
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        assert_eq!(runtime.pointer_launch(), Some(LaunchRequest::Mixer));
        assert_eq!(runtime.pointer_launch(), None, "answered twice");
        goto(&mut runtime, field.0, field.1, &[release(2)], still);
        assert_eq!(runtime.pointer_launch(), None, "the release asked");
        // A press nobody collected is not carried into the next report.
        goto(&mut runtime, field.0, field.1, &[press(3)], still);
        goto(&mut runtime, field.0, field.1, &[release(3)], still);
        assert_eq!(runtime.pointer_launch(), None, "carried over");
        // A notch in the press's report is spent by it: no step, no switch.
        goto(&mut runtime, field.0, field.1, &[press(4)], toward);
        assert_eq!(runtime.pointer_launch(), Some(LaunchRequest::Mixer));
        assert!(queued.try_recv().is_err(), "the press's notch stepped");
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        goto(&mut runtime, field.0, field.1, &[release(4)], still);
        // Beside the field the status line opens nothing.
        goto(&mut runtime, uptime.0, uptime.1, &[press(5)], still);
        assert_eq!(runtime.pointer_launch(), None);
        goto(&mut runtime, uptime.0, uptime.1, &[release(5)], still);

        goto(&mut runtime, field.0, field.1, &[], away);
        assert_eq!(queued.try_recv(), Ok(Key::Up));
        goto(&mut runtime, field.0, field.1, &[], toward);
        assert_eq!(queued.try_recv(), Ok(Key::Down));
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        goto(&mut runtime, uptime.0, uptime.1, &[], away);
        assert!(queued.try_recv().is_err(), "the status line beside it");

        // The step's own answer takes the line's place and keeps the field:
        // the next notch steps again and a press still opens the panel.
        runtime
            .audio_notice(Reading::Level {
                percent: 40,
                muted: false,
            })
            .unwrap();
        assert_eq!(runtime.scene.notice(), Some("VOLUME 40%"));
        assert!(runtime.has_notice(), "the volume's notice never expires");
        goto(&mut runtime, field.0, field.1, &[], toward);
        assert_eq!(queued.try_recv(), Ok(Key::Down));
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        goto(&mut runtime, field.0, field.1, &[press(6)], still);
        assert_eq!(runtime.pointer_launch(), Some(LaunchRequest::Mixer));
        goto(&mut runtime, field.0, field.1, &[release(6)], still);

        // A sideways tilt is the strip's; it steps nothing.
        goto(
            &mut runtime,
            field.0,
            field.1,
            &[],
            PointerScroll {
                vertical: 0,
                horizontal: -1,
            },
        );
        assert!(queued.try_recv().is_err(), "a tilt stepped");

        // A pending launch's cell moves the line, and the field with it.
        let launch = "FIREFOX STARTING 0:01";
        runtime.scene.set_launch(Some(launch.into()));
        goto(&mut runtime, field.0, field.1, &[], away);
        assert!(queued.try_recv().is_err(), "where the field was");
        let moved = place(&runtime, Some(launch));
        goto(&mut runtime, moved.0, moved.1, &[], away);
        assert_eq!(queued.try_recv(), Ok(Key::Up));
        runtime.scene.set_launch(None);

        // A client holding a grab owns the notch, over the field too.
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        let inside = (rect.x + 2, rect.y + 2);
        goto(&mut runtime, inside.0, inside.1, &[], still);
        goto(&mut runtime, inside.0, inside.1, &[press(7)], still);
        goto(&mut runtime, field.0, field.1, &[], toward);
        assert!(queued.try_recv().is_err(), "a grab's notch stepped");
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        goto(&mut runtime, field.0, field.1, &[release(7)], still);
        assert_eq!(runtime.pointer_launch(), None);

        // Any other notice is drawn in the line's place: no field to press
        // or turn, and the notch is the strip's.
        runtime.scene.set_notice(Some("SCREENSHOT SAVED".into()));
        goto(&mut runtime, field.0, field.1, &[press(8)], still);
        assert_eq!(runtime.pointer_launch(), None);
        goto(&mut runtime, field.0, field.1, &[release(8)], toward);
        assert!(queued.try_recv().is_err());
        assert_eq!(runtime.scene.layout().active_workspace(), 2);
    }

    #[test]
    fn a_press_on_the_bars_launcher_button_asks_for_the_launcher_and_reaches_no_client() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-launcher-button-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let (width, height) = (640usize, 480usize);
        let framebuffer = Framebuffer::test_file(&cleanup.0, width, height, width * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, buttons, PointerScroll::default())
                .unwrap()
        };
        let button = (crate::bar::LAUNCHER_WIDTH / 2, crate::bar::BAR_HEIGHT / 2);

        goto(&mut runtime, button.0, button.1, &[]);
        assert_eq!(runtime.pointer_launcher(false), None, "motion asked");
        let before = runtime.pointer_snapshot().revision;
        goto(&mut runtime, button.0, button.1, &[press(1)]);
        assert_eq!(
            runtime.pointer_snapshot().revision,
            before,
            "the press on the button reached a client"
        );
        assert!(runtime.dragging.is_none(), "the button picked something up");
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        // Asked for, not opened: the adapter opens it through its own door.
        assert!(!runtime.launcher_visible());
        assert_eq!(runtime.pointer_launcher(false), Some(LauncherAction::Open));
        assert_eq!(runtime.pointer_launcher(false), None, "answered twice");
        goto(&mut runtime, button.0, button.1, &[release(2)]);
        assert_eq!(runtime.pointer_launcher(false), None, "the release asked");

        // A press nobody collected is not carried into the next report. A
        // notch in the same report is spent by the press, as beside a cell.
        let (dx, dy) = (0, 0);
        runtime
            .pointer_frame(
                1,
                dx,
                dy,
                &[press(3)],
                // Toward the operator, which would step to workspace 2.
                PointerScroll {
                    vertical: -1,
                    horizontal: 0,
                },
            )
            .unwrap();
        assert_eq!(runtime.scene.layout().active_workspace(), 1, "notch spent");
        goto(&mut runtime, button.0, button.1, &[release(4)]);
        assert_eq!(runtime.pointer_launcher(false), None, "a stale press");

        // A press on a workspace cell asks nothing of the launcher.
        let desks = runtime.scene.desks();
        let (left, cell) = crate::bar::desk_cell(&desks, 2).unwrap();
        goto(&mut runtime, left + cell / 2, button.1, &[press(5)]);
        assert_eq!(runtime.scene.layout().active_workspace(), 2);
        assert_eq!(runtime.pointer_launcher(false), None);
        goto(&mut runtime, left + cell / 2, button.1, &[release(6)]);

        // Open, a press is the card's to answer: off the card closes it, and
        // a row chooses that row. The overlay itself takes the press from
        // the clients and the strip, so nothing switches under it.
        runtime.launcher(LauncherAction::Open).unwrap();
        goto(&mut runtime, button.0, button.1, &[press(7)]);
        assert_eq!(runtime.scene.layout().active_workspace(), 2);
        assert_eq!(runtime.pointer_launcher(true), Some(LauncherAction::Close));
        goto(&mut runtime, button.0, button.1, &[release(8)]);
        let (row_x, row_y) = crate::launcher::row_centre(width, height, 0);
        goto(&mut runtime, row_x, row_y, &[]);
        assert_eq!(
            runtime.pointer_launcher(true),
            Some(LauncherAction::Choose(0))
        );
        // And closed, a withheld press asks nothing of a card that is gone.
        runtime.launcher(LauncherAction::Close).unwrap();
        assert_eq!(runtime.pointer_launcher(true), None);
    }

    #[test]
    fn pressing_and_scrolling_the_strip_switches_the_workspace_in_view() {
        // Proved through the real driver, as the drop above is: what an
        // operator does is move a pointer onto a number and click it, and
        // between that and the switch lie the hit test, the bar's own rows
        // being reachable at all, and the press not being taken for a drag.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-strip-switch-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();

        let goto = |runtime: &mut Runtime,
                    x: usize,
                    y: usize,
                    buttons: &[PointerButtonInput],
                    scroll: PointerScroll| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime.pointer_frame(1, dx, dy, buttons, scroll).unwrap()
        };
        let cell = |runtime: &Runtime, number: u8| {
            let desks = runtime.scene.desks();
            let (left, width) = crate::bar::desk_cell(&desks, number).unwrap_or_else(|| {
                panic!("the strip is not showing workspace {number}: {desks:?}")
            });
            (left + width / 2, crate::bar::BAR_HEIGHT / 2)
        };
        let on_screen = |runtime: &Runtime| {
            runtime
                .scene
                .tiled_placements(240, height)
                .iter()
                .map(|placement| placement.key.object)
                .collect::<Vec<_>>()
        };
        let still = PointerScroll::default();

        assert_eq!(runtime.scene.desks(), [1, 2], "no spare workspace to click");
        assert_eq!(runtime.scene.layout().active_workspace(), 1);

        // THE CLICK. The pointer starts at the output's corner, which is
        // the launcher's button, so this is a journey to the second cell.
        let (x, y) = cell(&runtime, 2);
        let before = runtime.pointer_snapshot().revision;
        goto(&mut runtime, x, y, &[press(1)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 2);
        assert_eq!(
            on_screen(&runtime),
            Vec::<u32>::new(),
            "workspace 2 is empty"
        );
        // The WINDOW stayed where it was: a press on a cell switches, and only
        // a drag onto one moves anything.
        assert_eq!(runtime.scene.layout().workspace_of(key), Some(1));
        assert!(
            runtime.dragging.is_none(),
            "the press on the strip picked something up"
        );
        assert_eq!(
            runtime.pointer_snapshot().revision,
            before,
            "the press on the bar reached a client"
        );
        // The release ends a gesture that was over when the press landed.
        goto(&mut runtime, x, y, &[release(2)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 2);

        // Pressing the cell an operator is standing on switches nothing. The
        // workspace afterwards cannot say so on its own — switching to the
        // one already active is a no-op — so the refusal itself is what is
        // read, with the pointer where the press would land.
        let (x, y) = cell(&runtime, 2);
        goto(&mut runtime, x, y, &[], still);
        assert_eq!(runtime.scene.desk_pressed(), None);
        goto(&mut runtime, x, y, &[press(3)], still);
        goto(&mut runtime, x, y, &[release(4)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 2);

        // THE WHEEL, over the status line rather than a cell: a notch names a
        // direction, so the whole bar answers it. Away from the operator is
        // evdev's positive, and it walks toward the lower numbers.
        let far_right = 240 - 4;
        goto(
            &mut runtime,
            far_right,
            crate::bar::BAR_HEIGHT / 2,
            &[],
            PointerScroll {
                vertical: 1,
                horizontal: 0,
            },
        );
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        assert_eq!(on_screen(&runtime), [1], "the window did not come back");
        // The end of the RANGE is where it stops: a spin that overshoots
        // stays, rather than wrapping round to the other end.
        goto(
            &mut runtime,
            far_right,
            crate::bar::BAR_HEIGHT / 2,
            &[],
            PointerScroll {
                vertical: 3,
                horizontal: 0,
            },
        );
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        // And back the other way, a notch toward the operator.
        goto(
            &mut runtime,
            far_right,
            crate::bar::BAR_HEIGHT / 2,
            &[],
            PointerScroll {
                vertical: -1,
                horizontal: 0,
            },
        );
        assert_eq!(runtime.scene.layout().active_workspace(), 2);

        // A notch over a WINDOW is the client's, which is what says the two
        // assertions above are about the bar and not about a compositor that
        // took every wheel report there is. Turned the way that WOULD switch
        // — away from the end of the range, where a notch answers nothing
        // wherever the pointer is and the control would prove nothing.
        goto(
            &mut runtime,
            far_right,
            crate::bar::BAR_HEIGHT / 2,
            &[],
            PointerScroll {
                vertical: 1,
                horizontal: 0,
            },
        );
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        let (inside_x, inside_y) = (rect.x + 2, rect.y + 2);
        goto(&mut runtime, inside_x, inside_y, &[], still);
        let before = runtime.pointer_snapshot().revision;
        goto(
            &mut runtime,
            inside_x,
            inside_y,
            &[],
            PointerScroll {
                vertical: -1,
                horizontal: 0,
            },
        );
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            1,
            "a notch over a window switched the workspace"
        );
        assert!(
            runtime.pointer_snapshot().revision > before,
            "the notch over the window reached nobody"
        );

        // And a notch over the bar while a CLIENT holds the pointer belongs to
        // that client, wherever the cursor has got to: the surface being
        // dragged owns the wheel until the button comes up.
        goto(&mut runtime, inside_x, inside_y, &[press(5)], still);
        let (x, y) = cell(&runtime, 2);
        goto(&mut runtime, x, y, &[], still);
        let before = runtime.pointer_snapshot().revision;
        goto(
            &mut runtime,
            x,
            y,
            &[],
            PointerScroll {
                vertical: -1,
                horizontal: 0,
            },
        );
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            1,
            "the strip took a notch owed to a grabbing client"
        );
        assert!(
            runtime.pointer_snapshot().revision > before,
            "the notch never reached the client holding the pointer"
        );
        goto(&mut runtime, x, y, &[release(6)], still);

        // The same notch, in the report that ENDS that grab. The model routes
        // axes after buttons, so by the time the wheel is answered the grab is
        // gone and the pointer is over the bar with nothing focused — the
        // strip's notch, not a lost one. Sampling the grab before the report
        // instead would drop it on the floor.
        goto(&mut runtime, inside_x, inside_y, &[press(7)], still);
        let (x, y) = cell(&runtime, 2);
        goto(&mut runtime, x, y, &[], still);
        goto(
            &mut runtime,
            x,
            y,
            &[release(8)],
            PointerScroll {
                vertical: -1,
                horizontal: 0,
            },
        );
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            2,
            "the notch arriving with the grab's last release reached nobody"
        );

        // Back onto the workspace the window is on, which the case below
        // needs: a client can only hold a grab where there is a client.
        goto(
            &mut runtime,
            x,
            y,
            &[],
            PointerScroll {
                vertical: 1,
                horizontal: 0,
            },
        );
        assert_eq!(runtime.scene.layout().active_workspace(), 1);

        // A press is the client's or td's and never both. A client holding a
        // grab by ANOTHER button, and one report carrying a left press over a
        // cell followed by both releases: the report ends with no grab, so the
        // grab alone cannot say the left press was already handed over — and
        // the strip must not spend it.
        let secondary = |time, state| PointerButtonInput {
            time,
            button: 273,
            state,
        };
        goto(&mut runtime, inside_x, inside_y, &[], still);
        goto(
            &mut runtime,
            inside_x,
            inside_y,
            &[secondary(9, PointerButtonState::Pressed)],
            still,
        );
        let (x, y) = cell(&runtime, 2);
        goto(&mut runtime, x, y, &[], still);
        let before = runtime.pointer_snapshot().revision;
        goto(
            &mut runtime,
            x,
            y,
            &[
                press(10),
                secondary(10, PointerButtonState::Released),
                release(10),
            ],
            still,
        );
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            1,
            "the strip spent a press the client had already been given"
        );
        assert!(
            runtime.pointer_snapshot().revision > before,
            "the press never reached the client holding the grab"
        );
        // The same button twice in ONE report, which is why ownership is
        // recorded per transition and not per button code: a left press the
        // grab takes, both releases, and a left press that is then nobody's.
        // Keyed by the code, that last press would wear the first one's owner
        // and the strip would refuse a press it was given outright.
        goto(&mut runtime, inside_x, inside_y, &[], still);
        goto(
            &mut runtime,
            inside_x,
            inside_y,
            &[secondary(11, PointerButtonState::Pressed)],
            still,
        );
        let (x, y) = cell(&runtime, 2);
        goto(&mut runtime, x, y, &[], still);
        let before = runtime.pointer_snapshot().revision;
        goto(
            &mut runtime,
            x,
            y,
            &[
                press(12),
                secondary(12, PointerButtonState::Released),
                release(12),
                press(12),
            ],
            still,
        );
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            2,
            "the strip refused a press that was nobody's"
        );
        assert!(
            runtime.pointer_snapshot().revision > before,
            "the press the grab took never reached the client"
        );
        goto(&mut runtime, x, y, &[release(13)], still);
        let (x, y) = cell(&runtime, 1);
        goto(&mut runtime, x, y, &[press(14)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        goto(&mut runtime, x, y, &[release(15)], still);

        // The same press on the same cell with nothing holding it IS the
        // strip's, which is the control saying the assertion above is about
        // ownership rather than about a cell that stopped answering.
        let (x, y) = cell(&runtime, 2);
        goto(&mut runtime, x, y, &[press(16)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 2);
        goto(&mut runtime, x, y, &[release(17)], still);
        let (x, y) = cell(&runtime, 1);
        goto(&mut runtime, x, y, &[press(18)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        goto(&mut runtime, x, y, &[release(19)], still);

        // The notch that arrives with the release ending TD'S OWN drag is the
        // strip's too, for the reason the client's grab was: what the report
        // leaves behind is what owns the wheel. Released over the status line,
        // which names no cell, so the drag lands nothing and the notch is the
        // only thing in the report that does anything.
        let handle = runtime
            .scene
            .tiled_placements(240, height)
            .first()
            .map(|placement| placement.band)
            .unwrap();
        goto(
            &mut runtime,
            handle.x + 2,
            handle.y + 2,
            &[press(20)],
            still,
        );
        assert!(
            runtime.dragging.is_some(),
            "the band press picked nothing up"
        );
        goto(
            &mut runtime,
            far_right,
            crate::bar::BAR_HEIGHT / 2,
            &[],
            still,
        );
        goto(
            &mut runtime,
            far_right,
            crate::bar::BAR_HEIGHT / 2,
            &[release(21)],
            PointerScroll {
                vertical: -1,
                horizontal: 0,
            },
        );
        assert!(runtime.dragging.is_none(), "the drag outlived its release");
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            2,
            "the notch arriving with the drag's last release reached nobody"
        );
        assert_eq!(
            runtime.scene.layout().workspace_of(key),
            Some(1),
            "the release over the status line moved the window"
        );
        let (x, y) = cell(&runtime, 1);
        goto(&mut runtime, x, y, &[press(22)], still);
        goto(&mut runtime, x, y, &[release(23)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 1);

        // A DROP THAT LANDS ON A CELL is the other half of that pair, and it
        // SPENDS the notch beside it for the reason a press does: the gesture
        // named a workspace outright and the wheel did not. The release above
        // named no cell, so nothing in the report but the notch did anything;
        // this one puts the window on the number it was aimed at and leaves
        // the view where the operator left it.
        goto(
            &mut runtime,
            handle.x + 2,
            handle.y + 2,
            &[press(24)],
            still,
        );
        assert!(
            runtime.dragging.is_some(),
            "the band press picked nothing up"
        );
        let (x, y) = cell(&runtime, 2);
        // The motion, the release and the notch in ONE report, which the
        // reader's batching makes the common shape and the only one that can
        // tell a hint read after the re-aim from one read before it: the press
        // left NO hint, a drag not aiming until it has left its own press
        // point, so an early read names no workspace and the notch is spent on
        // nothing. The restore below walks the other shape, the block already
        // standing when the release arrives.
        goto(
            &mut runtime,
            x,
            y,
            &[release(25)],
            PointerScroll {
                vertical: -1,
                horizontal: 0,
            },
        );
        assert_eq!(
            runtime.scene.layout().workspace_of(key),
            Some(2),
            "the drop never put the window on the cell it was aimed at"
        );
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            1,
            "the notch beside a drop that named a workspace switched the view"
        );
        // Put it back by hand, which restores what the blocks below expect
        // and walks the drop the other way with nothing in the report but the
        // gesture itself.
        goto(
            &mut runtime,
            x,
            y,
            &[],
            PointerScroll {
                vertical: -1,
                horizontal: 0,
            },
        );
        assert_eq!(runtime.scene.layout().active_workspace(), 2);
        goto(
            &mut runtime,
            handle.x + 2,
            handle.y + 2,
            &[press(26)],
            still,
        );
        assert!(
            runtime.dragging.is_some(),
            "the band press picked nothing up"
        );
        let (x, y) = cell(&runtime, 1);
        goto(&mut runtime, x, y, &[], still);
        goto(&mut runtime, x, y, &[release(27)], still);
        assert_eq!(runtime.scene.layout().workspace_of(key), Some(1));
        goto(&mut runtime, x, y, &[press(28)], still);
        goto(&mut runtime, x, y, &[release(29)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 1);

        // ALT changes nothing here, which two readings of `alt_press` have now
        // disagreed about. It is not "Alt is down": it is the compositor
        // CLAIMING a press, which it does only where the press could pick a
        // window up — and over the bar it could not, so the claim is never
        // made and the press arrives as any other.
        let alt = |runtime: &mut Runtime, down: bool| {
            runtime
                .modifiers(ModifierState {
                    depressed: if down { TEST_MOD_ALT } else { 0 },
                    ..ModifierState::default()
                })
                .unwrap()
        };
        let (x, y) = cell(&runtime, 2);
        alt(&mut runtime, true);
        goto(&mut runtime, x, y, &[press(30)], still);
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            2,
            "an Alt-held press on a cell switched nothing"
        );
        assert!(
            runtime.dragging.is_none(),
            "an Alt press over the bar picked something up"
        );
        goto(&mut runtime, x, y, &[release(31)], still);
        alt(&mut runtime, false);
        let (x, y) = cell(&runtime, 1);
        goto(&mut runtime, x, y, &[press(32)], still);
        goto(&mut runtime, x, y, &[release(33)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 1);

        // ONE REPORT IS ONE SWITCH, and the press is the half that names a
        // workspace outright. A wheel and a button reach one `SYN_REPORT`
        // together, and the cells the press hit-tests are the ones the
        // operator was pointing at — not the ones a notch in the same report
        // would have redrawn. The two are made to DISAGREE here: from
        // workspace 2 the strip is 1, 2 and the spare 3, and a two-notch spin
        // would land on 4, which redraws that third cell as a 4 under the
        // very pixel the press is on.
        let (x, y) = cell(&runtime, 2);
        goto(&mut runtime, x, y, &[press(34)], still);
        goto(&mut runtime, x, y, &[release(35)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 2);
        assert_eq!(runtime.scene.desks(), [1, 2, 3]);
        let (x, y) = cell(&runtime, 3);
        goto(
            &mut runtime,
            x,
            y,
            &[press(36)],
            PointerScroll {
                vertical: -2,
                horizontal: 0,
            },
        );
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            3,
            "the notch beside the press moved the cell it landed on"
        );
        goto(&mut runtime, x, y, &[release(37)], still);
        let (x, y) = cell(&runtime, 1);
        goto(&mut runtime, x, y, &[press(38)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        goto(&mut runtime, x, y, &[release(39)], still);

        // A portal dialog is modal to the pointer, and the strip is no
        // exception: the press is refused by the gate that refuses one on a
        // tile, and the wheel is refused beside it rather than being the one
        // gesture that reaches past a dialog the operator has to answer. The
        // notch here is the one that switched a moment ago, so what changed is
        // the dialog and not the gesture.
        let dialog = SurfaceKey {
            client: 2,
            object: 6,
        };
        runtime.commit(dialog, surface([7, 8, 9, 0])).unwrap();
        runtime
            .export_foreign_toplevel(key, "strip-switch-parent".to_string())
            .unwrap();
        assert_eq!(
            runtime.set_portal_parent(
                dialog,
                "strip-switch-parent",
                PortalManagerIdentity {
                    client: 2,
                    object: 20,
                    generation: 1,
                },
                1,
            ),
            Ok(Some(key))
        );
        let (x, y) = cell(&runtime, 2);
        goto(
            &mut runtime,
            x,
            y,
            &[],
            PointerScroll {
                vertical: -1,
                horizontal: 0,
            },
        );
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            1,
            "a notch reached the strip past a modal portal dialog"
        );
        goto(&mut runtime, x, y, &[press(40)], still);
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            1,
            "a press reached the strip past a modal portal dialog"
        );
        goto(&mut runtime, x, y, &[release(41)], still);
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn a_menu_over_the_bar_takes_the_press_and_leaves_the_notch() {
        // Two claims §1 makes about the strip and a menu, each a consequence
        // of code elsewhere — the press of the dismissal filter, the notch of
        // the model having no focus over the bar — and neither visible from
        // the strip's own tests. A change to either would flip them silently.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-strip-menu-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let window = SurfaceKey {
            client: 1,
            object: 10,
        };
        let first = SurfaceKey {
            client: 1,
            object: 20,
        };
        let second = SurfaceKey {
            client: 1,
            object: 21,
        };
        let _registrations = lend_popups(&mut runtime, 1, &[first.object, second.object]);
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        let placement = PopupPlacement {
            parent: window,
            x: 5,
            y: 7,
            width: 10,
            height: 10,
        };
        let paint =
            || Surface::from_shm_pixels(10, 10, [7u8, 8, 9, 0].repeat(100), SHM_XRGB8888).unwrap();
        let open = |runtime: &mut Runtime, menu: SurfaceKey| {
            runtime.grab_popup(menu).unwrap();
            runtime
                .commit_popup(menu, Some(paint()), placement, None, None)
                .unwrap();
            assert!(
                runtime.popup_placement(menu).is_some(),
                "the menu never went up, so this proves nothing"
            );
        };
        let goto = |runtime: &mut Runtime,
                    x: usize,
                    y: usize,
                    buttons: &[PointerButtonInput],
                    scroll: PointerScroll| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime.pointer_frame(1, dx, dy, buttons, scroll).unwrap()
        };
        let cell = |runtime: &Runtime, number: u8| {
            let desks = runtime.scene.desks();
            let (left, width) = crate::bar::desk_cell(&desks, number)
                .unwrap_or_else(|| panic!("the strip is not showing workspace {number}"));
            (left + width / 2, crate::bar::BAR_HEIGHT / 2)
        };
        let still = PointerScroll::default();

        // THE PRESS is spent closing the menu, here as anywhere else on
        // screen, so the cell it landed on switches nothing.
        open(&mut runtime, first);
        let (x, y) = cell(&runtime, 2);
        goto(&mut runtime, x, y, &[], still);
        goto(&mut runtime, x, y, &[press(1)], still);
        assert!(
            runtime.popup_placement(first).is_none(),
            "the press did not close the menu"
        );
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            1,
            "the press both closed the menu and switched the workspace"
        );
        // And the NEXT press is the strip's, so the assertion above is about
        // the menu rather than about a cell that stopped answering.
        goto(&mut runtime, x, y, &[release(2)], still);
        goto(&mut runtime, x, y, &[press(3)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 2);
        goto(&mut runtime, x, y, &[release(4)], still);
        let (x, y) = cell(&runtime, 1);
        goto(&mut runtime, x, y, &[press(5)], still);
        goto(&mut runtime, x, y, &[release(6)], still);
        assert_eq!(runtime.scene.layout().active_workspace(), 1);

        // THE NOTCH dismisses nothing — a menu no more stops it than it stops
        // `Super+2` — and the menu is still there on the way back, its window
        // having gone with the workspace and come back with it.
        open(&mut runtime, second);
        goto(
            &mut runtime,
            x,
            y,
            &[],
            PointerScroll {
                vertical: -1,
                horizontal: 0,
            },
        );
        assert_eq!(
            runtime.scene.layout().active_workspace(),
            2,
            "the menu swallowed a notch that was the strip's"
        );
        goto(
            &mut runtime,
            x,
            y,
            &[],
            PointerScroll {
                vertical: 1,
                horizontal: 0,
            },
        );
        assert_eq!(runtime.scene.layout().active_workspace(), 1);
        assert!(
            runtime.popup_placement(second).is_some(),
            "the notch closed the menu"
        );
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn dragging_a_title_band_drops_the_window_beside_where_it_was_released() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-band-drag-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        // Tall enough that THREE tiles stacked in a column each keep a real
        // client area: `least_output_height` reserves rows for one, and with
        // three the band eats the whole tile and every client rect is empty —
        // which a drop onto "the top half of a client" then silently answers
        // from a band instead.
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let keys: Vec<SurfaceKey> = (1..=3)
            .map(|object| SurfaceKey { client: 1, object })
            .collect();
        runtime
            .commit(*keys.first().unwrap(), surface([1, 2, 3, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(1).unwrap(), surface([4, 5, 6, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(2).unwrap(), surface([7, 8, 9, 0]))
            .unwrap();
        runtime
            .drop_below(*keys.get(2).unwrap(), *keys.get(1).unwrap())
            .unwrap();
        // `H[1, V[2, 3]]`: a window beside a column of two.
        let order = |runtime: &Runtime| {
            runtime
                .scene
                .tiled_placements(240, height)
                .iter()
                .map(|placement| placement.key.object)
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&runtime), [1, 2, 3]);
        // Guards the arrangement every drop below actually targets — a
        // column of THREE — rather than the two-tall one it starts as.
        let clients_are_real = |runtime: &Runtime| {
            runtime
                .scene
                .tiled_placements(240, height)
                .iter()
                .all(|placement| placement.rect.height > 0)
        };
        assert!(
            clients_are_real(&runtime),
            "the output is too short for these tiles to have client areas"
        );

        let band = |runtime: &Runtime, object: u32| {
            let placements = runtime.scene.tiled_placements(240, height);
            let at = placements
                .iter()
                .position(|placement| placement.key.object == object)
                .unwrap();
            *placements.get(at).unwrap()
        };
        let press = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        let release = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Released,
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, buttons, PointerScroll::default())
                .unwrap()
        };

        // Pick 1 up by its band and drop it on the TOP THIRD of 3's tile.
        // Horizontally CENTRED, so the top is the nearest edge by half a tile
        // rather than by the couple of pixels an inset corner would leave —
        // the zone is decided by proportion, and a corner is a coin toss the
        // tile's own shape settles.
        let handle = band(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(2)]);
        assert_eq!(runtime.keyboard_snapshot().focus, keys.first().copied());
        // Captured AFTER the press: picking the window up focuses it, and
        // focus publishes a layout of its own, so a snapshot from before it
        // would be moved by the press rather than by the drop.
        let published = runtime.layout_snapshot();
        let target = band(&runtime, 3).rect;
        goto(
            &mut runtime,
            target.x + target.width / 2,
            target.y + 2,
            &[release(3)],
        );
        assert_eq!(order(&runtime), [2, 1, 3], "the drop did not land above 3");
        assert!(clients_are_real(&runtime));
        // A drop that rearranges the tree owes the CLIENTS a round of
        // configures: a move nobody is told about is a move that did not
        // happen as far as they are concerned. Compared against the snapshot
        // taken before the drop, which is a different source from the tree.
        assert_ne!(
            runtime.layout_snapshot(),
            published,
            "the drop published no new layout"
        );
        runtime.scene.layout().check_invariants().unwrap();

        // The BOTTOM third of the same tile puts it below instead.
        let handle = band(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(4)]);
        let target = band(&runtime, 3).rect;
        goto(
            &mut runtime,
            target.x + target.width / 2,
            target.y + target.height - 3,
            &[release(5)],
        );
        assert_eq!(order(&runtime), [2, 3, 1], "the drop did not land below 3");

        // A release over the DESKTOP cancels rather than moving to nowhere.
        let handle = band(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(6)]);
        goto(&mut runtime, 0, height - 1, &[release(7)]);
        assert_eq!(order(&runtime), [2, 3, 1]);

        // And a press on a CLIENT area picks nothing up, so the release that
        // follows is not a drop: only the band is a handle.
        let source = band(&runtime, 1).rect;
        goto(&mut runtime, source.x + 2, source.y + 2, &[press(8)]);
        let target = band(&runtime, 2).rect;
        goto(&mut runtime, target.x + 2, target.y + 2, &[release(9)]);
        assert_eq!(order(&runtime), [2, 3, 1], "a client press began a drag");

        // An overlay going up mid-drag DROPS what was held: it covers the
        // screen the operator was aiming at, so there is no longer anywhere
        // they can be said to have meant.
        let handle = band(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(10)]);
        assert!(runtime.help(HelpAction::Toggle).unwrap());
        let target = band(&runtime, 2).rect;
        goto(&mut runtime, target.x + 2, target.y + 2, &[release(11)]);
        assert!(!runtime.help(HelpAction::Toggle).unwrap());
        assert_eq!(order(&runtime), [2, 3, 1], "a drag survived an overlay");

        // An overlay raised and DISMISSED from the keyboard, with the button
        // still held and the mouse never moved: no modal pointer frame ever
        // happens, so a guard that only ran on one would let this drop.
        let handle = band(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(14)]);
        assert!(runtime.help(HelpAction::Toggle).unwrap());
        assert!(!runtime.help(HelpAction::Toggle).unwrap());
        let target = band(&runtime, 2).rect;
        goto(&mut runtime, target.x + 2, target.y + 2, &[release(15)]);
        assert_eq!(
            order(&runtime),
            [2, 3, 1],
            "a drag outlived an overlay raised from the keyboard"
        );

        // A client already holding a grab owns every button. A RIGHT press on
        // a client area establishes one; the LEFT press that follows is routed
        // to that client, so picking a band up with it would make one button
        // both the window's and the compositor's — and move focus mid-grab.
        let right = |time, state| PointerButtonInput {
            time,
            button: 273,
            state,
        };
        let held = band(&runtime, 2).rect;
        goto(
            &mut runtime,
            held.x + 2,
            held.y + 2,
            &[right(18, PointerButtonState::Pressed)],
        );
        assert!(runtime.pointer.grab_surface().is_some(), "no grab was held");
        let focused = runtime.keyboard_snapshot().focus;
        let handle = band(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(19)]);
        assert_eq!(runtime.keyboard_snapshot().focus, focused, "focus moved");
        let target = band(&runtime, 3).rect;
        goto(&mut runtime, target.x + 2, target.y + 2, &[release(20)]);
        assert_eq!(order(&runtime), [2, 3, 1], "a grabbed button began a drag");
        goto(
            &mut runtime,
            target.x + 2,
            target.y + 2,
            &[right(21, PointerButtonState::Released)],
        );

        // A whole CLIENT going away is the second forget path and a second
        // call site, so it is asserted rather than taken on trust. Its window
        // joins as a fourth, is picked up, and the client is destroyed.
        let guest = SurfaceKey {
            client: 2,
            object: 1,
        };
        runtime.commit(guest, surface([2, 2, 2, 0])).unwrap();
        let handle = runtime
            .scene
            .tiled_placements(240, height)
            .iter()
            .position(|placement| placement.key == guest)
            .and_then(|at| runtime.scene.tiled_placements(240, height).get(at).copied())
            .unwrap()
            .band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(24)]);
        runtime.remove_client(2).unwrap();
        // Reconnecting reuses the same key, which is the whole hazard: a
        // forget that only made the drag name nothing would be invisible,
        // since a drop of a window no longer in the tree is refused anyway.
        runtime.commit(guest, surface([3, 3, 3, 0])).unwrap();
        let survivors = order(&runtime);
        let target = band(&runtime, 3).rect;
        goto(&mut runtime, target.x + 2, target.y + 2, &[release(25)]);
        assert_eq!(
            order(&runtime),
            survivors,
            "a destroyed client's drag outlived it"
        );
        runtime.remove_client(2).unwrap();

        // A window that GOES AWAY mid-drag takes the drag with it. Object ids
        // are recycled per client, so a stale one can come to name a different
        // window and the release would move one nobody picked up.
        let handle = band(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(22)]);
        runtime.remove(*keys.first().unwrap()).unwrap();
        runtime
            .commit(*keys.first().unwrap(), surface([9, 9, 9, 0]))
            .unwrap();
        let reopened = order(&runtime);
        let target = band(&runtime, 3).rect;
        goto(&mut runtime, target.x + 2, target.y + 2, &[release(23)]);
        assert_eq!(
            order(&runtime),
            reopened,
            "a recycled id inherited a drag it never began"
        );

        // UNMAPPING is the third way a window leaves, and unlike the two
        // above it can be undone: the same surface maps again and is the same
        // window, so a drag that survived would come back to life and move it
        // under a button pressed before it ever vanished.
        let handle = band(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(26)]);
        runtime.unmap(*keys.first().unwrap()).unwrap();
        runtime
            .commit(*keys.first().unwrap(), surface([6, 6, 6, 0]))
            .unwrap();
        let remapped = order(&runtime);
        let target = band(&runtime, 3).rect;
        goto(&mut runtime, target.x + 2, target.y + 2, &[release(27)]);
        assert_eq!(
            order(&runtime),
            remapped,
            "a remapped window inherited the drag it was unmapped under"
        );

        // The LAUNCHER is the other overlay and a second call site, so it
        // gets the same assertion rather than being taken on trust.
        let handle = band(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(16)]);
        runtime.launcher(LauncherAction::Open).unwrap();
        assert!(runtime.launcher_visible());
        runtime.launcher(LauncherAction::Close).unwrap();
        let target = band(&runtime, 2).rect;
        goto(&mut runtime, target.x + 2, target.y + 2, &[release(17)]);
        assert_eq!(
            order(&runtime),
            [2, 3, 1],
            "a drag outlived the launcher opening over it"
        );

        // And nothing is picked up while one is up, so the release after it
        // closes is not a drop either.
        assert!(runtime.help(HelpAction::Toggle).unwrap());
        let handle = band(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(12)]);
        assert!(!runtime.help(HelpAction::Toggle).unwrap());
        let target = band(&runtime, 2).rect;
        goto(&mut runtime, target.x + 2, target.y + 2, &[release(13)]);
        assert_eq!(order(&runtime), [2, 3, 1], "an overlay let a drag begin");
        runtime.scene.layout().check_invariants().unwrap();
    }

    /// A STACKED column of `count` windows, and the press point on the first
    /// leaf's band from which the threshold is observable: one pixel past it
    /// is the NEXT leaf's band.
    ///
    /// It has to be a stack, and that is the whole difficulty of testing a
    /// threshold now. Anywhere else a gap sits between two tiles, so a pointer
    /// that has just crossed the threshold is over no window at all — and with
    /// the picture static a drag shows nothing until the pointer is over
    /// ANOTHER window, so both sides of the boundary would answer the same. A
    /// stack's bands abut, which is what makes the two pixels either side of
    /// the threshold say different things.
    fn a_stack(cleanup: &Cleanup, count: u32) -> (Runtime, usize, (i32, i32), (i32, i32)) {
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 1600, height, 1600 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        for object in 1..=count {
            runtime
                .commit(SurfaceKey { client: 1, object }, surface([1, 2, 3, 0]))
                .unwrap();
        }
        runtime.command(Command::ToggleGrouped).unwrap();
        let band = runtime
            .scene
            .tiled_placements(1600, height)
            .iter()
            .position(|placement| placement.key.object == 1)
            .and_then(|at| {
                runtime
                    .scene
                    .tiled_placements(1600, height)
                    .get(at)
                    .copied()
            })
            .map(|placement| placement.band)
            .unwrap();
        let reach = usize::try_from(DRAG_THRESHOLD).unwrap() + 1;
        assert!(
            band.height > reach,
            "a band is too short to hold the threshold"
        );
        let at = (
            i32::try_from(band.x + band.width / 2).unwrap(),
            i32::try_from(band.y + band.height - reach).unwrap(),
        );
        // A point that MOVES the pressed window, which the pixel past the
        // threshold does not: that one is the top half of the next leaf's
        // band, and inserting 1 before 2 leaves the run exactly as it was.
        // The bottom half of the LAST band puts it at the end instead.
        let last = runtime
            .scene
            .tiled_placements(1600, height)
            .last()
            .map(|placement| placement.band)
            .unwrap();
        let lands = (
            i32::try_from(last.x + last.width / 2).unwrap(),
            i32::try_from(last.y + last.height - 1).unwrap(),
        );
        (runtime, height, at, lands)
    }

    /// The block a drag is promising, if any.
    fn block(runtime: &Runtime) -> Option<crate::layout::Rect> {
        runtime.scene.hint_area()
    }

    #[test]
    fn the_threshold_measures_both_axes_from_the_press_point() {
        // The threshold itself, asked directly. Through a gesture only one
        // axis is reachable — a stack's bands abut vertically and span their
        // container horizontally — so the other would go untested, and a
        // per-axis rule is exactly the kind a single-axis probe cannot tell
        // from a one-axis one.
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };
        let press = (100, 100);
        let fresh = || Drag {
            key,
            held_by_alt: false,
            press,
            escaped: false,
        };
        for (dx, dy) in [
            (0, 0),
            (DRAG_THRESHOLD, 0),
            (-DRAG_THRESHOLD, 0),
            (0, DRAG_THRESHOLD),
            (0, -DRAG_THRESHOLD),
            // The corner, eleven pixels away: a true-distance rule would let
            // this one through, which is what makes per-axis a decision
            // rather than an implementation detail.
            (DRAG_THRESHOLD, DRAG_THRESHOLD),
        ] {
            let mut drag = fresh();
            assert!(
                drag.aiming_from((press.0 + dx, press.1 + dy)).is_none(),
                "{dx},{dy} escaped the threshold"
            );
        }
        for (dx, dy) in [
            (DRAG_THRESHOLD + 1, 0),
            (-DRAG_THRESHOLD - 1, 0),
            (0, DRAG_THRESHOLD + 1),
            (0, -DRAG_THRESHOLD - 1),
        ] {
            let mut drag = fresh();
            assert_eq!(
                drag.aiming_from((press.0 + dx, press.1 + dy)),
                Some(key),
                "{dx},{dy} did not escape the threshold"
            );
            // Latched: back on the press point it still aims, which is what
            // keeps the block answering the pointer all the way home.
            assert_eq!(drag.aiming_from(press), Some(key));
        }
    }

    #[test]
    fn a_press_that_does_not_leave_its_own_point_is_still_a_click() {
        // Half of what replaced the dead zone, and the half that zone existed
        // for: a click on a title bar has to stay a click.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-drag-click-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let (mut runtime, height, (at_x, at_y), lands) = a_stack(&cleanup, 4);
        let order = |runtime: &Runtime| {
            runtime
                .scene
                .tiled_placements(1600, height)
                .iter()
                .map(|placement| placement.key.object)
                .collect::<Vec<_>>()
        };
        let goto = |runtime: &mut Runtime, x: i32, y: i32, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            runtime
                .pointer_frame(1, x - at_x, y - at_y, buttons, PointerScroll::default())
                .unwrap()
        };
        let settled = order(&runtime);

        for dy in [0, DRAG_THRESHOLD] {
            goto(&mut runtime, at_x, at_y, &[press(2)]);
            goto(&mut runtime, at_x, at_y + dy, &[]);
            assert!(block(&runtime).is_none(), "a click of {dy} promised a drop");
            goto(&mut runtime, at_x, at_y + dy, &[release(3)]);
            assert_eq!(order(&runtime), settled, "a click of {dy} moved a window");
        }

        // A frame carrying MOTION and the release together, which is how the
        // reader coalesces one and the only way to reach the threshold on the
        // release path: with the pointer already where it was, `moved` is
        // false and that guard alone suppresses the drop.
        goto(&mut runtime, at_x, at_y, &[press(4)]);
        goto(&mut runtime, at_x, at_y + DRAG_THRESHOLD, &[release(5)]);
        assert_eq!(order(&runtime), settled, "a release frame dropped a window");

        // The positive control: the same press point, dragged far enough to
        // land somewhere, DOES move a window — so the assertions above are
        // about the threshold rather than about a gesture that could never
        // have moved anything.
        goto(&mut runtime, at_x, at_y, &[press(6)]);
        goto(&mut runtime, at_x, at_y + DRAG_THRESHOLD + 1, &[]);
        assert!(
            block(&runtime).is_some(),
            "this press point promises nothing"
        );
        goto(&mut runtime, lands.0, lands.1, &[]);
        goto(&mut runtime, lands.0, lands.1, &[release(7)]);
        assert_ne!(order(&runtime), settled, "the drop landed nothing");
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn a_drop_that_moves_nothing_still_takes_its_block_off_the_screen() {
        // A drop can land exactly where the window already is: the pixel past
        // the threshold is the top half of the NEXT leaf's band, and inserting
        // 1 before 2 leaves the run as it was. The LAYOUT is right to report
        // no change — that is what stops the commonest gesture there is
        // costing a round of configures — but the SCREEN still has a block on
        // it, and reporting "nothing happened" for both leaves a blue
        // rectangle standing until something unrelated repaints.
        //
        // Read off the FRAMEBUFFER rather than off the hint, because the hint
        // is gone either way: the drop consumed it. What the bug loses is the
        // paint that would have taken it off the screen — so the comparison
        // is against the frame that HAD the block, taken with the pointer
        // already where the release happens. A baseline from before the
        // gesture would differ by the cursor as well as by the block.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-noop-drop-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let (mut runtime, height, (at_x, at_y), _) = a_stack(&cleanup, 4);
        let order = |runtime: &Runtime| {
            runtime
                .scene
                .tiled_placements(1600, height)
                .iter()
                .map(|placement| placement.key.object)
                .collect::<Vec<_>>()
        };
        let goto = |runtime: &mut Runtime, x: i32, y: i32, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            runtime
                .pointer_frame(1, x - at_x, y - at_y, buttons, PointerScroll::default())
                .unwrap()
        };
        runtime.flush_paint().unwrap();
        let settled_order = order(&runtime);

        goto(&mut runtime, at_x, at_y, &[press(2)]);
        let held = fs::read(&cleanup.0).unwrap();
        let crossed = at_y + DRAG_THRESHOLD + 1;
        goto(&mut runtime, at_x, crossed, &[]);
        assert!(block(&runtime).is_some(), "no block went up");
        let aiming = fs::read(&cleanup.0).unwrap();
        assert_ne!(aiming, held, "the block was never painted");

        goto(&mut runtime, at_x, crossed, &[release(3)]);
        assert_eq!(
            order(&runtime),
            settled_order,
            "this drop was supposed to move nothing"
        );
        assert_ne!(
            fs::read(&cleanup.0).unwrap(),
            aiming,
            "a drop that moved nothing stranded its block on the screen"
        );
        assert!(block(&runtime).is_none(), "the block outlived the release");
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn a_drag_shows_a_block_over_the_window_it_would_land_on() {
        // The drag as an operator sees it now: nothing moves while the button
        // is down, a block says where the window would go, and the release is
        // what moves it.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-drag-block-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let (mut runtime, height, (at_x, at_y), lands) = a_stack(&cleanup, 4);
        let order = |runtime: &Runtime| {
            runtime
                .scene
                .tiled_placements(1600, height)
                .iter()
                .map(|placement| placement.key.object)
                .collect::<Vec<_>>()
        };
        let goto = |runtime: &mut Runtime, x: i32, y: i32, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            runtime
                .pointer_frame(1, x - at_x, y - at_y, buttons, PointerScroll::default())
                .unwrap()
        };
        let settled = order(&runtime);
        let crossed = at_y + DRAG_THRESHOLD + 1;

        goto(&mut runtime, at_x, at_y, &[press(2)]);
        goto(&mut runtime, at_x, at_y + DRAG_THRESHOLD, &[]);
        assert!(block(&runtime).is_none(), "the threshold was crossed early");
        goto(&mut runtime, at_x, crossed, &[]);
        let promised = block(&runtime).expect("a pixel past the threshold promised nothing");
        assert_eq!(order(&runtime), settled, "the block moved a window");

        // Latched, and the observable is that coming home RE-AIMS rather than
        // freezing: over its own band there is nothing to land on, so the
        // block goes. A drag that stopped aiming would leave the stale one up
        // and the release would take it.
        goto(&mut runtime, at_x, at_y, &[]);
        assert!(
            block(&runtime).is_none(),
            "the block outlived the aim that put it up"
        );
        assert_eq!(order(&runtime), settled);

        // And back out again, to the same promise.
        goto(&mut runtime, at_x, crossed, &[]);
        assert_eq!(block(&runtime), Some(promised));

        // Then on to a point that MOVES it — the pixel past the threshold is
        // the top half of the next band, and inserting 1 before 2 leaves the
        // run as it was — and the release takes exactly what was promised.
        goto(&mut runtime, lands.0, lands.1, &[]);
        let taken = block(&runtime).expect("the landing point promised nothing");
        assert_ne!(taken, promised, "the landing point is the same promise");
        goto(&mut runtime, lands.0, lands.1, &[release(3)]);
        assert_ne!(order(&runtime), settled, "the release landed nothing");
        assert!(block(&runtime).is_none(), "the block outlived the release");
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn a_press_that_picks_a_window_up_ends_the_drag_before_it() {
        // A batch can carry two presses with no release between them — one
        // that overflows its transition limit is reset, and the release in it
        // is what goes. The second press installs a new drag, which does not
        // aim until it leaves its OWN press point; a block left standing would
        // therefore sit on screen with nothing rebuilding it, and the release
        // would land the drop the PREVIOUS drag had chosen. A click on one
        // window's band moving a different window.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-drag-restart-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let (mut runtime, height, (at_x, at_y), _) = a_stack(&cleanup, 4);
        let order = |runtime: &Runtime| {
            runtime
                .scene
                .tiled_placements(1600, height)
                .iter()
                .map(|placement| placement.key.object)
                .collect::<Vec<_>>()
        };
        let goto = |runtime: &mut Runtime, x: i32, y: i32, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            runtime
                .pointer_frame(1, x - at_x, y - at_y, buttons, PointerScroll::default())
                .unwrap()
        };
        let settled = order(&runtime);

        // Pick 1 up and aim it at a band that is not its own, so there is a
        // block to inherit.
        goto(&mut runtime, at_x, at_y, &[press(2)]);
        goto(&mut runtime, at_x, at_y + DRAG_THRESHOLD + 1, &[]);
        assert!(block(&runtime).is_some(), "there is no block to inherit");

        // A second press with no release between.
        goto(&mut runtime, at_x, at_y, &[press(3)]);
        assert!(
            block(&runtime).is_none(),
            "the new drag inherited the previous one's block"
        );
        goto(&mut runtime, at_x + 1, at_y, &[]);
        goto(&mut runtime, at_x + 1, at_y, &[release(4)]);
        assert_eq!(
            order(&runtime),
            settled,
            "a click on one band landed another window's drop"
        );
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn a_drag_shows_its_drop_before_the_button_is_released() {
        // The drag as an operator performs it, in the frames it actually
        // arrives in: press, then MOTION, then release. The old indicator was
        // computed at the release, so nothing on screen between those frames
        // said where the window would land. Now the motion frame IS the
        // landing, and the release keeps it.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-drag-block-frames-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let keys: Vec<SurfaceKey> = (1..=3)
            .map(|object| SurfaceKey { client: 1, object })
            .collect();
        runtime
            .commit(*keys.first().unwrap(), surface([1, 2, 3, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(1).unwrap(), surface([4, 5, 6, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(2).unwrap(), surface([7, 8, 9, 0]))
            .unwrap();
        runtime
            .drop_below(*keys.get(2).unwrap(), *keys.get(1).unwrap())
            .unwrap();
        let tiles = |runtime: &Runtime| runtime.scene.tiled_placements(240, height);
        let order = |runtime: &Runtime| {
            tiles(runtime)
                .iter()
                .map(|placement| placement.key.object)
                .collect::<Vec<_>>()
        };
        assert_eq!(order(&runtime), [1, 2, 3]);
        let band = |runtime: &Runtime, object: u32| {
            let placements = tiles(runtime);
            let at = placements
                .iter()
                .position(|placement| placement.key.object == object)
                .unwrap();
            *placements.get(at).unwrap()
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, buttons, PointerScroll::default())
                .unwrap()
        };
        let press = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        let release = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Released,
        };

        // Picking 1 up moves nothing yet: the pointer has not left the press
        // point. Geometry rather than whole placements, since the press
        // legitimately takes focus and focus is one of their fields.
        let geometry = |runtime: &Runtime| {
            tiles(runtime)
                .iter()
                .map(|placement| (placement.key.object, placement.rect, placement.band))
                .collect::<Vec<_>>()
        };
        let undragged = geometry(&runtime);
        let handle = band(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(2)]);
        assert_eq!(
            geometry(&runtime),
            undragged,
            "the press alone moved a window"
        );
        let picked_up = runtime.layout_snapshot();

        // The motion frame, with the button still down and no release in it.
        // The bottom of 3's tile, horizontally centred so the nearest edge is
        // the bottom by half a tile rather than by the two pixels an inset
        // corner leaves.
        let target = band(&runtime, 3).rect;
        let aimed = (target.x + target.width / 2, target.y + target.height - 3);
        goto(&mut runtime, aimed.0, aimed.1, &[]);
        assert!(
            block(&runtime).is_some(),
            "the drop was not promised before the release"
        );
        assert_eq!(order(&runtime), [1, 2, 3], "the block moved a window");
        // Clients are told NOTHING until the release. The block is drawn over
        // the arrangement rather than replacing it, so a client that redrew
        // mid-drag is still drawing the tile it actually has.
        assert_eq!(
            runtime.layout_snapshot(),
            picked_up,
            "aiming published a layout"
        );
        assert_eq!(
            runtime.keyboard_snapshot().focus,
            keys.first().copied(),
            "aiming moved the keyboard"
        );

        // The release, which is where everything happens: the drop lands, the
        // clients are configured for it, and the block comes down.
        goto(&mut runtime, aimed.0, aimed.1, &[release(3)]);
        assert_eq!(
            order(&runtime),
            [2, 3, 1],
            "the release did not land the drop"
        );
        assert_ne!(
            runtime.layout_snapshot(),
            picked_up,
            "the drop never reached the clients"
        );
        assert!(block(&runtime).is_none(), "the block outlived the release");
        runtime.scene.layout().check_invariants().unwrap();

        // Aiming somewhere and then leaving every tile puts the arrangement
        // back, so a cancelled drag looks like one BEFORE the button is let
        // go rather than only after.
        let settled = geometry(&runtime);
        let handle = band(&runtime, 2).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(4)]);
        let target = band(&runtime, 1).rect;
        goto(&mut runtime, target.x + 2, target.y + 2, &[]);
        assert!(block(&runtime).is_some(), "the drag promised nothing");
        assert_eq!(geometry(&runtime), settled, "the block moved a window");
        goto(&mut runtime, 0, height - 1, &[]);
        assert!(
            block(&runtime).is_none(),
            "leaving every tile left a block promising a landing"
        );
        assert_eq!(geometry(&runtime), settled);
        goto(&mut runtime, 0, height - 1, &[release(5)]);
        assert_eq!(geometry(&runtime), settled);
        runtime.scene.layout().check_invariants().unwrap();

        // A frame carrying a RELEASE and then a PRESS — one window dropped
        // and the next picked up in a single batch, which evdev keeps whole
        // up to its SYN_REPORT. Handled out of order, the new drag would
        // consume the old one's release: the drop lost and the drag ended
        // where it began.
        let start = order(&runtime);
        let dragged = *start.first().unwrap();
        let handle = band(&runtime, dragged).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(6)]);
        // The BOTTOM half of the next window's BAND, which puts the dragged
        // window after it in the run.
        //
        // Both halves of the frame want something from that one point: the
        // release needs a drop that MOVES something, and the press needs a
        // BAND to pick the next window up by — in the arrangement the release
        // just committed, which is a second geometry again. A band is the one
        // kind of point that can be both, since the drop lands in the run the
        // band belongs to and a band is what a bare press takes.
        let onto = {
            let placements = runtime.scene.tiled_placements(240, height);
            let at = placements
                .iter()
                .position(|placement| placement.key.object == *start.get(1).unwrap())
                .unwrap();
            placements.get(at).unwrap().band
        };
        let aim = (
            onto.x + onto.width / 2,
            onto.y + onto.height.saturating_sub(1),
        );
        goto(&mut runtime, aim.0, aim.1, &[release(7), press(8)]);
        assert_eq!(
            order(&runtime),
            [*start.get(1).unwrap(), dragged, *start.get(2).unwrap()],
            "the release in a release-then-press frame dropped nothing"
        );
        assert!(
            runtime.dragging.is_some(),
            "the press in a release-then-press frame picked nothing up"
        );
        goto(&mut runtime, 0, height - 1, &[release(9)]);
        runtime.scene.layout().check_invariants().unwrap();

        // A release that arrives with the pointer STILL, after something
        // invalidated the block, lands nothing. Recomputing one on a still
        // pointer would commit an answer the operator never saw a block for:
        // a mutation moves tiles under a motionless pointer, so the drop it
        // computed would be aimed at whatever slid beneath them.
        let settled = geometry(&runtime);
        let handle = band(&runtime, *order(&runtime).first().unwrap()).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(10)]);
        let onto = band(&runtime, *order(&runtime).get(1).unwrap()).rect;
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[]);
        assert!(block(&runtime).is_some(), "the drag promised nothing");
        // A mutation that changes NOTHING itself still drops the block, since
        // the block names a tile in an arrangement the mutation may have
        // moved: a surface that was never in the layout detaching is the
        // case, and its own answer is "no change". The clients are owed
        // nothing by it, which is the whole difference from the preview this
        // replaced: they were never told the block in the first place.
        let held = runtime.layout_snapshot();
        runtime
            .remove(SurfaceKey {
                client: 8,
                object: 8,
            })
            .unwrap();
        assert!(block(&runtime).is_none(), "the block outlived its base");
        assert_eq!(geometry(&runtime), settled, "the block moved a window");
        assert_eq!(
            runtime.layout_snapshot(),
            held,
            "a block coming down reconfigured the clients"
        );
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[release(13)]);
        assert_eq!(
            geometry(&runtime),
            settled,
            "a still release after an invalidated block moved a window"
        );

        // A press that picks NOTHING up ends whatever was live rather than
        // leaving a block standing with nothing able to commit or clear it.
        // Not reachable while every release arrives — a second press of a
        // held button is not forwarded — but a batch that overflows its
        // transition limit is reset, and the release in it is what goes.
        let handle = band(&runtime, *order(&runtime).first().unwrap()).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(14)]);
        let onto = band(&runtime, *order(&runtime).get(1).unwrap()).rect;
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[]);
        assert!(block(&runtime).is_some(), "the drag promised nothing");
        // From the SAME point, so the press is the only thing that could have
        // taken the block down: a pointer moving off every tile would clear
        // it on its own and the assertion would hold either way.
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[press(15)]);
        assert!(runtime.dragging.is_none(), "the drag outlived a lost press");
        assert!(
            block(&runtime).is_none(),
            "a press that picked nothing up stranded the block"
        );
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[release(16)]);
        assert_eq!(geometry(&runtime), settled);

        // A window ARRIVING drops the block too, which is the same
        // invalidation over a real layout change rather than over a mutation
        // that moved nothing.
        let handle = band(&runtime, *order(&runtime).first().unwrap()).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(12)]);
        let onto = band(&runtime, *order(&runtime).get(1).unwrap()).rect;
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[]);
        assert!(block(&runtime).is_some(), "the drag promised nothing");
        let guest = SurfaceKey {
            client: 3,
            object: 1,
        };
        runtime.commit(guest, surface([5, 5, 5, 0])).unwrap();
        assert!(block(&runtime).is_none(), "the block outlived a new window");
        let arrived = geometry(&runtime);
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[release(11)]);
        assert_eq!(
            geometry(&runtime),
            arrived,
            "a still release after an invalidated block moved a window"
        );
        runtime.remove(guest).unwrap();
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn an_alt_press_drags_a_window_and_letting_alt_go_abandons_it() {
        // The second way to pick a window up: ALT and the left button, from
        // anywhere on it rather than from its title band alone. The band is
        // the handle that exists without a modifier; the modifier is what
        // makes the whole window one. Letting ALT go before the button
        // abandons the gesture — the modifier is half of what holds it open,
        // and the block it was promising comes down with it — where letting
        // the BUTTON go completes it.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-alt-drag-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let keys: Vec<SurfaceKey> = (1..=3)
            .map(|object| SurfaceKey { client: 1, object })
            .collect();
        runtime
            .commit(*keys.first().unwrap(), surface([1, 2, 3, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(1).unwrap(), surface([4, 5, 6, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(2).unwrap(), surface([7, 8, 9, 0]))
            .unwrap();
        runtime
            .drop_below(*keys.get(2).unwrap(), *keys.get(1).unwrap())
            .unwrap();
        let tiles = |runtime: &Runtime| runtime.scene.tiled_placements(240, height);
        let order = |runtime: &Runtime| {
            tiles(runtime)
                .iter()
                .map(|placement| placement.key.object)
                .collect::<Vec<_>>()
        };
        let geometry = |runtime: &Runtime| {
            tiles(runtime)
                .iter()
                .map(|placement| (placement.key.object, placement.rect, placement.band))
                .collect::<Vec<_>>()
        };
        let at = |runtime: &Runtime, object: u32| {
            let placements = tiles(runtime);
            let index = placements
                .iter()
                .position(|placement| placement.key.object == object)
                .unwrap();
            *placements.get(index).unwrap()
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, buttons, PointerScroll::default())
                .unwrap()
        };
        let press = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        let release = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Released,
        };
        let alt = |runtime: &mut Runtime, down: bool| {
            runtime
                .modifiers(ModifierState {
                    depressed: if down { TEST_MOD_ALT } else { 0 },
                    ..ModifierState::default()
                })
                .unwrap();
        };
        assert_eq!(order(&runtime), [1, 2, 3]);

        // What the CLIENT is told, which is the half no geometry can show. A
        // grab is only established by a press, so it answers for the press
        // alone; that the RELEASE of a withheld press is inert is the pointer
        // model's own rule — it sends one only for a press it delivered — and
        // is asserted here rather than assumed, since the gesture rests on
        // it in place of bookkeeping of its own.
        let subscription = runtime
            .subscribe_input_with_activity(
                1,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, events_stop) = subscription.split();
        let buttons_seen = |events: &Receiver<KeyboardDelivery>| {
            let mut seen = Vec::new();
            loop {
                match events.try_recv() {
                    Ok(KeyboardDelivery::Pointer(frame)) => {
                        seen.extend(frame.events.into_iter().filter(|event| {
                            matches!(event, crate::pointer::PointerEvent::Button { .. })
                        }));
                    }
                    Ok(_) => {}
                    // A dead channel drains empty, which is what every
                    // assertion below expects to see, so it is refused rather
                    // than counted as "nothing was delivered".
                    Err(TryRecvError::Disconnected) => panic!("the client's channel closed"),
                    Err(TryRecvError::Empty) => break,
                }
            }
            seen
        };

        // Without ALT, a press on a CLIENT area is the client's: it picks
        // nothing up and DOES establish a grab. That contrast is the point of
        // the modifier, so it is asserted rather than assumed.
        let body = at(&runtime, 1).rect;
        goto(&mut runtime, body.x + 2, body.y + 2, &[press(2)]);
        assert!(runtime.dragging.is_none(), "a bare client press dragged");
        assert!(
            runtime.pointer.grab_surface().is_some(),
            "a bare client press was withheld"
        );
        goto(&mut runtime, body.x + 2, body.y + 2, &[release(3)]);
        assert_eq!(
            buttons_seen(&events).len(),
            2,
            "a bare press and release did not reach the client"
        );

        // With ALT the same press is the COMPOSITOR's. No grab is
        // established, because the client is never told about it.
        alt(&mut runtime, true);
        let settled = geometry(&runtime);
        goto(&mut runtime, body.x + 2, body.y + 2, &[press(4)]);
        assert!(
            runtime.dragging.is_some(),
            "an alt press on a client area picked nothing up"
        );
        assert!(
            runtime.pointer.grab_surface().is_none(),
            "the alt press established a grab"
        );
        assert_eq!(
            buttons_seen(&events),
            [],
            "the alt press reached the client"
        );
        assert_eq!(
            geometry(&runtime),
            settled,
            "the press alone moved a window"
        );

        // It drags like any other: a block says where it would land, nothing
        // moves while the button is down, and the release is what moves it.
        let onto = at(&runtime, 3).rect;
        let aimed = (onto.x + onto.width / 2, onto.y + onto.height - 3);
        goto(&mut runtime, aimed.0, aimed.1, &[]);
        assert!(block(&runtime).is_some(), "the alt drag promised nothing");
        assert_eq!(geometry(&runtime), settled, "the block moved a window");
        goto(&mut runtime, aimed.0, aimed.1, &[release(5)]);
        assert_eq!(order(&runtime), [2, 3, 1], "the release landed nothing");
        assert!(block(&runtime).is_none(), "the block outlived the release");
        assert!(runtime.dragging.is_none());
        assert_eq!(
            buttons_seen(&events),
            [],
            "the release of a withheld press reached the client"
        );
        runtime.scene.layout().check_invariants().unwrap();

        // Letting ALT go first takes the block down, and the release that
        // follows still reaches no client: the press it belongs to was never
        // delivered, whatever became of the drag in between.
        let settled = geometry(&runtime);
        let body = at(&runtime, *order(&runtime).first().unwrap()).rect;
        goto(&mut runtime, body.x + 2, body.y + 2, &[press(6)]);
        let onto = at(&runtime, *order(&runtime).get(2).unwrap()).rect;
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[]);
        assert!(block(&runtime).is_some(), "the alt drag promised nothing");
        alt(&mut runtime, false);
        assert!(
            block(&runtime).is_none(),
            "letting alt go left a block promising a landing"
        );
        assert_eq!(geometry(&runtime), settled, "letting alt go moved a window");
        assert!(runtime.dragging.is_none(), "the alt drag outlived alt");

        // Moving on with the button still down promises nothing, since the
        // gesture is over rather than merely paused.
        let elsewhere = at(&runtime, *order(&runtime).get(1).unwrap()).rect;
        goto(&mut runtime, elsewhere.x + 2, elsewhere.y + 2, &[]);
        assert!(block(&runtime).is_none(), "an abandoned drag came back");
        assert_eq!(geometry(&runtime), settled);
        goto(
            &mut runtime,
            elsewhere.x + 2,
            elsewhere.y + 2,
            &[release(7)],
        );
        assert_eq!(geometry(&runtime), settled, "the release moved a window");
        assert_eq!(
            buttons_seen(&events),
            [],
            "the release of a press abandoned with alt reached the client"
        );
        runtime.scene.layout().check_invariants().unwrap();

        // A band pressed UNDER alt is an alt drag like any other, so letting
        // the modifier go abandons it. Which gesture a press begins is
        // decided by whether alt was down AT THE PRESS.
        alt(&mut runtime, true);
        let settled = geometry(&runtime);
        let handle = at(&runtime, *order(&runtime).first().unwrap()).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(8)]);
        let onto = at(&runtime, *order(&runtime).get(2).unwrap()).rect;
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[]);
        assert!(block(&runtime).is_some(), "the band drag promised nothing");
        alt(&mut runtime, false);
        assert!(
            block(&runtime).is_none(),
            "a band pressed under alt was not held by it"
        );
        assert_eq!(geometry(&runtime), settled);
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[release(9)]);

        // And one pressed WITHOUT it is not: the modifier going up and down
        // during that drag changes nothing, and the release lands exactly the
        // block that was on screen.
        let handle = at(&runtime, *order(&runtime).first().unwrap()).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(22)]);
        alt(&mut runtime, true);
        alt(&mut runtime, false);
        let onto = at(&runtime, *order(&runtime).get(2).unwrap()).rect;
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[]);
        assert!(
            block(&runtime).is_some(),
            "a band drag was abandoned with alt"
        );
        goto(&mut runtime, onto.x + 2, onto.y + 2, &[release(23)]);
        assert_ne!(geometry(&runtime), settled, "the release landed nothing");
        runtime.scene.layout().check_invariants().unwrap();

        // A client already holding a grab keeps its button, ALT or not. Such
        // a press IS delivered to the grabbing surface, so taking it for a
        // gesture would make one button both the window's and the
        // compositor's — and the filter and the drag would disagree about
        // which of them owned it.
        let right = |time, state| PointerButtonInput {
            time,
            button: 273,
            state,
        };
        let body = at(&runtime, *order(&runtime).first().unwrap()).rect;
        goto(
            &mut runtime,
            body.x + 2,
            body.y + 2,
            &[right(10, PointerButtonState::Pressed)],
        );
        assert!(runtime.pointer.grab_surface().is_some(), "no grab was held");
        let held = geometry(&runtime);
        buttons_seen(&events);
        alt(&mut runtime, true);
        goto(&mut runtime, body.x + 2, body.y + 2, &[press(11)]);
        assert!(
            runtime.dragging.is_none(),
            "an alt press took a button its client was holding"
        );
        assert_eq!(
            buttons_seen(&events).len(),
            1,
            "the alt press was withheld from the client holding the button"
        );
        assert_eq!(geometry(&runtime), held);
        goto(
            &mut runtime,
            body.x + 2,
            body.y + 2,
            &[release(12), right(13, PointerButtonState::Released)],
        );

        // The same rule when the grab is made INSIDE the report: evdev keeps
        // every transition up to its SYN_REPORT, so the right press that
        // establishes it and the left press beside it arrive together. An
        // answer computed once for the report, before either was processed,
        // would take a button the client had just grabbed.
        buttons_seen(&events);
        goto(
            &mut runtime,
            body.x + 2,
            body.y + 2,
            &[right(14, PointerButtonState::Pressed), press(15)],
        );
        assert!(
            runtime.dragging.is_none(),
            "an alt press took a button grabbed beside it in one report"
        );
        assert_eq!(
            buttons_seen(&events).len(),
            2,
            "the left press was withheld from a client that had just grabbed"
        );
        assert_eq!(geometry(&runtime), held);
        goto(
            &mut runtime,
            body.x + 2,
            body.y + 2,
            &[release(16), right(17, PointerButtonState::Released)],
        );

        // And the other direction, which the same one answer gets wrong the
        // other way: the grab ENDS earlier in the report, so the left press
        // beside it is the compositor's after all.
        goto(
            &mut runtime,
            body.x + 2,
            body.y + 2,
            &[right(18, PointerButtonState::Pressed)],
        );
        assert!(runtime.pointer.grab_surface().is_some(), "no grab was held");
        buttons_seen(&events);
        goto(
            &mut runtime,
            body.x + 2,
            body.y + 2,
            &[right(19, PointerButtonState::Released), press(20)],
        );
        assert!(
            runtime.dragging.is_some(),
            "an alt press was refused for a grab that had already ended"
        );
        assert_eq!(
            buttons_seen(&events).len(),
            1,
            "the claimed press reached the client"
        );
        assert_eq!(geometry(&runtime), held, "the press alone moved a window");
        goto(&mut runtime, body.x + 2, body.y + 2, &[release(21)]);
        alt(&mut runtime, false);
        runtime.scene.layout().check_invariants().unwrap();

        // A press that could move NOTHING is left to its client. Under
        // fullscreen the one placement covers the output, so every alt click
        // anywhere in that client would be taken and none of them could ever
        // land — the whole application silently losing the modifier.
        alt(&mut runtime, true);
        runtime.command(Command::ToggleFullscreen).unwrap();
        let whole = at(&runtime, *order(&runtime).first().unwrap()).rect;
        let full = geometry(&runtime);
        buttons_seen(&events);
        goto(&mut runtime, whole.x + 2, whole.y + 2, &[press(24)]);
        assert!(
            runtime.dragging.is_none(),
            "an alt press picked up a fullscreen window"
        );
        assert_eq!(
            buttons_seen(&events).len(),
            1,
            "a fullscreen client lost its alt click"
        );
        goto(&mut runtime, whole.x + 2, whole.y + 2, &[release(25)]);
        assert_eq!(geometry(&runtime), full);
        runtime.command(Command::ToggleFullscreen).unwrap();

        // A LONE window USED to be the other case — nothing to land beside —
        // and is not one any more. The strip always names an empty desktop, so
        // the only window on a workspace can still be sent somewhere, and a
        // gesture that refused would leave its title band dragging it to the
        // bar while the same drag held by Alt never started.
        runtime.remove(*keys.get(1).unwrap()).unwrap();
        runtime.remove(*keys.get(2).unwrap()).unwrap();
        let alone = at(&runtime, *order(&runtime).first().unwrap()).rect;
        buttons_seen(&events);
        goto(&mut runtime, alone.x + 2, alone.y + 2, &[press(26)]);
        assert!(
            runtime.dragging.is_some(),
            "an alt press could not pick up the only window"
        );
        assert_eq!(
            buttons_seen(&events).len(),
            0,
            "the claimed press reached the client anyway"
        );
        goto(&mut runtime, alone.x + 2, alone.y + 2, &[release(27)]);
        alt(&mut runtime, false);
        runtime.scene.layout().check_invariants().unwrap();
        events_stop.stop();
        runtime.unsubscribe_keyboard(1);
    }

    #[test]
    fn a_failed_paint_owes_the_screen_but_never_the_clients_their_geometry() {
        // The screen is the one thing a failed paint owes: `pending_paint`
        // holds that debt and a later flush pays it. NOTHING owes the clients
        // their configures, so a settle that gave up at the paint lost them
        // outright — every client would go on drawing at the size it was last
        // told, which the compositor clips into a rectangle of the wrong
        // shape. EVERY caller is driven, not a representative one: they share
        // `settle` today and the claim is about each of them, so a site that
        // stopped routing through it would be caught here rather than by
        // whichever of them a single case happened to use.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-failed-paint-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = |client, object| SurfaceKey { client, object };
        for object in 1..=3 {
            runtime
                .commit(key(1, object), surface([1, 2, 3, 0]))
                .unwrap();
        }
        // A second client, so the `remove_client` case below leaves a survivor
        // to be owed anything at all.
        runtime.commit(key(2, 1), surface([4, 5, 6, 0])).unwrap();
        let subscription = runtime.subscribe(1).unwrap();
        let (woken, stop) = subscription.split();

        // The map changing proves the rebuild ran; only a WAKE proves anyone
        // was told to go and read it, which is the half that reaches a client.
        // The baseline is taken INSIDE the macro, after whatever set the case
        // up, so nothing that ran between two cases can satisfy it.
        macro_rules! under_failed_paint {
            ($what:expr, $op:expr) => {{
                while woken.try_recv().is_ok() {}
                let before = runtime.layout_snapshot();
                runtime.fail_next_repaint();
                let outcome: Result<(), String> = $op;
                assert!(
                    outcome.is_err(),
                    "{}: the paint was supposed to fail",
                    $what
                );
                assert!(
                    runtime.paint_pending(),
                    "{}: the screen was not owed",
                    $what
                );
                assert_ne!(
                    runtime.layout_snapshot(),
                    before,
                    "{}: a failed paint cost the clients their configures",
                    $what
                );
                assert!(
                    woken.try_recv().is_ok(),
                    "{}: the clients were never woken to read the new geometry",
                    $what
                );
                // The screen still gets there, one flush later.
                runtime.clear_repaint_failure();
                runtime.flush_paint().unwrap();
                assert!(
                    !runtime.paint_pending(),
                    "{}: the screen stayed owed",
                    $what
                );
            }};
        }
        let at = |runtime: &Runtime, client, object| {
            let placements = runtime.scene.tiled_placements(240, height);
            let index = placements
                .iter()
                .position(|placement| placement.key == key(client, object))
                .unwrap();
            *placements.get(index).unwrap()
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime.pointer_frame(1, dx, dy, buttons, PointerScroll::default())
        };
        let press = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        let release = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Released,
        };

        // A new window mapping, which is the path taken on EVERY client frame.
        // Both entry points, since they settle separately: the one clients
        // really arrive through, and the shorthand the tests above use.
        under_failed_paint!(
            "apply_commit",
            runtime.apply_commit(key(1, 4), Some(surface([7, 8, 9, 0])), Some(None), None)
        );
        under_failed_paint!("commit", runtime.commit(key(1, 5), surface([9, 9, 9, 0])));
        // A tiling command. `Move` rather than a presentation chord, which
        // changes how a container is DRAWN and so moves no tile at all.
        under_failed_paint!("command", runtime.command(Command::Move(Direction::Down)));
        // Click to focus, which republishes the activation every client reads.
        // A press on a client AREA, so it establishes a grab and takes focus
        // without the title band picking the window up — and on a window that
        // is not focused ALREADY, or `focus_key` answers false and settles
        // nothing.
        let focused = runtime.scene.focused();
        let mut elsewhere = None;
        for object in 1..=4 {
            if Some(key(1, object)) != focused {
                elsewhere = Some(at(&runtime, 1, object).rect);
                break;
            }
        }
        let elsewhere = elsewhere.unwrap();
        // Near the tile's ORIGIN, not its centre: a tile is often taller than
        // the 100x100 buffer in it, and a press off the buffer routes to no
        // surface, establishes no grab and so focuses nothing.
        under_failed_paint!(
            "focus_surface",
            goto(&mut runtime, elsewhere.x + 4, elsewhere.y + 4, &[press(2)])
        );
        // Let the button go, so the grab that press established does not ride
        // into the cases below.
        goto(&mut runtime, 0, 0, &[release(3)]).unwrap();
        // A surface unmapping, and one being destroyed outright.
        under_failed_paint!("unmap", runtime.unmap(key(1, 4)).map(|_| ()));
        under_failed_paint!("remove", runtime.remove(key(1, 3)).map(|_| ()));
        // A whole client leaving, which is the path a crash takes: the
        // survivors are owed their new size whatever the screen did.
        under_failed_paint!("remove_client", runtime.remove_client(1));

        stop.stop();
        runtime.unsubscribe(1);
    }

    #[test]
    fn a_failed_paint_leaves_a_drag_able_to_finish() {
        // The drag's own three settles: the motion that puts a block up, the
        // release that lands it, and the Alt release that takes it down again.
        // Only the middle one owes the clients anything — a block is drawn over
        // the arrangement rather than replacing it — so what a failed paint
        // must not cost is that round of configures, or the drag's own state,
        // which is what the next paint would draw from.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-failed-drag-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let keys: Vec<SurfaceKey> = (1..=3)
            .map(|object| SurfaceKey { client: 1, object })
            .collect();
        runtime
            .commit(*keys.first().unwrap(), surface([1, 2, 3, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(1).unwrap(), surface([4, 5, 6, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(2).unwrap(), surface([7, 8, 9, 0]))
            .unwrap();
        runtime
            .drop_below(*keys.get(2).unwrap(), *keys.get(1).unwrap())
            .unwrap();
        let at = |runtime: &Runtime, object: u32| {
            let placements = runtime.scene.tiled_placements(240, height);
            let index = placements
                .iter()
                .position(|placement| placement.key.object == object)
                .unwrap();
            *placements.get(index).unwrap()
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime.pointer_frame(1, dx, dy, buttons, PointerScroll::default())
        };
        let press = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        let release = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Released,
        };
        let alt = |runtime: &mut Runtime, down: bool| {
            runtime.modifiers(ModifierState {
                depressed: if down { TEST_MOD_ALT } else { 0 },
                ..ModifierState::default()
            })
        };
        // The GEOMETRY alone: picking a window up focuses it, so the activation
        // flag legitimately differs across a gesture.
        let published = |runtime: &Runtime| {
            runtime
                .layout_snapshot()
                .values()
                .map(|view| (view.key, view.rect))
                .collect::<Vec<_>>()
        };

        // The MOTION's settle: pick 1 up by its band and move onto 3 in a frame
        // of its own, so the block goes up with no release to land it. The
        // clients are told nothing here whether the paint works or not; what a
        // failed one must not cost is the block itself, which is recorded
        // before the settle and is what the next paint draws.
        let handle = at(&runtime, 1).band;
        goto(&mut runtime, handle.x + 2, handle.y + 2, &[press(2)]).unwrap();
        let settled = published(&runtime);
        let target = at(&runtime, 3).rect;
        let aimed = (target.x + target.width / 2, target.y + target.height - 3);
        runtime.fail_next_repaint();
        assert!(
            goto(&mut runtime, aimed.0, aimed.1, &[]).is_err(),
            "the paint was supposed to fail"
        );
        assert_eq!(published(&runtime), settled, "aiming published a layout");
        assert!(
            runtime.scene.hint_is_live(),
            "a failed paint cost the drag its block"
        );
        runtime.clear_repaint_failure();
        runtime.flush_paint().unwrap();

        // The RELEASE's settle, which is the one that owes configures: the
        // drop lands whatever the screen did, or the clients are left sized
        // for an arrangement the layout no longer has.
        runtime.fail_next_repaint();
        assert!(
            goto(&mut runtime, aimed.0, aimed.1, &[release(3)]).is_err(),
            "the paint was supposed to fail"
        );
        assert_ne!(
            published(&runtime),
            settled,
            "a failed paint cost the drop its own configures"
        );
        assert!(!runtime.scene.clear_hint(), "the block was stranded");
        runtime.clear_repaint_failure();
        runtime.flush_paint().unwrap();

        // And `cancel_drag`, which is the Alt gesture's revert: the block comes
        // down and the clients, never having been told about it, are owed
        // nothing by its going.
        alt(&mut runtime, true).unwrap();
        let before = published(&runtime);
        let body = at(&runtime, 2).rect;
        goto(
            &mut runtime,
            body.x + body.width / 2,
            body.y + body.height / 2,
            &[press(4)],
        )
        .unwrap();
        let away = at(&runtime, 1).rect;
        goto(&mut runtime, away.x + 2, away.y + away.height - 2, &[]).unwrap();
        assert!(
            runtime.scene.hint_is_live(),
            "the Alt drag promised nothing"
        );
        runtime.fail_next_repaint();
        assert!(alt(&mut runtime, false).is_err(), "the paint was to fail");
        assert!(
            !runtime.scene.hint_is_live(),
            "a failed paint stranded the block a cancelled drag left"
        );
        assert_eq!(
            published(&runtime),
            before,
            "a cancelled drag reconfigured the clients"
        );
        runtime.clear_repaint_failure();
        runtime.flush_paint().unwrap();
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn a_failed_paint_does_not_strand_a_drop_that_was_already_drawn() {
        // The release takes the drag before it settles, so a settle that gave
        // up on a failed paint left the block standing with nothing able to
        // commit or clear it — a rectangle on screen promising a landing, and
        // no drag left to make it.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-failed-drop-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let keys: Vec<SurfaceKey> = (1..=3)
            .map(|object| SurfaceKey { client: 1, object })
            .collect();
        runtime
            .commit(*keys.first().unwrap(), surface([1, 2, 3, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(1).unwrap(), surface([4, 5, 6, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(2).unwrap(), surface([7, 8, 9, 0]))
            .unwrap();
        runtime
            .drop_below(*keys.get(2).unwrap(), *keys.get(1).unwrap())
            .unwrap();
        let order = |runtime: &Runtime| {
            runtime
                .scene
                .tiled_placements(240, height)
                .iter()
                .map(|placement| placement.key.object)
                .collect::<Vec<_>>()
        };
        let at = |runtime: &Runtime, object: u32| {
            let placements = runtime.scene.tiled_placements(240, height);
            let index = placements
                .iter()
                .position(|placement| placement.key.object == object)
                .unwrap();
            *placements.get(index).unwrap()
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime.pointer_frame(1, dx, dy, buttons, PointerScroll::default())
        };
        assert_eq!(order(&runtime), [1, 2, 3]);

        // Pick 1 up and release it over 3 with the motion in the SAME frame,
        // which is what makes the release re-aim before it lands and settles.
        let handle = at(&runtime, 1).band;
        goto(
            &mut runtime,
            handle.x + 2,
            handle.y + 2,
            &[PointerButtonInput {
                time: 2,
                button: 272,
                state: PointerButtonState::Pressed,
            }],
        )
        .unwrap();
        let target = at(&runtime, 3).rect;
        runtime.fail_next_repaint();
        let dropped = goto(
            &mut runtime,
            target.x + 2,
            target.y + target.height - 2,
            &[PointerButtonInput {
                time: 3,
                button: 272,
                state: PointerButtonState::Released,
            }],
        );
        assert!(dropped.is_err(), "the paint was supposed to fail");

        // The release APPLIES the block rather than leaving one up: nothing
        // is left to clear, and the arrangement is where the block was.
        assert!(
            !runtime.scene.clear_hint(),
            "the drop was stranded as a block"
        );
        assert_eq!(order(&runtime), [2, 3, 1], "the drop was lost");
        assert!(runtime.dragging.is_none());
        runtime.scene.layout().check_invariants().unwrap();
        runtime.clear_repaint_failure();
        runtime.flush_paint().unwrap();
    }

    #[test]
    fn an_overlay_takes_down_the_block_a_drag_was_promising() {
        // An overlay going up ends the drag underneath it, and the block has
        // to go with it: the drag is what commits or clears one, so a block
        // left standing would be drawn over the overlay by the next paint,
        // promising a landing nothing can ever make. The overlay's own
        // rollback restores the overlay and nothing else, so this is taken
        // BEFORE the paint that can fail rather than after it.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-overlay-cancel-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let height = 600;
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, height, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let keys: Vec<SurfaceKey> = (1..=3)
            .map(|object| SurfaceKey { client: 1, object })
            .collect();
        runtime
            .commit(*keys.first().unwrap(), surface([1, 2, 3, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(1).unwrap(), surface([4, 5, 6, 0]))
            .unwrap();
        runtime
            .commit(*keys.get(2).unwrap(), surface([7, 8, 9, 0]))
            .unwrap();
        runtime
            .drop_below(*keys.get(2).unwrap(), *keys.get(1).unwrap())
            .unwrap();
        let at = |runtime: &Runtime, object: u32| {
            let placements = runtime.scene.tiled_placements(240, height);
            let index = placements
                .iter()
                .position(|placement| placement.key.object == object)
                .unwrap();
            *placements.get(index).unwrap()
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, buttons, PointerScroll::default())
                .unwrap()
        };
        // The GEOMETRY the clients were configured for, which is what a
        // configure carries. Not the whole view: picking a window up focuses
        // it, so the activation flag legitimately differs across the gesture.
        let published = |runtime: &Runtime| {
            runtime
                .layout_snapshot()
                .values()
                .map(|view| (view.key, view.rect))
                .collect::<Vec<_>>()
        };

        // Both overlays are the same call site twice over, so both are driven.
        for overlay in 0..2 {
            let settled = published(&runtime);
            let handle = at(&runtime, 1).band;
            goto(
                &mut runtime,
                handle.x + 2,
                handle.y + 2,
                &[PointerButtonInput {
                    time: 2,
                    button: 272,
                    state: PointerButtonState::Pressed,
                }],
            );
            let target = at(&runtime, 3).rect;
            goto(&mut runtime, target.x + 2, target.y + 2, &[]);
            assert!(runtime.scene.hint_is_live(), "the drag promised nothing");

            // The overlay goes up, drops the drag — and its paint fails.
            runtime.fail_next_repaint();
            if overlay == 0 {
                assert!(runtime.help(HelpAction::Toggle).is_err());
            } else {
                assert!(runtime.launcher(LauncherAction::Open).is_err());
            }
            assert!(
                !runtime.scene.hint_is_live(),
                "a failed overlay paint stranded the block"
            );
            assert!(runtime.dragging.is_none(), "the drag outlived the overlay");
            assert_eq!(
                published(&runtime),
                settled,
                "a drag the overlay cancelled reconfigured the clients"
            );
            runtime.clear_repaint_failure();
            runtime.flush_paint().unwrap();

            // Let the button go and put the screen back for the next round.
            goto(
                &mut runtime,
                target.x + 2,
                target.y + 2,
                &[PointerButtonInput {
                    time: 3,
                    button: 272,
                    state: PointerButtonState::Released,
                }],
            );
            assert_eq!(published(&runtime), settled);
            runtime.scene.layout().check_invariants().unwrap();
        }
    }

    #[test]
    fn a_press_focuses_the_surface_under_the_pointer() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-click-focus-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        // Mapping focuses the newest, so the click has somewhere to move to.
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        let layout = runtime.layout_snapshot();
        let rect = layout.get(&first).unwrap().rect;

        // Fresh per frame: an input's `time` rides through to the client, so
        // reusing one in a later frame would send a stale timestamp.
        let press = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        let release = |time| PointerButtonInput {
            time,
            button: 272,
            state: PointerButtonState::Released,
        };
        // Focus follows the pointer, so the move alone carries it.
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));

        // A press still focuses where it lands with the pointer STILL, which
        // is the state a keyboard move leaves behind: focus carried off the
        // window under the pointer, and no motion coming to bring it back.
        runtime.command(Command::Focus(Direction::Right)).unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        runtime
            .pointer_frame(2, 0, 0, &[press(2)], PointerScroll::default())
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));

        // A second press on the same tile changes nothing, and a press made
        // while a grab is HELD does not follow the pointer off the tile.
        runtime
            .pointer_frame(3, 0, 0, &[release(3)], PointerScroll::default())
            .unwrap();
        runtime
            .pointer_frame(4, 0, 0, &[press(4)], PointerScroll::default())
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
        let dx = i32::try_from(layout.get(&second).unwrap().rect.x)
            .unwrap()
            .saturating_sub(i32::try_from(rect.x.saturating_add(2)).unwrap())
            .saturating_add(2);
        runtime
            .pointer_frame(5, dx, 0, &[], PointerScroll::default())
            .unwrap();
        let second_press = PointerButtonInput {
            time: 6,
            button: 273,
            state: PointerButtonState::Pressed,
        };
        runtime
            .pointer_frame(6, 0, 0, &[second_press], PointerScroll::default())
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));

        // Grab over: now the pointer is on the other tile and a press takes.
        runtime
            .pointer_frame(7, 0, 0, &[release(7)], PointerScroll::default())
            .unwrap();
        runtime
            .pointer_frame(
                8,
                0,
                0,
                &[PointerButtonInput {
                    time: 8,
                    button: 273,
                    state: PointerButtonState::Released,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        runtime
            .pointer_frame(9, 0, 0, &[press(9)], PointerScroll::default())
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));

        // A HELD grab must not keep re-asserting its focus, or the keyboard
        // could never move it while a button is down: `Super+Left` here would
        // be undone by the next twitch of the mouse. That covers both halves
        // of the policy — the press established nothing, and the motion is
        // the client's while it holds the pointer.
        runtime.command(Command::Focus(Direction::Left)).unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
        runtime
            .pointer_frame(10, 1, 0, &[], PointerScroll::default())
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
    }

    #[test]
    fn focus_follows_the_pointer_between_tiles() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-hover-focus-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));

        let goto = |runtime: &mut Runtime, x: usize, y: usize| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, &[], PointerScroll::default())
                .unwrap();
        };
        let tile = |runtime: &Runtime, key: SurfaceKey| {
            let placements = runtime.scene.tiled_placements(240, 120);
            let at = placements
                .iter()
                .position(|placement| placement.key == key)
                .unwrap();
            *placements.get(at).unwrap()
        };

        let one = tile(&runtime, first);
        let two = tile(&runtime, second);
        goto(&mut runtime, one.rect.x + 2, one.rect.y + 2);
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));

        // A BAND is as much the window as its client pixels are — it is the
        // handle a drag picks the window up by — so hovering one focuses.
        goto(&mut runtime, two.band.x + 2, two.band.y + 2);
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));

        // Anywhere belonging to NO window keeps the focus that was there
        // rather than clearing it: the status bar above a tile, and the gap
        // BETWEEN the two, which is the one an operator crosses on the way
        // from one to the other. Both points are over `first`'s side of the
        // screen while focus is on `second`, so a rule that let either answer
        // would move focus and be caught.
        goto(&mut runtime, one.rect.x + 2, 2);
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        let gap = one.rect.x + one.rect.width + crate::scene::GAP / 2;
        assert!(gap < two.rect.x, "{gap} is not between the two tiles");
        goto(&mut runtime, gap, one.rect.y + 2);
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));

        goto(&mut runtime, one.rect.x + 2, one.rect.y + 2);
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
    }

    /// A menu holding the seat's grab has the keyboard, and hands it back to
    /// the window underneath when it goes. Asserted through the EVENTS the
    /// client is sent rather than the snapshot alone: a focus the compositor
    /// believes in and never tells anyone about types into nothing.
    /// A press with none of the menu under it closes it — and when the press
    /// lands on the grab OWNER's own window it is still delivered, which the
    /// protocol requires in as many words: "during a popup grab, the client
    /// owning the grab will receive pointer and touch events for all their
    /// surfaces as normal (similar to an `owner-events` grab in X11
    /// parlance)". Review caught td swallowing it.
    ///
    /// The keyboard comes back on THIS call rather than when the client gets
    /// round to destroying the popup, which is what makes the gesture feel
    /// like one act.
    #[test]
    fn a_press_on_the_grab_owners_own_window_closes_the_menu_and_is_delivered() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-menu-press-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        // BOTH halves active. `subscribe_keyboard` leaves the pointer one off,
        // and with it off no frame is published at all — which would make the
        // "the press reached nobody" assertion below true of every press, and
        // it was, until a mutation that delivered the press stayed green.
        let subscription = runtime
            .subscribe_input_with_activity(
                1,
                Arc::new(AtomicBool::new(true)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        let window = SurfaceKey {
            client: 1,
            object: 10,
        };
        let menu = SurfaceKey {
            client: 1,
            object: 20,
        };
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&window).unwrap().rect;
        let _registrations = lend_popups(&mut runtime, 1, &[menu.object]);

        // A SMALL menu, so the tile it hangs off has somewhere outside it to
        // press: the shared fixture's is the size of the window.
        runtime.grab_popup(menu).unwrap();
        runtime
            .commit_popup(
                menu,
                Some(
                    Surface::from_shm_pixels(10, 10, [7u8, 8, 9, 0].repeat(100), SHM_XRGB8888)
                        .unwrap(),
                ),
                PopupPlacement {
                    parent: window,
                    x: 5,
                    y: 7,
                    width: 10,
                    height: 10,
                },
                None,
                None,
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(menu));

        // Onto the tile and clear of the menu, with no button: the motion is
        // what the press below must not be confused with. Across the middle
        // of the 100-pixel buffer rather than of the tile, which is wider.
        let half = |value: usize| i32::try_from(value / 2).unwrap_or(0);
        let (at_x, at_y) = (
            i32::try_from(rect.x).unwrap() + half(rect.width.min(100)),
            i32::try_from(rect.y).unwrap() + half(rect.height),
        );
        runtime
            .pointer_frame(10, at_x, at_y, &[], PointerScroll::default())
            .unwrap();
        while events.try_recv().is_ok() {}
        assert_eq!(
            runtime.keyboard_snapshot().focus,
            Some(menu),
            "motion alone closed the menu"
        );
        assert!(
            runtime.popup_placement(menu).is_some(),
            "motion unmapped it"
        );

        // The press. Nothing moves, so every delivery below is the press's.
        runtime
            .pointer_frame(11, 0, 0, &[press(11)], PointerScroll::default())
            .unwrap();
        assert!(
            runtime.popup_placement(menu).is_none(),
            "the menu is still on screen"
        );
        assert_eq!(runtime.keyboard_snapshot().focus, Some(window));

        let mut told = Vec::new();
        let mut buttons = 0usize;
        while let Ok(delivery) = events.try_recv() {
            match delivery {
                KeyboardDelivery::PopupDone { surface, .. } => told.push(surface),
                KeyboardDelivery::Pointer(frame) => {
                    buttons += frame
                        .events
                        .iter()
                        .filter(|event| matches!(event, PointerEvent::Button { .. }))
                        .count();
                }
                _ => {}
            }
        }
        assert_eq!(told, vec![menu.object], "the client was not told, or twice");
        assert!(
            buttons > 0,
            "the owner was denied the press its own surfaces are owed"
        );

        stop.stop();
        runtime.unsubscribe_keyboard(1);
    }

    /// A chain is told DEEPEST FIRST, which is the order the protocol makes a
    /// client destroy nested popups in — telling a parent first hands a client
    /// an order td's own `not_the_topmost_popup` would then refuse.
    ///
    /// Mapped CHILD FIRST on purpose. td does not force a client to map a
    /// parent before the popup hanging off it, and the scene's order is
    /// assigned at first map, so the chain can arrive parent-first. That is
    /// the only arrangement where the cascade's own reversal does any work,
    /// and it is also the one that names a popup twice — once from its
    /// parent's cascade and once on its own turn — which the seen-set drops.
    #[test]
    fn a_chain_is_told_deepest_first_however_it_was_mapped() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-menu-chain-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime
            .subscribe_input_with_activity(
                1,
                Arc::new(AtomicBool::new(true)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        let window = SurfaceKey {
            client: 1,
            object: 10,
        };
        let menu = SurfaceKey {
            client: 1,
            object: 20,
        };
        let submenu = SurfaceKey {
            client: 1,
            object: 21,
        };
        let stranger = SurfaceKey {
            client: 2,
            object: 30,
        };
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        let small =
            || Surface::from_shm_pixels(10, 10, [7u8, 8, 9, 0].repeat(100), SHM_XRGB8888).unwrap();
        let at = |parent, x, y| PopupPlacement {
            parent,
            x,
            y,
            width: 10,
            height: 10,
        };
        let _registrations = lend_popups(&mut runtime, 1, &[menu.object, submenu.object]);
        runtime.grab_popup(menu).unwrap();
        runtime.grab_popup(submenu).unwrap();
        // The CHILD's placement is committed first, so the scene orders it
        // below the menu it hangs off.
        runtime
            .commit_popup(submenu, Some(small()), at(menu, 10, 0), None, None)
            .unwrap();
        runtime
            .commit_popup(menu, Some(small()), at(window, 5, 7), None, None)
            .unwrap();

        // A stranger's window, so the press is swallowed rather than owned,
        // and the pointer parked over it well clear of either menu.
        runtime.commit(stranger, surface([4, 5, 6, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&stranger).unwrap().rect;
        let half = |value: usize| i32::try_from(value / 2).unwrap_or(0);
        runtime
            .pointer_frame(
                10,
                i32::try_from(rect.x).unwrap() + half(rect.width),
                i32::try_from(rect.y).unwrap() + half(rect.height),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        while events.try_recv().is_ok() {}

        runtime
            .pointer_frame(11, 0, 0, &[press(11)], PointerScroll::default())
            .unwrap();

        let mut told = Vec::new();
        while let Ok(delivery) = events.try_recv() {
            if let KeyboardDelivery::PopupDone { surface, .. } = delivery {
                told.push(surface);
            }
        }
        assert_eq!(
            told,
            vec![submenu.object, menu.object],
            "the chain was told in the wrong order, or a menu was told twice"
        );

        stop.stop();
        runtime.unsubscribe_keyboard(1);
    }

    /// The commit ALREADY IN FLIGHT when the press landed does not paint the
    /// menu back. A client reads its configure gate at the top of the shell's
    /// commit and reaches the runtime whole buffer copies later, so an
    /// ordinary repaint — the one a toolkit does on the motion just before the
    /// click — can arrive after the dismissal has taken the menu down. Review
    /// found td's guarantee resting on that gate, which is read too early to
    /// give it.
    ///
    /// Driven through the runtime's own door rather than the shell's, because
    /// the shell's gate would answer first and hide the question. This is the
    /// backstop under it: whatever refused the commit upstairs, a menu td has
    /// recorded as over is not placed again.
    #[test]
    fn a_commit_already_in_flight_does_not_paint_a_dismissed_menu_back() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-menu-inflight-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let window = SurfaceKey {
            client: 1,
            object: 10,
        };
        let menu = SurfaceKey {
            client: 1,
            object: 20,
        };
        let stranger = SurfaceKey {
            client: 2,
            object: 30,
        };
        let registrations = lend_popups(&mut runtime, 1, &[menu.object]);
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        runtime.grab_popup(menu).unwrap();
        let placement = PopupPlacement {
            parent: window,
            x: 5,
            y: 7,
            width: 10,
            height: 10,
        };
        let paint =
            || Surface::from_shm_pixels(10, 10, [7u8, 8, 9, 0].repeat(100), SHM_XRGB8888).unwrap();
        runtime
            .commit_popup(menu, Some(paint()), placement, None, None)
            .unwrap();
        assert!(
            runtime.popup_placement(menu).is_some(),
            "the menu never went up, so this proves nothing"
        );

        runtime.commit(stranger, surface([4, 5, 6, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&stranger).unwrap().rect;
        let half = |value: usize| i32::try_from(value / 2).unwrap_or(0);
        runtime
            .pointer_frame(
                10,
                i32::try_from(rect.x).unwrap() + half(rect.width),
                i32::try_from(rect.y).unwrap() + half(rect.height),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        runtime
            .pointer_frame(11, 0, 0, &[press(11)], PointerScroll::default())
            .unwrap();
        assert!(runtime.popup_placement(menu).is_none());

        // The buffer the client sent before it heard, landing after — and
        // carrying the crop that says which of its pixels are MENU and which
        // are shadow. The shell takes that geometry to get here, so a refusal
        // that dropped it would leave the client's next mapping uncropped:
        // shadow drawn as menu, or the menu clipped at the far edge.
        let geometry = WindowGeometry {
            x: 1,
            y: 1,
            width: 8,
            height: 8,
        };
        runtime
            .commit_popup(menu, Some(paint()), placement, None, Some(geometry))
            .expect("a commit that lost the race is not the client's error");
        assert!(
            runtime.popup_placement(menu).is_none(),
            "the menu came back, and nothing can take it down again"
        );
        assert_eq!(
            runtime.window_geometry(menu),
            Some(geometry),
            "the refusal swallowed the crop the client had already spent"
        );

        // Still recorded as over, so the answer does not depend on the paint
        // having been the thing that cleared it.
        assert!(
            registrations
                .lock()
                .unwrap()
                .get(&menu.object)
                .is_some_and(|entry| entry.dismissed),
            "the refused commit un-recorded the dismissal"
        );
    }

    /// A client that stopped READING must not cost the session an input
    /// device. `popup_done` is queued on the same bounded seat queue as every
    /// other delivery, and review found td reporting a full one as an error
    /// out of the press — which travels up through the device read loop and
    /// ends the thread that reads that device, for everyone, because one
    /// client opened a menu and went quiet.
    ///
    /// So the press SUCCEEDS over a full queue and the menu still goes down.
    /// The event is dropped, which is the same answer every other delivery on
    /// this queue gets: a client not reading has already lost its events.
    #[test]
    fn a_full_client_queue_costs_the_menu_its_event_and_nothing_else() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-menu-overflow-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let window = SurfaceKey {
            client: 1,
            object: 10,
        };
        let menu = SurfaceKey {
            client: 1,
            object: 20,
        };
        let stranger = SurfaceKey {
            client: 2,
            object: 30,
        };
        let registrations = lend_popups(&mut runtime, 1, &[menu.object]);
        // HELD, never drained: dropping the receiver would close the queue,
        // and a closed queue takes a different road than a full one.
        let subscription = runtime
            .subscribe_input_with_activity(
                1,
                Arc::new(AtomicBool::new(true)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        runtime.grab_popup(menu).unwrap();
        runtime
            .commit_popup(
                menu,
                Some(
                    Surface::from_shm_pixels(10, 10, [7u8, 8, 9, 0].repeat(100), SHM_XRGB8888)
                        .unwrap(),
                ),
                PopupPlacement {
                    parent: window,
                    x: 5,
                    y: 7,
                    width: 10,
                    height: 10,
                },
                None,
                None,
            )
            .unwrap();
        for time in 0..=MAX_PENDING_KEYBOARD_DELIVERIES {
            runtime
                .key(KeyInput {
                    time: u32::try_from(time).unwrap(),
                    key: 30,
                    state: if time % 2 == 0 {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    },
                })
                .unwrap();
        }
        // The test's own premise, asserted rather than assumed: without this
        // the press below could pass over a queue with room in it and say
        // nothing about overflow at all.
        assert!(
            runtime.queue_keyboard_delete(1, 7).is_err(),
            "the queue has room, so this test would prove nothing"
        );

        runtime.commit(stranger, surface([4, 5, 6, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&stranger).unwrap().rect;
        let half = |value: usize| i32::try_from(value / 2).unwrap_or(0);
        runtime
            .pointer_frame(
                10,
                i32::try_from(rect.x).unwrap() + half(rect.width),
                i32::try_from(rect.y).unwrap() + half(rect.height),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        runtime
            .pointer_frame(11, 0, 0, &[press(11)], PointerScroll::default())
            .expect("a client that stopped reading failed the press");

        assert!(
            runtime.popup_placement(menu).is_none(),
            "the menu survived a press it should not have"
        );
        assert!(
            registrations
                .lock()
                .unwrap()
                .get(&menu.object)
                .is_some_and(|entry| entry.dismissed),
            "the menu went down without being recorded"
        );
        drop(subscription);
    }

    /// The record and the PIXELS move together, and this is the test that says
    /// so. A menu comes back by being committed again, so a dismissal that took
    /// the pixels down here and left the record to another thread would leave a
    /// gap: the client's own commit lands in it, paints the menu back, and
    /// nothing takes it down a second time. Review found td doing exactly that.
    ///
    /// Asserted the moment the press RETURNS, before a single delivery is read,
    /// because that is the whole claim — not that the record is eventually
    /// made, but that no other thread can act between the two halves.
    #[test]
    fn a_dismissed_menu_is_recorded_before_the_press_returns() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-menu-record-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let window = SurfaceKey {
            client: 1,
            object: 10,
        };
        let menu = SurfaceKey {
            client: 1,
            object: 20,
        };
        let stranger = SurfaceKey {
            client: 2,
            object: 30,
        };
        let registrations = lend_popups(&mut runtime, 1, &[menu.object]);
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        runtime.grab_popup(menu).unwrap();
        runtime
            .commit_popup(
                menu,
                Some(
                    Surface::from_shm_pixels(10, 10, [7u8, 8, 9, 0].repeat(100), SHM_XRGB8888)
                        .unwrap(),
                ),
                PopupPlacement {
                    parent: window,
                    x: 5,
                    y: 7,
                    width: 10,
                    height: 10,
                },
                None,
                None,
            )
            .unwrap();

        // A configured tracker, which is what a mapped menu has and what the
        // reset has to undo: while it says configured, a commit paints back.
        let tracker = registrations
            .lock()
            .unwrap()
            .get(&menu.object)
            .map(|entry| Arc::clone(&entry.tracker))
            .unwrap();
        tracker.lock().unwrap().initial(1).unwrap();
        assert!(tracker.lock().unwrap().initial_sent());

        runtime.commit(stranger, surface([4, 5, 6, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&stranger).unwrap().rect;
        let half = |value: usize| i32::try_from(value / 2).unwrap_or(0);
        runtime
            .pointer_frame(
                10,
                i32::try_from(rect.x).unwrap() + half(rect.width),
                i32::try_from(rect.y).unwrap() + half(rect.height),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        runtime
            .pointer_frame(11, 0, 0, &[press(11)], PointerScroll::default())
            .unwrap();

        assert!(
            runtime.popup_placement(menu).is_none(),
            "the pixels are still on screen"
        );
        assert!(
            registrations
                .lock()
                .unwrap()
                .get(&menu.object)
                .is_some_and(|entry| entry.dismissed),
            "the pixels went and the record did not, which is the gap itself"
        );
        assert!(
            !tracker.lock().unwrap().initial_sent(),
            "the tracker still says configured, so a commit paints the menu back"
        );
    }

    /// SOMEBODY ELSE's press is td's to take. The owner-events rule is about
    /// the client that holds the grab; a press on another client's window
    /// closes the menu and reaches nobody, because closing a menu must not
    /// also click what the menu was covering.
    #[test]
    fn a_press_on_another_clients_window_closes_the_menu_and_is_swallowed() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-menu-press-other-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let owner = runtime
            .subscribe_input_with_activity(
                1,
                Arc::new(AtomicBool::new(true)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (owner_events, owner_stop) = owner.split();
        let other = runtime
            .subscribe_input_with_activity(
                2,
                Arc::new(AtomicBool::new(true)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (other_events, other_stop) = other.split();
        let window = SurfaceKey {
            client: 1,
            object: 10,
        };
        let menu = SurfaceKey {
            client: 1,
            object: 20,
        };
        let stranger = SurfaceKey {
            client: 2,
            object: 30,
        };
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        runtime.grab_popup(menu).unwrap();
        runtime
            .commit_popup(
                menu,
                Some(
                    Surface::from_shm_pixels(10, 10, [7u8, 8, 9, 0].repeat(100), SHM_XRGB8888)
                        .unwrap(),
                ),
                PopupPlacement {
                    parent: window,
                    x: 5,
                    y: 7,
                    width: 10,
                    height: 10,
                },
                None,
                None,
            )
            .unwrap();
        runtime.commit(stranger, surface([4, 5, 6, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&stranger).unwrap().rect;

        let half = |value: usize| i32::try_from(value / 2).unwrap_or(0);
        let (at_x, at_y) = (
            i32::try_from(rect.x).unwrap() + half(rect.width),
            i32::try_from(rect.y).unwrap() + half(rect.height),
        );
        runtime
            .pointer_frame(10, at_x, at_y, &[], PointerScroll::default())
            .unwrap();
        while owner_events.try_recv().is_ok() {}
        while other_events.try_recv().is_ok() {}

        runtime
            .pointer_frame(11, 0, 0, &[press(11)], PointerScroll::default())
            .unwrap();
        assert!(
            runtime.popup_placement(menu).is_none(),
            "a stranger's press left the menu up"
        );

        let mut buttons = 0usize;
        while let Ok(delivery) = other_events.try_recv() {
            if let KeyboardDelivery::Pointer(frame) = delivery {
                buttons += frame
                    .events
                    .iter()
                    .filter(|event| matches!(event, PointerEvent::Button { .. }))
                    .count();
            }
        }
        assert_eq!(
            buttons, 0,
            "the press that closed the menu was clicked through as well"
        );

        owner_stop.stop();
        other_stop.stop();
        runtime.unsubscribe_keyboard(1);
        runtime.unsubscribe_keyboard(2);
    }

    #[test]
    fn a_grabbing_menu_takes_the_keyboard_and_gives_it_back() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-menu-keyboard-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe_keyboard(1).unwrap();
        let (events, stop) = subscription.split();
        let window = SurfaceKey {
            client: 1,
            object: 10,
        };
        let menu = SurfaceKey {
            client: 1,
            object: 20,
        };
        runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        assert!(matches!(
            taken_event(&events),
            KeyboardEvent::Enter { surface, .. } if surface == window
        ));
        taken_event(&events);

        // The grab arrives before the first buffer, which is the only order
        // the shell allows, so it moves nothing on its own.
        runtime.grab_popup(menu).unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(window));
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));

        runtime
            .commit_popup(
                menu,
                Some(surface([7, 8, 9, 0])),
                PopupPlacement {
                    parent: window,
                    x: 5,
                    y: 7,
                    width: 100,
                    height: 100,
                },
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            taken_event(&events),
            KeyboardEvent::Leave { surface: window }
        );
        assert!(matches!(
            taken_event(&events),
            KeyboardEvent::Enter { surface, .. } if surface == menu
        ));
        taken_event(&events);

        // And the keys go there, which is the whole point of the focus.
        runtime
            .key(KeyInput {
                time: 5,
                key: 30,
                state: KeyState::Pressed,
            })
            .unwrap();
        assert!(matches!(
            taken_event(&events),
            KeyboardEvent::Key { surface, .. } if surface == menu
        ));

        // The window under it kept the LAYOUT's focus throughout, which is
        // what the menu going hands back with nothing to restore.
        assert_eq!(runtime.scene.focused(), Some(window));
        runtime.unmap_popup(menu).unwrap();
        assert_eq!(taken_event(&events), KeyboardEvent::Leave { surface: menu });
        assert!(matches!(
            taken_event(&events),
            KeyboardEvent::Enter { surface, ref keys } if surface == window && keys == &[30]
        ));
        taken_event(&events);
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));

        // This layer does not enforce the shell's ordering, and its own
        // contract is that recording a grab ANSWERS focus rather than leaving
        // it to whatever settles next. The shell makes that a no-op in
        // practice, since a grab arrives before the first buffer, so it is
        // asserted here on this layer's terms: a second menu mapped WITHOUT a
        // grab leaves the keyboard where it is, and takes it the moment one
        // is recorded.
        let second = SurfaceKey {
            client: 1,
            object: 21,
        };
        runtime
            .commit_popup(
                second,
                Some(surface([2, 4, 6, 0])),
                PopupPlacement {
                    parent: window,
                    x: 5,
                    y: 7,
                    width: 100,
                    height: 100,
                },
                None,
                None,
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(window));
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
        runtime.grab_popup(second).unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        assert_eq!(
            taken_event(&events),
            KeyboardEvent::Leave { surface: window }
        );
        assert!(matches!(
            taken_event(&events),
            KeyboardEvent::Enter { surface, .. } if surface == second
        ));
        taken_event(&events);

        // Giving the grab up answers focus on its own, which is this layer's
        // contract as much as taking one is. Its only caller unmaps in the
        // same breath and would settle anyway, so it is asserted here where
        // nothing else can be doing the work: the menu stays mapped and only
        // the record goes.
        runtime.release_grab(second).unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(window));
        assert!(runtime.popup_placement(second).is_some(), "the menu went");
        assert_eq!(
            taken_event(&events),
            KeyboardEvent::Leave { surface: second }
        );
        assert!(matches!(
            taken_event(&events),
            KeyboardEvent::Enter { surface, .. } if surface == window
        ));
        taken_event(&events);

        stop.stop();
        runtime.unsubscribe_keyboard(1);
    }

    /// A menu holding the seat suspends focus-follows-mouse. The keyboard
    /// could not move anyway — the grab overrides it — so what this protects
    /// is what the menu closing falls BACK to: the pointer crossing a
    /// neighbouring tile on its way to a menu item must not leave that tile
    /// focused, and its band must not light up saying so while the menu is
    /// still up.
    #[test]
    fn a_menu_holding_the_seat_suspends_focus_follows_mouse() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-menu-hover-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        let menu = SurfaceKey {
            client: 2,
            object: 21,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        let goto = |runtime: &mut Runtime, x: usize, y: usize| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            runtime
                .pointer_frame(
                    1,
                    i32::try_from(x).unwrap() - at_x,
                    i32::try_from(y).unwrap() - at_y,
                    &[],
                    PointerScroll::default(),
                )
                .unwrap();
        };
        let tile = |runtime: &Runtime, key: SurfaceKey| {
            let placements = runtime.scene.tiled_placements(240, 120);
            let at = placements
                .iter()
                .position(|placement| placement.key == key)
                .unwrap();
            placements.get(at).unwrap().rect
        };
        let one = tile(&runtime, first);

        // Hover moves focus before the grab, which is what makes the same
        // motion afterwards a measurement of the suspension rather than of
        // the pointer never having been there.
        goto(&mut runtime, one.x + 2, one.y + 2);
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
        assert_eq!(runtime.scene.focused(), Some(first));

        let two = tile(&runtime, second);
        goto(&mut runtime, two.x + 2, two.y + 2);
        assert_eq!(runtime.scene.focused(), Some(second));
        runtime.grab_popup(menu).unwrap();
        runtime
            .commit_popup(
                menu,
                Some(surface([7, 8, 9, 0])),
                PopupPlacement {
                    parent: second,
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                None,
                None,
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(menu));

        // Over the OTHER window now, and the tile it left keeps the focus it
        // will be given back.
        goto(&mut runtime, one.x + 2, one.y + 2);
        assert_eq!(runtime.keyboard_snapshot().focus, Some(menu));
        assert_eq!(runtime.scene.focused(), Some(second));

        runtime.unmap_popup(menu).unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        // And the suspension is over with it: the same motion moves focus
        // again, so this withheld hover for the grab's duration rather than
        // for good.
        goto(&mut runtime, one.x + 4, one.y + 4);
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
    }

    #[test]
    fn a_grab_released_with_its_own_motion_does_not_hand_focus_over() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-hover-focus-ungrab-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        let layout = runtime.layout_snapshot();
        let one = layout.get(&first).unwrap().rect;
        let two = layout.get(&second).unwrap().rect;

        runtime
            .pointer_frame(
                1,
                i32::try_from(one.x.saturating_add(2)).unwrap(),
                i32::try_from(one.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        runtime
            .pointer_frame(
                2,
                0,
                0,
                &[PointerButtonInput {
                    time: 2,
                    button: 272,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));

        // The motion and the last RELEASE in one report, which is the shape a
        // mouse reporting its whole bitmap per poll produces. That motion
        // happened while the grab was held and is the client's; the frame is
        // also what ends the grab, so reading the grab afterwards would call
        // it ungrabbed and hand focus to whatever it was dragged over —
        // making focus depend on the device's batching rather than on
        // anything the operator did.
        let dx = i32::try_from(two.x)
            .unwrap()
            .saturating_sub(i32::try_from(one.x.saturating_add(2)).unwrap())
            .saturating_add(2);
        runtime
            .pointer_frame(
                3,
                dx,
                0,
                &[PointerButtonInput {
                    time: 3,
                    button: 272,
                    state: PointerButtonState::Released,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
        assert!(runtime.pointer.grab_surface().is_none());

        // And the next motion, which no grab covers, does follow.
        runtime
            .pointer_frame(4, 1, 0, &[], PointerScroll::default())
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
    }

    #[test]
    fn hover_cannot_focus_what_the_screen_is_not_showing() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-hover-focus-hidden-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        let one = runtime.layout_snapshot().get(&first).unwrap().rect;
        let goto = |runtime: &mut Runtime, x: usize, y: usize| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, &[], PointerScroll::default())
                .unwrap();
        };

        // FULLSCREEN. The pointer is over where `first` was, and a hover must
        // not put the keyboard on a window the screen is not showing. It
        // holds through `Layout::focus_key`'s refusal rather than through the
        // gate above, which is why it is worth a test of its own: a hover
        // that answered from the unstacked geometry would regress it with
        // every other test still green.
        runtime.command(Command::ToggleFullscreen).unwrap();
        goto(&mut runtime, one.x + 2, one.y + 2);
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        runtime.command(Command::ToggleFullscreen).unwrap();
        goto(&mut runtime, one.x + 3, one.y + 3);
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));

        // And a leaf of ANOTHER workspace. An EMPTY workspace is the shape
        // that can be got wrong: the pointer sits exactly where a window is
        // on workspace 1, and the answer must be that there is no window
        // under it rather than that one.
        runtime.command(Command::SwitchWorkspace(2)).unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, None);
        goto(&mut runtime, one.x + 4, one.y + 4);
        assert_eq!(runtime.keyboard_snapshot().focus, None);
    }

    #[test]
    fn hover_focuses_a_tile_its_client_does_not_fill() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-hover-focus-undersized-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        // A 2x2 buffer in a tile many times its size: everything past it is
        // empty tile space that DELIVERS nothing — `pointer_target` answers
        // None there, so under click-to-focus the click could not focus it.
        runtime
            .commit(
                second,
                Surface::from_shm_pixels(2, 2, [4, 5, 6, 0].repeat(4), SHM_XRGB8888).unwrap(),
            )
            .unwrap();
        let two = runtime.layout_snapshot().get(&second).unwrap().rect;
        let inside = (
            two.x + two.width.saturating_sub(2),
            two.y + two.height.saturating_sub(2),
        );

        // The TILE is the window here, which is the same decision the title
        // BAND already is: a band delivers nothing either and hovering one
        // focuses. What it costs is that the two halves of the focus policy
        // no longer agree about their target — a press there focuses nothing
        // where a hover focuses the tile — and what it buys is that a client
        // cannot decline the keyboard by committing a small buffer or a
        // narrow input region, which in a tiling compositor would leave part
        // of a tile that nothing can focus.
        runtime
            .pointer_frame(
                1,
                i32::try_from(inside.0).unwrap(),
                i32::try_from(inside.1).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert!(
            runtime.scene.pointer_target(240, 120).is_none(),
            "the probe point is inside the client, so it proves nothing"
        );
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        runtime
            .pointer_frame(
                2,
                -i32::try_from(inside.0).unwrap(),
                -i32::try_from(inside.1).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        let one = runtime.layout_snapshot().get(&first).unwrap().rect;
        runtime
            .pointer_frame(
                3,
                i32::try_from(one.x + 2).unwrap(),
                i32::try_from(one.y + 2).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
    }

    #[test]
    fn a_failed_hover_paint_does_not_swallow_the_press_in_its_report() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-hover-focus-failed-paint-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        let one = runtime.layout_snapshot().get(&first).unwrap().rect;
        runtime
            .modifiers(ModifierState {
                depressed: MOD_ALT,
                latched: 0,
                locked: 0,
                group: 0,
            })
            .unwrap();

        // Motion onto the other tile AND the Alt press that picks it up, in
        // one report, with the focusing paint failing. The press is withheld
        // from its client by the claim, so a gesture dropped here is one the
        // operator has no way to retry — and the failure is still reported.
        runtime.fail_next_repaint();
        let outcome = runtime.pointer_frame(
            1,
            i32::try_from(one.x + 2).unwrap(),
            i32::try_from(one.y + 2).unwrap(),
            &[PointerButtonInput {
                time: 1,
                button: 272,
                state: PointerButtonState::Pressed,
            }],
            PointerScroll::default(),
        );
        assert!(outcome.is_err(), "the failed paint was not reported");
        runtime.clear_repaint_failure();
        assert_eq!(
            runtime.dragging.as_ref().map(|drag| drag.key),
            Some(first),
            "the failed paint swallowed the gesture"
        );
    }

    #[test]
    fn a_delta_clamped_away_at_the_edge_is_not_a_move() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-hover-focus-clamp-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = SurfaceKey {
            client: 1,
            object: 10,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        runtime.flush_paint().unwrap();
        assert!(!runtime.paint_pending());

        // Every edge of this output is bar or gap, so the pointer's window
        // cannot be asked about there. The paint debt is the observable, and
        // it is the SAME `moved` the focus and the drop read.
        runtime
            .pointer_frame(1, 10_000, 0, &[], PointerScroll::default())
            .unwrap();
        assert!(
            runtime.paint_pending(),
            "travelling to the edge owed no paint"
        );
        runtime.flush_paint().unwrap();
        assert!(!runtime.paint_pending());

        runtime
            .pointer_frame(2, 10_000, 0, &[], PointerScroll::default())
            .unwrap();
        assert!(
            !runtime.paint_pending(),
            "a delta clamped away at the edge was taken for a move"
        );
    }

    #[test]
    fn stacked_titles_keep_focus_and_the_shown_window_until_pressed() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-stack-hover").unwrap();
        let (width, height) = (600, 400);
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), width, height, width * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = |object| SurfaceKey { client: 1, object };
        let (neighbor, hidden, shown) = (key(1), key(2), key(3));
        for window in [neighbor, hidden, shown] {
            runtime.commit(window, surface([1, 2, 3, 0])).unwrap();
        }
        runtime.drop_below(shown, hidden).unwrap();
        runtime
            .command(Command::SetPresentation(Presentation::Stacked))
            .unwrap();
        let placements = runtime.scene.tiled_placements(width, height);
        let tile = |key| placements.iter().find(|p| p.key == key).unwrap();
        let hover = |runtime: &mut Runtime, rect: crate::layout::Rect| {
            let (x, y) = runtime.scene.pointer_at();
            runtime
                .pointer_frame(
                    1,
                    i32::try_from(rect.x + 2).unwrap() - x,
                    i32::try_from(rect.y + 2).unwrap() - y,
                    &[],
                    PointerScroll::default(),
                )
                .unwrap();
        };
        let assert_state = |runtime: &Runtime, focused, visible| {
            assert_eq!(runtime.keyboard_snapshot().focus, Some(focused));
            let layout = runtime.layout_snapshot();
            for key in [hidden, shown] {
                assert_eq!(layout.get(&key).unwrap().visible, key == visible);
            }
        };
        assert_state(&runtime, shown, shown);
        hover(&mut runtime, tile(hidden).band);
        assert_state(&runtime, shown, shown);

        // Even the shown window's title leaves focus in the neighboring tile.
        hover(&mut runtime, tile(neighbor).rect);
        for key in [shown, hidden] {
            hover(&mut runtime, tile(key).band);
            assert_state(&runtime, neighbor, shown);
        }
        hover(&mut runtime, tile(shown).rect);
        assert_state(&runtime, shown, shown);

        hover(&mut runtime, tile(hidden).band);
        assert_eq!(
            runtime.scene.draggable_at_pointer(width, height),
            Some(hidden)
        );
        runtime
            .pointer_frame(2, 0, 0, &[press(2), release(2)], PointerScroll::default())
            .unwrap();
        assert_state(&runtime, hidden, hidden);

        runtime
            .command(Command::SetPresentation(Presentation::Tabbed))
            .unwrap();
        let tabs = runtime.scene.tiled_placements(width, height);
        hover(
            &mut runtime,
            tabs.iter().find(|p| p.key == shown).unwrap().band,
        );
        assert_state(&runtime, shown, shown);
    }

    #[test]
    fn a_still_pointer_does_not_re_answer_focus() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-hover-focus-still-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&first).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));

        // The keyboard moves focus off the window the pointer is over, and
        // frames that carry no motion leave it there: a still pointer cannot
        // have changed which window is under it, so re-answering would undo
        // every `Super+Left` the moment a button or a wheel arrived.
        runtime.command(Command::Focus(Direction::Right)).unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        runtime
            .pointer_frame(2, 0, 0, &[], PointerScroll::default())
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
    }

    #[test]
    fn a_live_drag_keeps_focus_on_the_window_it_carries() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-hover-focus-drag-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        let tile = |runtime: &Runtime, key: SurfaceKey| {
            let placements = runtime.scene.tiled_placements(240, 120);
            let at = placements
                .iter()
                .position(|placement| placement.key == key)
                .unwrap();
            *placements.get(at).unwrap()
        };
        let goto = |runtime: &mut Runtime, x: usize, y: usize, buttons: &[PointerButtonInput]| {
            let (at_x, at_y) = runtime.scene.pointer_at();
            let (dx, dy) = (
                i32::try_from(x).unwrap() - at_x,
                i32::try_from(y).unwrap() - at_y,
            );
            runtime
                .pointer_frame(1, dx, dy, buttons, PointerScroll::default())
                .unwrap();
        };

        // A band press establishes no grab — a band belongs to no client — so
        // the drag itself is the only thing holding focus still here.
        let handle = tile(&runtime, first).band;
        goto(
            &mut runtime,
            handle.x + 2,
            handle.y + 2,
            &[PointerButtonInput {
                time: 2,
                button: 272,
                state: PointerButtonState::Pressed,
            }],
        );
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
        assert!(runtime.pointer.grab_surface().is_none());

        // A drag crosses other windows on purpose, and focus belongs to the
        // one being carried: letting it follow would hand the keyboard to
        // whatever the operator merely passed over on the way.
        //
        // Asserted on the LAYOUT's focus rather than the keyboard's, which
        // during a drag is answered by the PREVIEW — and a preview focuses
        // whatever it moved, so it reads `first` whether or not the guard
        // holds. The layout is what a hover would actually change. Dropped
        // into the far half of the tile so a preview really does exist,
        // rather than onto the half where the drop is a no-op and the
        // layout's focus shows through by accident.
        let over = tile(&runtime, second).rect;
        goto(
            &mut runtime,
            over.x + 2,
            over.y + over.height.saturating_sub(2),
            &[],
        );
        assert!(runtime.scene.hint_is_live(), "no preview to be fooled by");
        assert_eq!(runtime.scene.layout().focused(), Some(first));
    }

    #[test]
    fn a_release_and_press_in_one_report_focuses_where_the_press_landed() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-click-focus-retarget-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        let layout = runtime.layout_snapshot();
        let first_rect = layout.get(&first).unwrap().rect;
        let second_rect = layout.get(&second).unwrap().rect;

        // Press on the left tile, then drag onto the right one holding it.
        runtime
            .pointer_frame(
                1,
                i32::try_from(first_rect.x.saturating_add(2)).unwrap(),
                i32::try_from(first_rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        runtime
            .pointer_frame(
                2,
                0,
                0,
                &[PointerButtonInput {
                    time: 2,
                    button: 272,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
        let dx = i32::try_from(second_rect.x)
            .unwrap()
            .saturating_sub(i32::try_from(first_rect.x.saturating_add(2)).unwrap())
            .saturating_add(2);
        runtime
            .pointer_frame(3, dx, 0, &[], PointerScroll::default())
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));

        // Rolling from one button to the other inside ONE report: the mouse
        // reports its whole bitmap per poll, so both edges arrive before a
        // SYN_REPORT. The grab moves to the right tile and so must focus.
        runtime
            .pointer_frame(
                4,
                0,
                0,
                &[
                    PointerButtonInput {
                        time: 4,
                        button: 272,
                        state: PointerButtonState::Released,
                    },
                    PointerButtonInput {
                        time: 4,
                        button: 273,
                        state: PointerButtonState::Pressed,
                    },
                ],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
    }

    #[test]
    fn the_help_sheet_toggles_is_modal_to_the_pointer_and_survives_a_failed_paint() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-help-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 900, 600, 900 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        assert!(!runtime.help_visible());

        assert!(runtime.help(HelpAction::Toggle).unwrap());
        assert!(runtime.help_visible());
        // Modal to the pointer exactly as the launcher is: a click cannot
        // reach the tile the sheet covers.
        let rect = runtime.layout_snapshot().get(&first).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        runtime
            .pointer_frame(
                2,
                0,
                0,
                &[PointerButtonInput {
                    time: 2,
                    button: 272,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));

        assert!(!runtime.help(HelpAction::Toggle).unwrap());
        assert!(!runtime.help_visible());
        // Closing it hands the pointer back, so the same click now takes.
        runtime
            .pointer_frame(
                3,
                0,
                0,
                &[PointerButtonInput {
                    time: 3,
                    button: 273,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));

        // The two halves of "modal" are independent, and the legs above are
        // held up by either one alone. This is the other half on its own: a
        // grab held from BEFORE the sheet opened keeps its pointer target, so
        // only the button filter stops a new press reaching that client.
        let subscription = runtime
            .subscribe_input_with_activity(
                1,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        runtime
            .pointer_frame(
                4,
                0,
                0,
                &[PointerButtonInput {
                    time: 4,
                    button: 274,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        while events.try_recv().is_ok() {}
        assert!(runtime.help(HelpAction::Toggle).unwrap());
        while events.try_recv().is_ok() {}
        runtime
            .pointer_frame(
                5,
                0,
                0,
                &[PointerButtonInput {
                    time: 5,
                    button: 275,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        assert!(events.try_recv().is_err(), "a press reached a covered tile");
        stop.stop();
        runtime.unsubscribe_keyboard(1);
        runtime.help(HelpAction::Close).unwrap();

        // A paint that fails puts the bit back, or the compositor would think
        // a sheet is up that the screen never showed — and every key after it
        // would be swallowed as a dismissal.
        runtime.fail_next_repaint();
        assert!(runtime.help(HelpAction::Toggle).is_err());
        assert!(!runtime.help_visible());
        assert!(runtime.help(HelpAction::Toggle).unwrap());
        runtime.fail_next_repaint();
        assert!(runtime.help(HelpAction::Close).is_err());
        assert!(runtime.help_visible());
    }

    #[test]
    fn application_window_wakes_only_after_a_matching_successful_map() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-application-ready-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let key = SurfaceKey {
            client: 7,
            object: 11,
        };
        lend_application_resources(&mut runtime, key.client);

        // Replacing the matching id before pixels arrive removes the
        // candidate. Neither the in-progress compound commit nor its settle
        // may wake the observer.
        runtime
            .set_application_id(key, "org.mozilla.firefox")
            .unwrap();
        runtime.set_application_id(key, "something.else").unwrap();
        runtime.begin_compound_commit().unwrap();
        runtime
            .apply_commit(key, Some(surface([1, 2, 3, 0])), None, None)
            .unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));
        runtime.finish_compound_commit().unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));

        // A later exact id does not retroactively bless a prior commit. A
        // buffer without the content sentinel cannot wake the observer.
        runtime
            .set_application_id(key, "org.mozilla.firefox")
            .unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));
        runtime.begin_compound_commit().unwrap();
        runtime
            .apply_commit(key, Some(surface([4, 5, 6, 0])), None, None)
            .unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));
        runtime.finish_compound_commit().unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));

        // Firefox's observed startup frame is a single sentinel color. It
        // cannot stand in for the fixed document, which contains both.
        runtime.begin_compound_commit().unwrap();
        runtime
            .apply_commit(key, Some(surface([0xff, 0x00, 0xff, 0])), None, None)
            .unwrap();
        runtime.finish_compound_commit().unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));

        // The same colors in the wrong spatial halves, or transparent ARGB
        // pixels, are not the fixed opaque document pattern.
        for wrong in [
            reversed_application_content_surface(),
            transparent_application_content_surface(),
        ] {
            runtime.begin_compound_commit().unwrap();
            runtime.apply_commit(key, Some(wrong), None, None).unwrap();
            runtime.finish_compound_commit().unwrap();
            assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));
        }

        let middle_child = SurfaceKey {
            client: key.client,
            object: 12,
        };
        let content_child = SurfaceKey {
            client: key.client,
            object: 13,
        };
        runtime.begin_compound_commit().unwrap();
        runtime
            .commit_subsurface(content_child, Some(application_content_surface()), None)
            .unwrap();
        runtime
            .configure_subsurfaces(
                middle_child,
                &[(content_child, 0, 0)],
                vec![None, Some(content_child)],
            )
            .unwrap();
        runtime
            .commit_subsurface(middle_child, Some(surface([4, 5, 6, 0])), None)
            .unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));
        runtime
            .configure_subsurfaces(key, &[(middle_child, 0, 0)], vec![None, Some(middle_child)])
            .unwrap();
        runtime.finish_compound_commit().unwrap();
        let evidence = ready.try_recv().unwrap();
        assert_eq!(evidence.app_id, "org.mozilla.firefox");
        assert_eq!(evidence.content_rgbs, APPLICATION_CONTENT_RGBS);
        assert_eq!(evidence.content_pixels, [5_000; 2]);
        assert_eq!(evidence.resources.objects, 17);
        assert!(runtime
            .application_ready
            .as_ref()
            .unwrap()
            .candidates
            .contains(&key));
        let later = SurfaceKey {
            client: 10,
            object: 14,
        };
        runtime
            .set_application_id(later, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(later, Some(surface([10, 11, 12, 0])), None, None)
            .unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));
        assert!(runtime
            .application_ready
            .as_ref()
            .unwrap()
            .candidates
            .contains(&later));
    }

    #[test]
    fn application_cursor_wakes_once_for_a_painted_candidate_client() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-application-cursor-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        let (cursor_wake, cursor_ready) = mpsc::sync_channel(1);
        let connection_live = Arc::new(AtomicBool::new(false));
        runtime
            .watch_application_with_cursor(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
                cursor_wake,
                Arc::clone(&connection_live),
            )
            .unwrap();

        let key = SurfaceKey {
            client: 7,
            object: 11,
        };
        lend_application_resources(&mut runtime, key.client);

        let decoy_cursor = SurfaceKey {
            client: 8,
            object: 30,
        };
        let decoy_toplevel = SurfaceKey {
            client: decoy_cursor.client,
            object: 29,
        };
        runtime
            .set_application_id(decoy_toplevel, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(decoy_toplevel, Some(surface([4, 5, 6, 0])), None, None)
            .unwrap();
        runtime
            .set_cursor(
                decoy_cursor.client,
                Some(CursorRequest {
                    surface: decoy_cursor.object,
                    hotspot_x: 0,
                    hotspot_y: 0,
                }),
            )
            .unwrap();
        runtime
            .commit_cursor(decoy_cursor, surface([1, 2, 3, 0]), (0, 0))
            .unwrap();
        assert_eq!(cursor_ready.try_recv(), Err(TryRecvError::Empty));

        runtime
            .set_application_id(key, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(key, Some(application_content_surface()), None, None)
            .unwrap();
        assert!(ready.try_recv().is_ok());
        assert!(connection_live.load(Ordering::Acquire));

        // A second client with the same app id is a valid launcher candidate,
        // but its selected cursor cannot complete the evidence produced by
        // the first client's rendered content.
        runtime
            .set_cursor(
                decoy_cursor.client,
                Some(CursorRequest {
                    surface: decoy_cursor.object,
                    hotspot_x: 0,
                    hotspot_y: 0,
                }),
            )
            .unwrap();
        assert_eq!(cursor_ready.try_recv(), Err(TryRecvError::Empty));

        let cursor = SurfaceKey {
            client: key.client,
            object: 31,
        };
        runtime
            .set_cursor(
                cursor.client,
                Some(CursorRequest {
                    surface: cursor.object,
                    hotspot_x: 1,
                    hotspot_y: 2,
                }),
            )
            .unwrap();
        runtime
            .commit_cursor(
                cursor,
                Surface::from_shm_pixels(4, 5, vec![9; 4 * 5 * 4], SHM_XRGB8888).unwrap(),
                (0, 0),
            )
            .unwrap();
        assert_eq!(
            cursor_ready.try_recv().unwrap(),
            ApplicationCursorEvidence {
                app_id: "org.mozilla.firefox".to_string(),
                width: 4,
                height: 5,
            }
        );

        runtime
            .commit_cursor(
                cursor,
                Surface::from_shm_pixels(6, 7, vec![8; 6 * 7 * 4], SHM_XRGB8888).unwrap(),
                (0, 0),
            )
            .unwrap();
        assert_eq!(cursor_ready.try_recv(), Err(TryRecvError::Empty));

        runtime.remove_client(key.client).unwrap();
        assert!(
            !connection_live.load(Ordering::Acquire),
            "the published Wayland connection outlived client removal"
        );
    }

    #[test]
    fn application_content_must_reach_the_rendered_output() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-application-rendered-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let root = SurfaceKey {
            client: 7,
            object: 11,
        };
        let content = SurfaceKey {
            client: root.client,
            object: 12,
        };
        lend_application_resources(&mut runtime, root.client);
        runtime
            .set_application_id(root, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(root, Some(surface([1, 2, 3, 0])), None, None)
            .unwrap();
        runtime.command(Command::MoveToWorkspace(2)).unwrap();

        // A visible noncandidate carries the same colors. Global output
        // counts would wrongly attribute these pixels to the hidden browser.
        let decoy = SurfaceKey {
            client: 8,
            object: 20,
        };
        runtime
            .apply_commit(decoy, Some(application_content_surface()), None, None)
            .unwrap();
        assert_eq!(
            crate::output::attributed_rgb_counts(
                runtime.backend.completed().unwrap(),
                &vec![0; runtime.backend.completed().unwrap().pixels.len()],
                APPLICATION_CONTENT_RGBS,
            ),
            [5_000; 2]
        );

        runtime
            .commit_subsurface(content, Some(application_content_surface()), None)
            .unwrap();
        runtime
            .configure_subsurfaces(root, &[(content, 0, 0)], vec![None, Some(content)])
            .unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));

        runtime.command(Command::SwitchWorkspace(2)).unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));
        runtime
            .commit_subsurface(content, Some(application_content_surface()), None)
            .unwrap();
        assert!(ready.try_recv().is_ok());
    }

    #[test]
    fn launcher_activation_reuses_the_observed_service_window() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-application-activate-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let application = SurfaceKey {
            client: 7,
            object: 11,
        };
        runtime
            .set_application_id(application, "org.mozilla.firefox")
            .unwrap();
        lend_application_resources(&mut runtime, application.client);
        runtime
            .apply_commit(application, Some(application_content_surface()), None, None)
            .unwrap();
        assert!(ready.try_recv().is_ok());
        runtime.command(Command::MoveToWorkspace(2)).unwrap();

        let other = SurfaceKey {
            client: 8,
            object: 12,
        };
        runtime
            .apply_commit(other, Some(surface([4, 5, 6, 0])), None, None)
            .unwrap();
        assert_eq!(runtime.focused_toplevel(), Some(other));

        // Raised by its table row's app id.
        assert!(!runtime.activate_application("firefox").unwrap());
        runtime.set_launcher_table(crate::launcher_table::tests::image());
        assert!(!runtime.activate_application("mail").unwrap());
        assert!(runtime.activate_application("firefox").unwrap());
        assert_eq!(runtime.focused_toplevel(), Some(application));
        assert_eq!(runtime.scene.layout().workspace_of(application), Some(2));
        assert!(runtime.scene.layout().check_invariants().is_ok());
    }

    #[test]
    fn a_card_launch_shows_on_the_bar_until_its_window_maps() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-application-launch").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        runtime.set_launcher_table(crate::launcher_table::tests::image());
        let outcome = crate::authority::Application::default();
        runtime.set_application_outcome(outcome.clone());

        let mut asked = 0;
        runtime
            .launch_application("firefox", || {
                asked += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(asked, 1);
        assert!(outcome.watched());
        let shown = runtime.scene.launch().unwrap().to_string();
        assert!(shown.starts_with("FIREFOX STARTING 0:0"), "{shown}");
        // A second activation while it is under way asks nothing.
        runtime
            .launch_application("firefox", || {
                asked += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(asked, 1);

        // The worker sent it and root reads the unit running.
        outcome.answer(false, Some(&[0x85, 2])).unwrap();
        runtime.set_status("tick".into()).unwrap();
        let shown = runtime.scene.launch().unwrap().to_string();
        assert!(shown.starts_with("FIREFOX LOADING 0:0"), "{shown}");

        // Its window maps: the launch is over and no longer watched.
        let application = SurfaceKey {
            client: 7,
            object: 11,
        };
        runtime
            .set_application_id(application, "org.mozilla.firefox")
            .unwrap();
        lend_application_resources(&mut runtime, application.client);
        runtime
            .apply_commit(application, Some(application_content_surface()), None, None)
            .unwrap();
        assert!(ready.try_recv().is_ok());
        assert_eq!(runtime.scene.launch(), None);
        assert!(!outcome.watched());
        dir.cleanup().unwrap();
    }

    /// Root's installed set reaches the card on the sampler's tick, and a
    /// card launch is per application: another takes the bar's cell, the
    /// same is not asked twice, and its own window by app id ends it.
    #[test]
    fn the_card_follows_the_installed_set_and_launches_by_name() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-table-launch").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.set_launcher_authority(true);
        runtime.set_launcher_table(crate::launcher_table::tests::image());
        let installed = crate::authority::Installed::default();
        runtime.set_installed(installed.clone());
        runtime.launcher(LauncherAction::Open).unwrap();
        // Nothing of the table before root answers; firefox absent, the
        // image's own applications shown, on the next tick.
        installed.answer(b"\x88\x01\x00\x07firefox").unwrap();
        runtime.set_status("tick".into()).unwrap();
        for character in "mail".chars() {
            runtime.launcher(LauncherAction::Insert(character)).unwrap();
        }
        let request = runtime.launcher(LauncherAction::Activate).unwrap();
        let Some(LaunchRequest::Application(index)) = request else {
            panic!("mail is not on the card: {request:?}");
        };
        assert_eq!(runtime.launcher_application(index).as_deref(), Some("mail"));

        let outcome = crate::authority::Application::default();
        runtime.set_application_outcome(outcome.clone());
        let mut asked = Vec::new();
        runtime
            .launch_application("firefox", || {
                asked.push("firefox");
                Ok(())
            })
            .unwrap();
        runtime
            .launch_application("mail", || {
                asked.push("mail");
                Ok(())
            })
            .unwrap();
        runtime
            .launch_application("mail", || {
                asked.push("mail again");
                Ok(())
            })
            .unwrap();
        assert_eq!(asked, ["firefox", "mail"]);
        let shown = runtime.scene.launch().unwrap().to_string();
        assert!(shown.starts_with("MAIL STARTING"), "{shown}");
        assert!(runtime.launch_application("other", || Ok(())).is_err());
        // Firefox's window does not end mail's launch; mail's does.
        let firefox = SurfaceKey {
            client: 7,
            object: 11,
        };
        runtime
            .set_application_id(firefox, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(firefox, Some(surface([1, 2, 3, 0])), None, None)
            .unwrap();
        assert!(runtime.scene.launch().is_some());
        let mail = SurfaceKey {
            client: 8,
            object: 12,
        };
        runtime.set_application_id(mail, "td-mail").unwrap();
        runtime
            .apply_commit(mail, Some(surface([4, 5, 6, 0])), None, None)
            .unwrap();
        assert_eq!(runtime.scene.launch(), None);
        assert!(runtime.activate_application("mail").unwrap());
        assert_eq!(runtime.focused_toplevel(), Some(mail));
        dir.cleanup().unwrap();
    }

    #[test]
    fn a_failed_card_launch_says_so_and_may_be_asked_again() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-application-failed").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.set_launcher_table(crate::launcher_table::tests::image());
        let outcome = crate::authority::Application::default();
        runtime.set_application_outcome(outcome.clone());
        runtime.launch_application("firefox", || Ok(())).unwrap();
        outcome.answer(false, Some(&[0x85, 3])).unwrap();
        runtime.set_status("tick".into()).unwrap();
        assert_eq!(runtime.scene.launch(), Some("FIREFOX FAILED TO START"));
        // A failed launch is asked again.
        let mut asked = 0;
        runtime
            .launch_application("firefox", || {
                asked += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(asked, 1);
        let shown = runtime.scene.launch().unwrap().to_string();
        assert!(shown.starts_with("FIREFOX STARTING"), "{shown}");
        // A read for the earlier start does not answer for this one.
        outcome.answer_state(&[0x85, 3]).unwrap();
        runtime.set_status("tock".into()).unwrap();
        let shown = runtime.scene.launch().unwrap().to_string();
        assert!(shown.starts_with("FIREFOX STARTING"), "{shown}");
        // Root refused it; then a request the queue refused fails at once.
        outcome.answer(true, None).unwrap();
        runtime.set_status("tick".into()).unwrap();
        assert_eq!(runtime.scene.launch(), Some("FIREFOX FAILED TO START"));
        runtime
            .launch_application(
                "firefox",
                || Err("authority request already pending".into()),
            )
            .unwrap();
        assert_eq!(runtime.scene.launch(), Some("FIREFOX NOT STARTED"));
        dir.cleanup().unwrap();
    }

    #[test]
    fn every_toplevel_teardown_path_clears_application_candidates() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-application-teardown-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let role = SurfaceKey {
            client: 1,
            object: 11,
        };
        let removed_surface = SurfaceKey {
            client: 2,
            object: 12,
        };
        let client = SurfaceKey {
            client: 3,
            object: 13,
        };
        for key in [role, removed_surface, client] {
            runtime
                .set_application_id(key, "org.mozilla.firefox")
                .unwrap();
        }

        runtime.forget_toplevel_state(role).unwrap();
        runtime.remove(removed_surface).unwrap();
        runtime.remove_client(client.client).unwrap();
        for key in [role, removed_surface, client] {
            runtime.begin_compound_commit().unwrap();
            runtime
                .apply_commit(key, Some(surface([1, 2, 3, 0])), None, None)
                .unwrap();
            runtime.finish_compound_commit().unwrap();
        }
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));

        let live = SurfaceKey {
            client: 4,
            object: 14,
        };
        runtime
            .set_application_id(live, "org.mozilla.firefox")
            .unwrap();
        lend_application_resources(&mut runtime, live.client);
        runtime.begin_compound_commit().unwrap();
        runtime
            .apply_commit(live, Some(application_content_surface()), None, None)
            .unwrap();
        runtime.finish_compound_commit().unwrap();
        assert!(ready.try_recv().is_ok());
    }

    #[test]
    fn failed_compound_paint_does_not_publish_an_application_window() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-application-failed-paint-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let key = SurfaceKey {
            client: 9,
            object: 13,
        };
        runtime
            .set_application_id(key, "org.mozilla.firefox")
            .unwrap();

        lend_application_resources(&mut runtime, key.client);

        runtime.fail_next_repaint();
        runtime.begin_compound_commit().unwrap();
        runtime
            .apply_commit(key, Some(application_content_surface()), None, None)
            .unwrap();
        assert!(runtime.finish_compound_commit().is_err());
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));

        // A later successful frame retries the still-live observation.
        runtime.begin_compound_commit().unwrap();
        runtime
            .apply_commit(key, Some(application_content_surface()), None, None)
            .unwrap();
        runtime.finish_compound_commit().unwrap();
        assert!(ready.try_recv().is_ok());
    }

    #[test]
    fn an_unmapped_child_cannot_supply_stale_application_content() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-application-stale-content-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let root = SurfaceKey {
            client: 7,
            object: 11,
        };
        let child = SurfaceKey {
            client: root.client,
            object: 12,
        };
        lend_application_resources(&mut runtime, root.client);
        runtime
            .set_application_id(root, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(root, Some(surface([1, 2, 3, 0])), None, None)
            .unwrap();
        runtime
            .commit_subsurface(child, Some(application_content_surface()), None)
            .unwrap();
        runtime.begin_compound_commit().unwrap();
        runtime
            .configure_subsurfaces(root, &[(child, 0, 0)], vec![None, Some(child)])
            .unwrap();
        runtime.detach_subsurface(child).unwrap();
        runtime.finish_compound_commit().unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));
    }

    #[test]
    fn stored_application_content_waits_for_its_root_to_map() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-application-unmapped-root-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let root = SurfaceKey {
            client: 7,
            object: 11,
        };
        let child = SurfaceKey {
            client: root.client,
            object: 12,
        };
        lend_application_resources(&mut runtime, root.client);
        runtime
            .set_application_id(root, "org.mozilla.firefox")
            .unwrap();
        runtime
            .commit_subsurface(child, Some(application_content_surface()), None)
            .unwrap();
        runtime.begin_compound_commit().unwrap();
        runtime
            .configure_subsurfaces(root, &[(child, 0, 0)], vec![None, Some(child)])
            .unwrap();
        runtime.finish_compound_commit().unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));

        runtime.begin_compound_commit().unwrap();
        runtime
            .apply_commit(root, Some(surface([1, 2, 3, 0])), None, None)
            .unwrap();
        runtime.finish_compound_commit().unwrap();
        assert!(ready.try_recv().is_ok());
    }

    #[test]
    fn root_unmap_cancels_scheduled_application_content_until_remap() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-application-root-unmap-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let root = SurfaceKey {
            client: 7,
            object: 11,
        };
        let child = SurfaceKey {
            client: root.client,
            object: 12,
        };
        lend_application_resources(&mut runtime, root.client);
        runtime
            .set_application_id(root, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(root, Some(surface([1, 2, 3, 0])), None, None)
            .unwrap();
        runtime
            .commit_subsurface(child, Some(application_content_surface()), None)
            .unwrap();

        runtime.begin_compound_commit().unwrap();
        runtime
            .configure_subsurfaces(root, &[(child, 0, 0)], vec![None, Some(child)])
            .unwrap();
        runtime.unmap(root).unwrap();
        runtime.finish_compound_commit().unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));

        runtime.begin_compound_commit().unwrap();
        runtime
            .apply_commit(root, Some(surface([4, 5, 6, 0])), None, None)
            .unwrap();
        runtime.finish_compound_commit().unwrap();
        assert!(ready.try_recv().is_ok());
    }

    #[test]
    fn stored_application_content_waits_for_every_intermediate_to_map() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-application-unmapped-middle-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let root = SurfaceKey {
            client: 7,
            object: 11,
        };
        let middle = SurfaceKey {
            client: root.client,
            object: 12,
        };
        let content = SurfaceKey {
            client: root.client,
            object: 13,
        };
        lend_application_resources(&mut runtime, root.client);
        runtime
            .set_application_id(root, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(root, Some(surface([1, 2, 3, 0])), None, None)
            .unwrap();
        runtime
            .commit_subsurface(content, Some(application_content_surface()), None)
            .unwrap();

        runtime.begin_compound_commit().unwrap();
        runtime
            .configure_subsurfaces(middle, &[(content, 0, 0)], vec![None, Some(content)])
            .unwrap();
        runtime
            .configure_subsurfaces(root, &[(middle, 0, 0)], vec![None, Some(middle)])
            .unwrap();
        runtime.finish_compound_commit().unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));

        runtime.begin_compound_commit().unwrap();
        runtime
            .commit_subsurface(middle, Some(surface([4, 5, 6, 0])), None)
            .unwrap();
        runtime.finish_compound_commit().unwrap();
        assert!(ready.try_recv().is_ok());
    }

    #[test]
    fn intermediate_detach_cancels_application_content_until_remap() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-application-middle-detach-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 800, 600, 800 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        let root = SurfaceKey {
            client: 7,
            object: 11,
        };
        let middle = SurfaceKey {
            client: root.client,
            object: 12,
        };
        let content = SurfaceKey {
            client: root.client,
            object: 13,
        };
        lend_application_resources(&mut runtime, root.client);
        runtime
            .set_application_id(root, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(root, Some(surface([1, 2, 3, 0])), None, None)
            .unwrap();
        runtime
            .commit_subsurface(middle, Some(surface([4, 5, 6, 0])), None)
            .unwrap();
        runtime
            .configure_subsurfaces(root, &[(middle, 0, 0)], vec![None, Some(middle)])
            .unwrap();
        runtime
            .commit_subsurface(content, Some(application_content_surface()), None)
            .unwrap();

        runtime.begin_compound_commit().unwrap();
        runtime
            .configure_subsurfaces(middle, &[(content, 0, 0)], vec![None, Some(content)])
            .unwrap();
        runtime.detach_subsurface(middle).unwrap();
        runtime.finish_compound_commit().unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));

        runtime.begin_compound_commit().unwrap();
        runtime
            .commit_subsurface(middle, Some(surface([7, 8, 9, 0])), None)
            .unwrap();
        runtime.finish_compound_commit().unwrap();
        assert!(ready.try_recv().is_ok());
    }

    #[test]
    fn renaming_a_mapped_window_repaints_and_renaming_an_unmapped_one_does_not() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-rename-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(
            &cleanup.0,
            320,
            crate::scene::least_output_height(8),
            320 * 4,
        )
        .unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = SurfaceKey {
            client: 1,
            object: 1,
        };

        // Before the first buffer, which is where a client ordinarily sets its
        // title. Nothing is on screen to repaint, and `fail_next_repaint` is
        // what proves no paint was taken rather than that one was harmless.
        runtime.fail_next_repaint();
        runtime.set_title(key, "FIRST".to_string()).unwrap();
        runtime.clear_repaint_failure();

        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let named = fs::read(&cleanup.0).unwrap();

        // Renaming a MAPPED window paints, because its band is on screen and
        // nothing else is going to come along and repaint it: `flush_paint`
        // runs from the input loop, and an idle machine has no input.
        runtime.set_title(key, "SECOND".to_string()).unwrap();
        let renamed = fs::read(&cleanup.0).unwrap();
        assert_ne!(renamed, named, "the new name never reached the screen");

        // The same title again owes nothing — a client that resends its title
        // on every commit is the case this is for.
        runtime.fail_next_repaint();
        runtime.set_title(key, "SECOND".to_string()).unwrap();
        runtime.clear_repaint_failure();
        assert_eq!(fs::read(&cleanup.0).unwrap(), renamed);

        // And a failed paint surfaces rather than being swallowed, leaving the
        // screen owed: the scene holds a name the screen has not shown.
        runtime.fail_next_repaint();
        assert!(runtime.set_title(key, "THIRD".to_string()).is_err());
        assert!(runtime.paint_pending());
        runtime.flush_paint().unwrap();
        assert_ne!(fs::read(&cleanup.0).unwrap(), renamed);
    }

    #[test]
    fn idle_status_reuses_the_window_rows_but_a_pending_paint_refreshes_them() {
        let dir = crate::temp_dir::TempDir::new("td-runtime-bar-repaint").unwrap();
        let path = dir.path().join("fb");
        let stride = 320 * 4;
        let mut runtime = Runtime::new(Framebuffer::test_file(&path, 320, 200, stride).unwrap());
        // A pointer straddling the strip must be restored above the new text.
        runtime.scene.move_pointer(100, 23, 320, 200);
        runtime.repaint().unwrap();
        let before = fs::read(&path).unwrap();
        let below = crate::bar::BAR_HEIGHT * stride;
        // Mark the retained render target below the strip to detect a full
        // scene traversal even though an idle window's pixels would match.
        runtime
            .framebuffer_for_test()
            .begin_frame(Damage::Unknown)
            .unwrap()
            .pixels[below] ^= 0xff;
        runtime.set_status("LOAD 0.42".into()).unwrap();
        let partial = fs::read(&path).unwrap();
        assert_ne!(
            partial[below], before[below],
            "status recomposed window rows"
        );
        runtime.defer_repaint();
        runtime.set_status("LOAD 0.43".into()).unwrap();
        let settled = fs::read(&path).unwrap();
        assert_eq!(&settled[below..], &before[below..]);
        runtime.set_status("LOAD 0.42".into()).unwrap();
        let reference = fs::read(&path).unwrap();
        runtime.repaint().unwrap();
        assert_eq!(fs::read(&path).unwrap(), reference);
        assert_eq!(&partial[..below], &reference[..below]);
    }

    #[test]
    fn a_status_line_repaints_only_when_its_text_changes() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-status-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 320, 200, 320 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.repaint().unwrap();
        let blank = fs::read(&cleanup.0).unwrap();

        runtime.set_status("LOAD 0.42".to_string()).unwrap();
        let painted = fs::read(&cleanup.0).unwrap();
        assert_ne!(painted, blank, "the line was never painted");

        // Same text: the sampler ticks every second and the line only moves
        // when the clock's seconds do, so an unchanged line owes no paint.
        // Armed to fail, and it does not, because it never paints.
        runtime.fail_next_repaint();
        runtime.set_status("LOAD 0.42".to_string()).unwrap();
        assert_eq!(fs::read(&cleanup.0).unwrap(), painted);
        runtime.clear_repaint_failure();

        // Changed text repaints, and a failure surfaces rather than being
        // swallowed — leaving the scene holding the line it DID show, so the
        // very next sample of the same text paints it rather than deciding
        // nothing changed.
        runtime.fail_next_repaint();
        assert!(runtime.set_status("LOAD 9.99".to_string()).is_err());
        assert_eq!(fs::read(&cleanup.0).unwrap(), painted);
        runtime.set_status("LOAD 9.99".to_string()).unwrap();
        assert_ne!(fs::read(&cleanup.0).unwrap(), painted);
    }

    #[test]
    fn the_sheet_cannot_be_raised_behind_the_launcher() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-help-exclusive-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 900, 600, 900 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        runtime.launcher(LauncherAction::Open).unwrap();
        assert!(runtime.launcher_visible());
        // The dispatch cannot ask for this — the launcher branch swallows
        // `/` — so the refusal is where "never both up" actually lives, not
        // in an ordering nobody can see.
        assert!(!runtime.help(HelpAction::Toggle).unwrap());
        assert!(!runtime.help_visible());
        assert!(runtime.launcher_visible());

        runtime.launcher(LauncherAction::Close).unwrap();
        assert!(runtime.help(HelpAction::Toggle).unwrap());
        assert!(runtime.help_visible());
    }

    #[test]
    fn the_sheet_withdraws_pointer_hover_from_the_tile_it_covers() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-help-hover-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 900, 600, 900 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime
            .subscribe_input_with_activity(
                7,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        let key = SurfaceKey {
            client: 7,
            object: 3,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(4)).unwrap(),
                i32::try_from(rect.y.saturating_add(4)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Enter { target }] if target.surface == key
        ));

        // No button is held, so the filter has nothing to drop: leaving is
        // the hover withdrawal's own work. A client under the sheet must not
        // keep tracking a pointer the operator cannot aim at it.
        assert!(runtime.help(HelpAction::Toggle).unwrap());
        assert_eq!(
            recv_pointer(&events).events,
            vec![PointerEvent::Leave { surface: key }]
        );
        runtime
            .pointer_frame(2, 3, 3, &[], PointerScroll::default())
            .unwrap();
        assert!(events.try_recv().is_err(), "motion crossed the sheet");

        assert!(!runtime.help(HelpAction::Toggle).unwrap());
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Enter { target }] if target.surface == key
        ));

        // Withdrawing that hover is what advances the pointer revision, so
        // exhausting it is the only injectable `refresh_focus` failure — and
        // that failure lands AFTER a successful paint, with the sheet already
        // on the screen. Leaving the bit set there would withdraw hover for
        // good, since `settle_help` is never reached on an error and nothing
        // would be able to dismiss it.
        runtime.exhaust_pointer_revision();
        assert!(runtime.help(HelpAction::Toggle).is_err());
        assert!(!runtime.help_visible());
        stop.stop();
        runtime.unsubscribe_keyboard(7);
    }

    #[test]
    fn a_modal_launcher_keeps_focus_from_the_pointer() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-click-focus-modal-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        let rect = runtime.layout_snapshot().get(&first).unwrap().rect;
        runtime.launcher(LauncherAction::Open).unwrap();

        // An overlay owns the screen while it is up, so neither half of the
        // focus policy reaches past it: not the motion onto the other tile,
        // and not the press that lands there.
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        runtime
            .pointer_frame(
                2,
                0,
                0,
                &[PointerButtonInput {
                    time: 2,
                    button: 272,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));

        // Close it and the same click takes, so the assertion above is about
        // the overlay rather than about a click that could never focus.
        runtime.launcher(LauncherAction::Close).unwrap();
        runtime
            .pointer_frame(
                3,
                0,
                0,
                &[PointerButtonInput {
                    time: 3,
                    button: 273,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
    }

    #[test]
    fn a_modal_overlay_swallows_the_wheel_even_where_a_grab_survives_it() {
        // The overlay forces HOVER to nothing but keeps a grab, so a surface
        // holding one still has pointer focus while the sheet is up — and a
        // notch would reach it. Suppressing the scroll is what stops the
        // operator scrolling a window they cannot see.
        let path = std::env::temp_dir().join(format!(
            "td-runtime-modal-wheel-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let key = SurfaceKey {
            client: 1,
            object: 10,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        // A held button is what gives the surface a grab that outlives the
        // overlay opening over it.
        runtime
            .pointer_frame(
                2,
                0,
                0,
                &[PointerButtonInput {
                    time: 2,
                    button: 272,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(
            runtime.pointer_snapshot().focus.map(|at| at.surface),
            Some(key)
        );

        let wheel = PointerScroll {
            vertical: 1,
            horizontal: 0,
        };
        // Scrolled once with the sheet DOWN, to prove the report reaches the
        // surface at all: without this the assertion below would pass against
        // a wheel that never worked.
        let before = runtime.pointer_snapshot().revision;
        runtime.pointer_frame(3, 0, 0, &[], wheel).unwrap();
        let delivered = runtime.pointer_snapshot().revision;
        assert!(delivered > before, "a notch produced no routed event");

        runtime.launcher(LauncherAction::Open).unwrap();
        let opened = runtime.pointer_snapshot().revision;
        runtime.pointer_frame(4, 0, 0, &[], wheel).unwrap();
        assert_eq!(
            runtime.pointer_snapshot().revision,
            opened,
            "the wheel reached a surface behind the launcher"
        );
    }

    #[test]
    fn a_press_over_no_surface_leaves_focus_alone() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-click-focus-empty-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 240, 120, 240 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let first = SurfaceKey {
            client: 1,
            object: 10,
        };
        let second = SurfaceKey {
            client: 2,
            object: 20,
        };
        runtime.commit(first, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(second, surface([4, 5, 6, 0])).unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        // The gap between tiles belongs to no surface. A click there is not a
        // request to focus nothing — it is a click on the desktop.
        runtime
            .pointer_frame(1, 0, 0, &[], PointerScroll::default())
            .unwrap();
        runtime
            .pointer_frame(
                2,
                0,
                0,
                &[PointerButtonInput {
                    time: 2,
                    button: 272,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        // Same click one tile over DOES take, so the assertion above is about
        // the gap rather than about a harness that focuses nothing.
        runtime
            .pointer_frame(
                3,
                0,
                0,
                &[PointerButtonInput {
                    time: 3,
                    button: 272,
                    state: PointerButtonState::Released,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        let rect = runtime.layout_snapshot().get(&first).unwrap().rect;
        runtime
            .pointer_frame(
                3,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        runtime
            .pointer_frame(
                4,
                0,
                0,
                &[PointerButtonInput {
                    time: 4,
                    button: 272,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
    }

    #[test]
    fn launcher_modal_pointer_releases_an_existing_grab_without_new_presses() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-launcher-pointer-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(
            &cleanup.0,
            120,
            crate::scene::least_output_height(8),
            120 * 4,
        )
        .unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime
            .subscribe_input_with_activity(
                5,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        let key = SurfaceKey {
            client: 5,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Enter { target }] if target.surface == key
        ));

        let press = PointerButtonInput {
            time: 2,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        runtime
            .pointer_frame(2, 0, 0, &[press], PointerScroll::default())
            .unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Button { input, .. }] if *input == press
        ));
        runtime.launcher(LauncherAction::Open).unwrap();
        runtime
            .pointer_frame(3, 5, 0, &[], PointerScroll::default())
            .unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Motion { target, .. }] if target.surface == key
        ));

        let modal_press = PointerButtonInput {
            time: 4,
            button: 273,
            state: PointerButtonState::Pressed,
        };
        runtime
            .pointer_frame(4, 0, 0, &[modal_press], PointerScroll::default())
            .unwrap();
        assert!(events.try_recv().is_err());

        let release = PointerButtonInput {
            time: 5,
            button: 272,
            state: PointerButtonState::Released,
        };
        runtime
            .pointer_frame(5, 0, 0, &[release], PointerScroll::default())
            .unwrap();
        assert_eq!(
            recv_pointer(&events).events,
            vec![
                PointerEvent::Button {
                    surface: key,
                    input: release,
                },
                PointerEvent::Leave { surface: key },
            ]
        );
        runtime.launcher(LauncherAction::Close).unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Enter { target }] if target.surface == key
        ));
        runtime
            .pointer_frame(6, 0, 0, &[], PointerScroll::default())
            .unwrap();
        assert!(events.try_recv().is_err());

        stop.stop();
        runtime.unsubscribe_keyboard(5);
    }

    #[test]
    fn launcher_modal_unmap_clears_an_existing_grab_immediately() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-launcher-pointer-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(
            &cleanup.0,
            120,
            crate::scene::least_output_height(8),
            120 * 4,
        )
        .unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime
            .subscribe_input_with_activity(
                5,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        let key = SurfaceKey {
            client: 5,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Enter { target }] if target.surface == key
        ));
        let press = PointerButtonInput {
            time: 2,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        runtime
            .pointer_frame(2, 0, 0, &[press], PointerScroll::default())
            .unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Button { input, .. }] if *input == press
        ));
        runtime.launcher(LauncherAction::Open).unwrap();

        runtime.unmap(key).unwrap();
        assert_eq!(
            recv_pointer(&events).events,
            [PointerEvent::Leave { surface: key }]
        );
        assert_eq!(runtime.pointer.snapshot().focus, None);
        assert_eq!(runtime.pointer.grab_surface(), None);

        stop.stop();
        runtime.unsubscribe_keyboard(5);
    }

    #[test]
    fn launcher_visibility_refreshes_ungrabbed_pointer_focus_immediately() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-launcher-pointer-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(
            &cleanup.0,
            120,
            crate::scene::least_output_height(8),
            120 * 4,
        )
        .unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime
            .subscribe_input_with_activity(
                5,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        let key = SurfaceKey {
            client: 5,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Enter { target }] if target.surface == key
        ));

        runtime.launcher(LauncherAction::Open).unwrap();
        assert_eq!(
            recv_pointer(&events).events,
            [PointerEvent::Leave { surface: key }]
        );
        runtime.launcher(LauncherAction::Close).unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Enter { target }] if target.surface == key
        ));

        stop.stop();
        runtime.unsubscribe_keyboard(5);
    }

    #[test]
    fn workspace_switch_cancels_a_grab_through_runtime_focus_refresh() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-workspace-grab-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(
            &cleanup.0,
            120,
            crate::scene::least_output_height(8),
            120 * 4,
        )
        .unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime
            .subscribe_input_with_activity(
                5,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        let key = SurfaceKey {
            client: 5,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(1)).unwrap(),
                i32::try_from(rect.y.saturating_add(1)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Enter { target }] if target.surface == key
        ));
        runtime
            .pointer_frame(
                2,
                0,
                0,
                &[PointerButtonInput {
                    time: 2,
                    button: 272,
                    state: PointerButtonState::Pressed,
                }],
                PointerScroll::default(),
            )
            .unwrap();
        recv_pointer(&events);

        runtime.command(Command::SwitchWorkspace(2)).unwrap();
        assert_eq!(
            recv_pointer(&events).events,
            [PointerEvent::Leave { surface: key }]
        );
        assert_eq!(runtime.pointer_snapshot().focus, None);
        runtime.command(Command::SwitchWorkspace(1)).unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Enter { target }] if target.surface == key
        ));

        stop.stop();
        runtime.unsubscribe_keyboard(5);
    }

    #[test]
    fn inactive_pointer_delivery_is_quiet_and_pointer_overflow_fails_closed() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-pointer-bound-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(
            &cleanup.0,
            120,
            crate::scene::least_output_height(8),
            120 * 4,
        )
        .unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let pointer_active = Arc::new(AtomicBool::new(false));
        let subscription = runtime
            .subscribe_input_with_activity(
                5,
                Arc::new(AtomicBool::new(false)),
                Arc::clone(&pointer_active),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        let key = SurfaceKey {
            client: 5,
            object: 1,
        };
        runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(2)).unwrap(),
                i32::try_from(rect.y.saturating_add(2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert!(events.try_recv().is_err());
        assert!(!runtime.queue_keyboard_delete(5, 8).unwrap());

        pointer_active.store(true, Ordering::Release);
        for time in 2..=u32::try_from(MAX_PENDING_KEYBOARD_DELIVERIES)
            .unwrap()
            .saturating_add(2)
        {
            let dx = if time % 2 == 0 { 1 } else { -1 };
            runtime
                .pointer_frame(time, dx, 0, &[], PointerScroll::default())
                .unwrap();
        }
        // Bounded rather than `events.iter()`, which blocks until the channel
        // DISCONNECTS — and the only thing that disconnects it here is the
        // very overflow being asserted. A regression that stopped the pointer
        // landing on a surface queued nothing, overflowed nothing, and so
        // WEDGED `cargo test` instead of failing it. Now the tiling geometry
        // is composed in two places, that is a failure mode worth bounding.
        let mut retained: Vec<RoutedPointerFrame> = Vec::new();
        while let Ok(delivery) = events.recv_timeout(std::time::Duration::from_secs(10)) {
            if let KeyboardDelivery::Pointer(frame) = delivery {
                retained.push(frame);
            }
        }
        assert_eq!(retained.len(), MAX_PENDING_KEYBOARD_DELIVERIES);
        assert!(runtime.queue_keyboard_delete(5, 9).is_err());
        stop.stop();
        runtime.unsubscribe_keyboard(5);
    }

    #[test]
    fn a_full_keyboard_queue_is_dropped_without_blocking_input() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-keyboard-bound-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 80, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe_keyboard(5).unwrap();
        let (events, stop) = subscription.split();
        runtime
            .commit(
                SurfaceKey {
                    client: 5,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        recv_event(&events);
        recv_event(&events);
        for time in 0..=MAX_PENDING_KEYBOARD_DELIVERIES {
            runtime
                .key(KeyInput {
                    time: u32::try_from(time).unwrap(),
                    key: 30,
                    state: if time % 2 == 0 {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    },
                })
                .unwrap();
        }
        let retained: Vec<RoutedKeyboardEvent> = events
            .iter()
            .filter_map(|delivery| match delivery {
                KeyboardDelivery::Event(event) => Some(event),
                KeyboardDelivery::Pointer(_)
                | KeyboardDelivery::DeleteId(_)
                | KeyboardDelivery::PopupDone { .. }
                | KeyboardDelivery::Selection(_)
                | KeyboardDelivery::SelectionFocusLost(_)
                | KeyboardDelivery::DataSourceCancelled(_)
                | KeyboardDelivery::DataSourceSend { .. }
                | KeyboardDelivery::ForeignDestroyed(_)
                | KeyboardDelivery::PortalDialogsStandalone(_)
                | KeyboardDelivery::PortalChoice(..) => None,
            })
            .collect();
        assert_eq!(retained.len(), MAX_PENDING_KEYBOARD_DELIVERIES);
        assert!(runtime.queue_keyboard_delete(5, 7).is_err());
        assert!(runtime.subscribe_keyboard(5).is_err());
        stop.stop();
        runtime.unsubscribe_keyboard(5);
        let replacement = runtime.subscribe_keyboard(5).unwrap();
        let (_, replacement_stop) = replacement.split();
        replacement_stop.stop();
        runtime.unsubscribe_keyboard(5);
    }

    #[test]
    fn inactive_keyboard_subscription_ignores_events_and_surface_deletion() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-keyboard-inactive-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let active = Arc::new(AtomicBool::new(false));
        let subscription = runtime
            .subscribe_keyboard_with_activity(7, Arc::clone(&active))
            .unwrap();
        let (events, stop) = subscription.split();
        runtime
            .commit(
                SurfaceKey {
                    client: 7,
                    object: 1,
                },
                surface([1, 2, 3, 0]),
            )
            .unwrap();
        assert!(events.try_recv().is_err());
        assert!(!runtime.queue_keyboard_delete(7, 1).unwrap());

        active.store(true, Ordering::Release);
        runtime
            .key(KeyInput {
                time: 12,
                key: 30,
                state: KeyState::Pressed,
            })
            .unwrap();
        assert!(matches!(
            events.recv().unwrap(),
            KeyboardDelivery::Event(RoutedKeyboardEvent {
                event: KeyboardEvent::Key { .. },
                ..
            })
        ));
        stop.stop();
        runtime.unsubscribe_keyboard(7);
    }

    #[test]
    fn keyboard_delete_is_queued_or_sent_directly_after_worker_exit() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-keyboard-delete-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe_keyboard(5).unwrap();
        let (deliveries, stop) = subscription.split();
        assert!(runtime.queue_keyboard_delete(5, 7).unwrap());
        assert!(matches!(
            deliveries.recv().unwrap(),
            KeyboardDelivery::DeleteId(7)
        ));
        drop(deliveries);
        assert!(!runtime.queue_keyboard_delete(5, 8).unwrap());
        stop.stop();
        assert!(!runtime.queue_keyboard_delete(5, 9).unwrap());
    }

    #[test]
    fn local_and_foreign_parents_share_placement_focus_and_unmap_lifecycle() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-foreign-parent-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe_keyboard(2).unwrap();
        let (deliveries, stop) = subscription.split();
        let grandparent = SurfaceKey {
            client: 1,
            object: 4,
        };
        let parent = SurfaceKey {
            client: 1,
            object: 5,
        };
        let child = SurfaceKey {
            client: 2,
            object: 6,
        };
        let identity = ForeignImportIdentity {
            client: 2,
            object: 9,
            generation: 11,
        };

        runtime.commit(grandparent, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(parent, surface([4, 5, 6, 0])).unwrap();
        assert_eq!(
            runtime.set_local_parent(parent, Some(grandparent)),
            Ok(Some(grandparent))
        );
        runtime.command(Command::SwitchWorkspace(2)).unwrap();
        runtime.commit(child, surface([7, 8, 9, 0])).unwrap();
        assert_eq!(runtime.scene.layout().workspace_of(child), Some(2));
        runtime.command(Command::SwitchWorkspace(1)).unwrap();

        runtime
            .export_foreign_toplevel(parent, "opaque-handle".to_string())
            .unwrap();
        assert!(runtime
            .import_foreign_toplevel(identity, "opaque-handle")
            .unwrap());
        assert_eq!(
            runtime.set_foreign_parent(identity, child),
            Ok(Some(parent))
        );
        assert_eq!(runtime.effective_toplevel_parent(child), Some(parent));
        assert_eq!(runtime.scene.layout().workspace_of(child), Some(1));
        assert_eq!(runtime.scene.focused(), Some(child));

        runtime.focus_surface(grandparent).unwrap();
        runtime.command(Command::MoveToWorkspace(2)).unwrap();
        assert_eq!(runtime.scene.layout().workspace_of(grandparent), Some(2));
        assert_eq!(runtime.scene.layout().workspace_of(parent), Some(2));
        assert_eq!(runtime.scene.layout().workspace_of(child), Some(2));
        runtime.command(Command::SwitchWorkspace(2)).unwrap();

        // A local request replaces the imported relationship, and a later
        // imported request replaces it back in the one effective map.
        assert_eq!(
            runtime.set_local_parent(child, Some(grandparent)),
            Ok(Some(grandparent))
        );
        assert_eq!(runtime.effective_toplevel_parent(child), Some(grandparent));
        assert_eq!(
            runtime.set_foreign_parent(identity, child),
            Ok(Some(parent))
        );
        runtime.focus_surface(parent).unwrap();
        assert_eq!(runtime.scene.focused(), Some(parent));
        runtime.command(Command::ToggleGrouped).unwrap();
        assert_eq!(runtime.scene.focused(), Some(child));
        assert_eq!(
            runtime.set_local_parent(grandparent, Some(child)),
            Err(ToplevelParentError::InvalidParent)
        );

        // Unmapping bypasses the parent once. Remapping it does not restore
        // either discarded edge, while the child's inherited edge remains.
        runtime.unmap(parent).unwrap();
        assert_eq!(runtime.effective_toplevel_parent(parent), None);
        assert_eq!(runtime.effective_toplevel_parent(child), Some(grandparent));
        runtime.commit(parent, surface([4, 5, 6, 0])).unwrap();
        assert_eq!(runtime.effective_toplevel_parent(parent), None);
        assert_eq!(runtime.effective_toplevel_parent(child), Some(grandparent));

        while deliveries.try_recv().is_ok() {}
        runtime.destroy_foreign_export("opaque-handle");
        assert_eq!(runtime.effective_toplevel_parent(child), None);
        assert!(matches!(
            deliveries.recv().unwrap(),
            KeyboardDelivery::ForeignDestroyed(delivery) if delivery == vec![identity]
        ));
        stop.stop();
        runtime.unsubscribe_keyboard(2);
    }

    #[test]
    fn portal_parenting_is_handle_scoped_and_dismissal_preserves_replacements() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-portal-parent-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let parent = SurfaceKey {
            client: 1,
            object: 4,
        };
        let replacement = SurfaceKey {
            client: 1,
            object: 5,
        };
        let dialog = SurfaceKey {
            client: 2,
            object: 6,
        };
        let manager = PortalManagerIdentity {
            client: 2,
            object: 20,
            generation: 1,
        };
        let replacement_manager = PortalManagerIdentity {
            generation: 2,
            ..manager
        };
        let subscription = runtime.subscribe_keyboard(2).unwrap();
        let (deliveries, stop) = subscription.split();
        runtime.commit(parent, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(replacement, surface([4, 5, 6, 0])).unwrap();
        runtime.commit(dialog, surface([7, 8, 9, 0])).unwrap();
        runtime
            .export_foreign_toplevel(parent, "portal-handle".to_string())
            .unwrap();

        assert_eq!(
            runtime.set_portal_parent(dialog, "portal-handle", manager, 1),
            Ok(Some(parent))
        );
        assert_eq!(runtime.effective_toplevel_parent(dialog), Some(parent));
        assert!(!runtime
            .dismiss_portal_dialog(dialog, replacement_manager)
            .unwrap());
        assert!(runtime.dismiss_portal_dialog(dialog, manager).unwrap());
        assert_eq!(runtime.effective_toplevel_parent(dialog), None);

        assert_eq!(
            runtime.set_portal_parent(dialog, "portal-handle", manager, 2),
            Ok(Some(parent))
        );
        assert_eq!(
            runtime.set_local_parent(dialog, Some(replacement)),
            Ok(Some(replacement))
        );
        assert!(runtime.dismiss_portal_dialog(dialog, manager).unwrap());
        assert_eq!(runtime.effective_toplevel_parent(dialog), Some(replacement));

        assert_eq!(
            runtime.set_portal_parent(dialog, "portal-handle", manager, 3),
            Ok(Some(parent))
        );
        while deliveries.try_recv().is_ok() {}
        runtime.destroy_foreign_export("portal-handle");
        assert_eq!(runtime.effective_toplevel_parent(dialog), None);
        assert!(matches!(
            deliveries.recv().unwrap(),
            KeyboardDelivery::PortalDialogsStandalone(notices)
                if notices == vec![PortalDialogNotice {
                    manager,
                    surface: dialog.object,
                    revision: 3,
                }]
        ));
        assert_eq!(
            runtime.set_portal_parent(dialog, "missing", manager, 4),
            Ok(None)
        );
        runtime
            .export_foreign_toplevel(parent, "replacement-handle".to_string())
            .unwrap();
        assert_eq!(
            runtime.set_portal_parent(dialog, "replacement-handle", manager, 5),
            Ok(Some(parent))
        );
        runtime.destroy_portal_manager(manager).unwrap();
        assert_eq!(runtime.effective_toplevel_parent(dialog), None);
        assert_eq!(runtime.scene.portal_modal(), None);
        assert!(runtime
            .layout_snapshot()
            .get(&dialog)
            .is_some_and(|view| view.visible));
        stop.stop();
        runtime.unsubscribe_keyboard(2);
    }

    #[test]
    fn portal_dialogs_float_center_capture_input_and_reveal_in_order() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-portal-modal-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let width = 240;
        let height = 180;
        let framebuffer =
            Framebuffer::test_file(&cleanup.0, width, height, width.saturating_mul(4)).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let parent = SurfaceKey {
            client: 1,
            object: 4,
        };
        let neighbour = SurfaceKey {
            client: 1,
            object: 5,
        };
        let first = SurfaceKey {
            client: 2,
            object: 6,
        };
        let second = SurfaceKey {
            client: 2,
            object: 7,
        };
        let manager = PortalManagerIdentity {
            client: 2,
            object: 20,
            generation: 1,
        };
        for (key, pixel) in [
            (parent, [1, 2, 3, 0]),
            (neighbour, [4, 5, 6, 0]),
            (first, [7, 8, 9, 0]),
            (second, [10, 11, 12, 0]),
        ] {
            runtime.commit(key, surface(pixel)).unwrap();
        }
        let tiled_parent_width = runtime.layout_snapshot().get(&parent).unwrap().rect.width;
        runtime
            .export_foreign_toplevel(parent, "modal-parent".to_string())
            .unwrap();
        let underlying_focus = runtime.scene.focused();

        assert_eq!(
            runtime.set_portal_parent(first, "modal-parent", manager, 1),
            Ok(Some(parent))
        );
        assert_eq!(runtime.scene.focused(), underlying_focus);
        assert_eq!(runtime.scene.portal_modal(), Some(first));
        let layout = runtime.layout_snapshot();
        let first_view = layout.get(&first).unwrap();
        assert_eq!(first_view.rect.x, width / 8);
        assert_eq!(first_view.rect.width, width.saturating_mul(3) / 4);
        assert!(first_view.visible && first_view.activated && !first_view.fullscreen);
        assert!(layout
            .get(&parent)
            .is_some_and(|view| view.visible && !view.activated));
        assert!(layout.get(&parent).unwrap().rect.width > tiled_parent_width);
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));

        runtime
            .pointer_frame(
                1,
                1,
                i32::try_from(crate::bar::BAR_HEIGHT.saturating_add(1)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(runtime.pointer_snapshot().focus, None);
        let dialog_rect = first_view.rect;
        runtime
            .pointer_frame(
                2,
                i32::try_from(dialog_rect.x).unwrap().saturating_sub(1),
                i32::try_from(dialog_rect.y)
                    .unwrap()
                    .saturating_sub(i32::try_from(crate::bar::BAR_HEIGHT).unwrap())
                    .saturating_sub(1),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert_eq!(
            runtime
                .pointer_snapshot()
                .focus
                .map(|target| target.surface),
            Some(first)
        );

        assert_eq!(
            runtime.set_portal_parent(second, "missing", manager, 2),
            Ok(None)
        );
        let layout = runtime.layout_snapshot();
        assert!(layout
            .get(&first)
            .is_some_and(|view| !view.visible && !view.activated));
        assert!(layout
            .get(&second)
            .is_some_and(|view| view.visible && view.activated));
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));

        runtime.unmap(second).unwrap();
        assert_eq!(runtime.scene.portal_modal(), Some(first));
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
        runtime.commit(second, surface([10, 11, 12, 0])).unwrap();
        assert_eq!(runtime.scene.portal_modal(), Some(second));
        assert_eq!(runtime.keyboard_snapshot().focus, Some(second));
        assert!(runtime.dismiss_portal_dialog(second, manager).unwrap());
        assert_eq!(runtime.scene.portal_modal(), Some(first));
        assert_eq!(runtime.keyboard_snapshot().focus, Some(first));
        assert_eq!(
            runtime.set_local_parent(first, Some(neighbour)),
            Ok(Some(neighbour))
        );
        assert!(runtime.dismiss_portal_dialog(first, manager).unwrap());
        assert_eq!(runtime.scene.portal_modal(), None);
        assert_eq!(runtime.effective_toplevel_parent(first), Some(neighbour));
        assert!(runtime
            .layout_snapshot()
            .get(&first)
            .is_some_and(|view| { view.visible && view.activated && view.rect != dialog_rect }));
    }

    #[test]
    fn a_portal_dialog_inherits_a_floating_portal_parents_workspace() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-portal-floating-parent-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 100, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let parent = SurfaceKey {
            client: 2,
            object: 6,
        };
        let child = SurfaceKey {
            client: 2,
            object: 7,
        };
        let manager = PortalManagerIdentity {
            client: 2,
            object: 20,
            generation: 1,
        };

        runtime.command(Command::SwitchWorkspace(2)).unwrap();
        runtime.commit(parent, surface([1, 2, 3, 0])).unwrap();
        assert_eq!(
            runtime.set_portal_parent(parent, "missing", manager, 1),
            Ok(None)
        );
        runtime
            .export_foreign_toplevel(parent, "floating-parent".to_string())
            .unwrap();
        runtime.command(Command::SwitchWorkspace(1)).unwrap();
        runtime.commit(child, surface([4, 5, 6, 0])).unwrap();

        assert_eq!(
            runtime.set_portal_parent(child, "floating-parent", manager, 2),
            Ok(Some(parent))
        );
        assert_eq!(runtime.scene.portal_modal(), None);
        runtime.command(Command::SwitchWorkspace(2)).unwrap();
        assert_eq!(runtime.scene.portal_modal(), Some(child));
        assert_eq!(runtime.keyboard_snapshot().focus, Some(child));
    }

    #[test]
    fn an_ordinary_child_follows_a_floating_portal_parent_workspace() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-portal-ordinary-child-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 120, 100, 120 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let parent = SurfaceKey {
            client: 2,
            object: 6,
        };
        let child = SurfaceKey {
            client: 2,
            object: 7,
        };
        let manager = PortalManagerIdentity {
            client: 2,
            object: 20,
            generation: 1,
        };

        runtime.command(Command::SwitchWorkspace(2)).unwrap();
        runtime.commit(parent, surface([1, 2, 3, 0])).unwrap();
        assert_eq!(
            runtime.set_portal_parent(parent, "missing", manager, 1),
            Ok(None)
        );
        runtime.command(Command::SwitchWorkspace(1)).unwrap();
        runtime.commit(child, surface([4, 5, 6, 0])).unwrap();

        assert_eq!(
            runtime.set_local_parent(child, Some(parent)),
            Ok(Some(parent))
        );
        assert!(runtime.scene.toplevels_share_workspace(child, parent));
        assert!(runtime
            .layout_snapshot()
            .get(&child)
            .is_some_and(|view| !view.visible));
        runtime.command(Command::SwitchWorkspace(2)).unwrap();
        assert!(runtime
            .layout_snapshot()
            .get(&child)
            .is_some_and(|view| view.visible));
        assert_eq!(runtime.scene.portal_modal(), Some(parent));
    }

    #[test]
    fn portal_modal_releases_an_application_grab_without_new_gestures() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-portal-grab-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let width = 120;
        let height = crate::scene::least_output_height(8);
        let framebuffer =
            Framebuffer::test_file(&cleanup.0, width, height, width.saturating_mul(4)).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime
            .subscribe_input_with_activity(
                1,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap();
        let (events, stop) = subscription.split();
        let application = SurfaceKey {
            client: 1,
            object: 4,
        };
        let dialog = SurfaceKey {
            client: 2,
            object: 6,
        };
        let manager = PortalManagerIdentity {
            client: 2,
            object: 20,
            generation: 1,
        };
        runtime.commit(application, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(dialog, surface([4, 5, 6, 0])).unwrap();
        let rect = runtime.layout_snapshot().get(&application).unwrap().rect;
        // The parent's centre, which the dialog centred over it will cover.
        runtime
            .pointer_frame(
                1,
                i32::try_from(rect.x.saturating_add(rect.width / 2)).unwrap(),
                i32::try_from(rect.y.saturating_add(rect.height / 2)).unwrap(),
                &[],
                PointerScroll::default(),
            )
            .unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Enter { target }] if target.surface == application
        ));
        let press = PointerButtonInput {
            time: 2,
            button: 272,
            state: PointerButtonState::Pressed,
        };
        runtime
            .pointer_frame(2, 0, 0, &[press], PointerScroll::default())
            .unwrap();
        assert!(matches!(
            recv_pointer(&events).events.as_slice(),
            [PointerEvent::Button { input, .. }] if *input == press
        ));

        runtime
            .export_foreign_toplevel(application, "portal-grab-parent".to_string())
            .unwrap();
        assert_eq!(
            runtime.set_portal_parent(dialog, "portal-grab-parent", manager, 1),
            Ok(Some(application))
        );
        assert!(events.try_recv().is_err());
        let blocked_press = PointerButtonInput {
            time: 3,
            button: 273,
            state: PointerButtonState::Pressed,
        };
        runtime
            .pointer_frame(
                3,
                0,
                0,
                &[blocked_press],
                PointerScroll {
                    vertical: 1,
                    horizontal: 0,
                },
            )
            .unwrap();
        assert!(events.try_recv().is_err());

        let release = PointerButtonInput {
            time: 4,
            button: 272,
            state: PointerButtonState::Released,
        };
        runtime
            .pointer_frame(4, 0, 0, &[release], PointerScroll::default())
            .unwrap();
        assert_eq!(
            recv_pointer(&events).events,
            vec![
                PointerEvent::Button {
                    surface: application,
                    input: release,
                },
                PointerEvent::Leave {
                    surface: application,
                },
            ]
        );
        assert_eq!(
            runtime
                .pointer_snapshot()
                .focus
                .map(|target| target.surface),
            Some(dialog)
        );

        stop.stop();
        runtime.unsubscribe_keyboard(1);
    }

    #[test]
    fn unmapping_a_portal_parent_reports_the_dialog_standalone() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-portal-unmap-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let parent = SurfaceKey {
            client: 1,
            object: 4,
        };
        let dialog = SurfaceKey {
            client: 2,
            object: 6,
        };
        let manager = PortalManagerIdentity {
            client: 2,
            object: 20,
            generation: 1,
        };
        let subscription = runtime.subscribe_keyboard(2).unwrap();
        let (deliveries, stop) = subscription.split();
        runtime.commit(parent, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(dialog, surface([4, 5, 6, 0])).unwrap();
        runtime
            .export_foreign_toplevel(parent, "portal-handle".to_string())
            .unwrap();
        assert_eq!(
            runtime.set_portal_parent(dialog, "portal-handle", manager, 7),
            Ok(Some(parent))
        );
        while deliveries.try_recv().is_ok() {}

        runtime.unmap(parent).unwrap();
        assert_eq!(runtime.effective_toplevel_parent(dialog), None);
        assert!(matches!(
            deliveries.recv().unwrap(),
            KeyboardDelivery::PortalDialogsStandalone(notices)
                if notices == vec![PortalDialogNotice {
                    manager,
                    surface: dialog.object,
                    revision: 7,
                }]
        ));
        runtime.destroy_foreign_export("portal-handle");
        assert!(deliveries.try_recv().is_err());
        stop.stop();
        runtime.unsubscribe_keyboard(2);
    }

    #[test]
    fn departing_portal_parent_client_reports_the_dialog_standalone() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-portal-parent-departure-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let parent = SurfaceKey {
            client: 1,
            object: 4,
        };
        let dialog = SurfaceKey {
            client: 2,
            object: 6,
        };
        let manager = PortalManagerIdentity {
            client: 2,
            object: 20,
            generation: 1,
        };
        let subscription = runtime.subscribe_keyboard(2).unwrap();
        let (deliveries, stop) = subscription.split();
        runtime.commit(parent, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(dialog, surface([4, 5, 6, 0])).unwrap();
        runtime
            .export_foreign_toplevel(parent, "portal-handle".to_string())
            .unwrap();
        assert_eq!(
            runtime.set_portal_parent(dialog, "portal-handle", manager, 9),
            Ok(Some(parent))
        );
        while deliveries.try_recv().is_ok() {}

        runtime.remove_client(parent.client).unwrap();
        assert_eq!(runtime.effective_toplevel_parent(dialog), None);
        assert!(matches!(
            deliveries.recv().unwrap(),
            KeyboardDelivery::PortalDialogsStandalone(notices)
                if notices == vec![PortalDialogNotice {
                    manager,
                    surface: dialog.object,
                    revision: 9,
                }]
        ));
        assert!(deliveries.try_recv().is_err());
        stop.stop();
        runtime.unsubscribe_keyboard(2);
    }

    #[test]
    fn parented_mapping_and_reparenting_leave_fullscreen_before_focusing_child() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-parent-fullscreen-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let parent = SurfaceKey {
            client: 2,
            object: 20,
        };
        let child = SurfaceKey {
            client: 1,
            object: 10,
        };

        runtime.commit(parent, surface([1, 2, 3, 0])).unwrap();
        runtime.command(Command::ToggleFullscreen).unwrap();
        assert_eq!(
            runtime.set_local_parent(child, Some(parent)),
            Ok(Some(parent))
        );
        runtime.commit(child, surface([4, 5, 6, 0])).unwrap();
        assert_eq!(runtime.keyboard_target(), Some(child));
        let layout = runtime.layout_snapshot();
        assert!(layout
            .get(&parent)
            .is_some_and(|view| view.visible && !view.fullscreen));
        assert!(layout
            .get(&child)
            .is_some_and(|view| view.visible && view.activated && !view.fullscreen));
        runtime.scene.layout().check_invariants().unwrap();

        assert_eq!(runtime.set_local_parent(child, None), Ok(None));
        runtime.focus_surface(parent).unwrap();
        runtime.command(Command::ToggleFullscreen).unwrap();
        assert_eq!(
            runtime.set_local_parent(child, Some(parent)),
            Ok(Some(parent))
        );
        assert_eq!(runtime.keyboard_target(), Some(child));
        let layout = runtime.layout_snapshot();
        assert!(layout
            .get(&parent)
            .is_some_and(|view| view.visible && !view.fullscreen));
        assert!(layout
            .get(&child)
            .is_some_and(|view| view.visible && view.activated && !view.fullscreen));
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn reverse_order_parent_chain_moves_to_one_workspace() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-parent-chain-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        // BTree order visits child before parent, the adverse order for a
        // one-pass repair after the grandparent moves.
        let child = SurfaceKey {
            client: 1,
            object: 10,
        };
        let parent = SurfaceKey {
            client: 2,
            object: 20,
        };
        let grandparent = SurfaceKey {
            client: 3,
            object: 30,
        };

        runtime.commit(child, surface([1, 2, 3, 0])).unwrap();
        runtime.commit(parent, surface([4, 5, 6, 0])).unwrap();
        runtime.commit(grandparent, surface([7, 8, 9, 0])).unwrap();
        assert_eq!(
            runtime.set_local_parent(child, Some(parent)),
            Ok(Some(parent))
        );
        assert_eq!(
            runtime.set_local_parent(parent, Some(grandparent)),
            Ok(Some(grandparent))
        );

        runtime.focus_surface(grandparent).unwrap();
        runtime.command(Command::MoveToWorkspace(2)).unwrap();
        assert_eq!(runtime.scene.layout().workspace_of(child), Some(2));
        assert_eq!(runtime.scene.layout().workspace_of(parent), Some(2));
        assert_eq!(runtime.scene.layout().workspace_of(grandparent), Some(2));
        runtime.scene.layout().check_invariants().unwrap();
    }

    #[test]
    fn a_foreign_export_dies_with_its_surface_or_owning_client() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-foreign-lifetime-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe_keyboard(2).unwrap();
        let (deliveries, stop) = subscription.split();
        let first = ForeignImportIdentity {
            client: 2,
            object: 9,
            generation: 1,
        };
        let second = ForeignImportIdentity {
            client: 2,
            object: 10,
            generation: 2,
        };
        let first_parent = SurfaceKey {
            client: 1,
            object: 5,
        };
        let second_parent = SurfaceKey {
            client: 1,
            object: 6,
        };

        runtime
            .export_foreign_toplevel(first_parent, "first".to_string())
            .unwrap();
        assert!(runtime.import_foreign_toplevel(first, "first").unwrap());
        runtime.remove(first_parent).unwrap();
        assert!(matches!(
            deliveries.recv().unwrap(),
            KeyboardDelivery::ForeignDestroyed(delivery) if delivery == vec![first]
        ));

        runtime
            .export_foreign_toplevel(second_parent, "second".to_string())
            .unwrap();
        assert!(runtime.import_foreign_toplevel(second, "second").unwrap());
        runtime.remove_client(1).unwrap();
        assert!(matches!(
            deliveries.recv().unwrap(),
            KeyboardDelivery::ForeignDestroyed(delivery) if delivery == vec![second]
        ));
        stop.stop();
        runtime.unsubscribe_keyboard(2);
    }

    #[test]
    fn revoking_a_saturated_foreign_export_uses_one_bounded_delivery() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-foreign-batch-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe_keyboard(2).unwrap();
        let (deliveries, stop) = subscription.split();
        let parent = SurfaceKey {
            client: 1,
            object: 5,
        };
        runtime
            .export_foreign_toplevel(parent, "saturated".to_string())
            .unwrap();
        let identities: Vec<ForeignImportIdentity> = (0..512)
            .map(|offset| ForeignImportIdentity {
                client: 2,
                object: 100 + offset,
                generation: u64::from(offset),
            })
            .collect();
        for identity in &identities {
            assert!(runtime
                .import_foreign_toplevel(*identity, "saturated")
                .unwrap());
        }

        runtime.destroy_foreign_export("saturated");
        assert!(matches!(
            deliveries.recv().unwrap(),
            KeyboardDelivery::ForeignDestroyed(delivery) if delivery == identities
        ));
        assert!(matches!(deliveries.try_recv(), Err(TryRecvError::Empty)));
        stop.stop();
        runtime.unsubscribe_keyboard(2);
    }

    #[test]
    fn keyboard_stop_closes_its_receiver_without_runtime_cleanup() {
        let path = std::env::temp_dir().join(format!(
            "td-runtime-keyboard-stop-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let cleanup = Cleanup(path);
        let framebuffer = Framebuffer::test_file(&cleanup.0, 8, 8, 8 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let subscription = runtime.subscribe_keyboard(6).unwrap();
        let (events, stop) = subscription.split();
        stop.stop();
        assert!(stop.is_stopped());
        assert!(events.recv().is_err());
        runtime.unsubscribe_keyboard(6);
    }
    #[test]
    fn attention_retries_readiness_when_the_app_finished_behind_the_trusted_screen() {
        let cleanup = Cleanup(std::env::temp_dir().join(format!(
            "td-attention-readiness-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )));
        let mut runtime = Runtime::new(Framebuffer::test_file(&cleanup.0, 800, 600, 3200).unwrap());
        let (wake, ready) = mpsc::sync_channel(1);
        runtime
            .watch_application(
                "org.mozilla.firefox".to_string(),
                APPLICATION_CONTENT_RGBS,
                wake,
            )
            .unwrap();
        runtime.enable_attention(true);
        let origin = crate::input::test_origin();
        runtime.attention(&origin, true).unwrap();
        let key = SurfaceKey {
            client: 7,
            object: 11,
        };
        lend_application_resources(&mut runtime, key.client);
        runtime
            .set_application_id(key, "org.mozilla.firefox")
            .unwrap();
        runtime
            .apply_commit(key, Some(application_content_surface()), None, None)
            .unwrap();
        assert_eq!(ready.try_recv(), Err(TryRecvError::Empty));
        // Query colors actually present on the private screen, so removing
        // the explicit guard would expose its pixels to this observer.
        let background = [0x18, 0x20, 0x28];
        assert_eq!(
            crate::output::surface_rgb_pixel_counts(
                runtime.backend.completed().unwrap(),
                &mut runtime.comparison,
                &runtime.scene,
                key,
                [background; 2],
            )
            .unwrap(),
            [0; 2]
        );
        runtime.attention(&origin, false).unwrap();
        let evidence = ready.try_recv().unwrap();
        assert_eq!(evidence.content_pixels, [5_000; 2]);
        assert_eq!(evidence.app_id, "org.mozilla.firefox");
    }

    #[test]
    fn suspend_receipt_requires_a_lock_frame_after_attention_closes() {
        let root = crate::temp_dir::TempDir::new("suspend-frame").unwrap();
        let path = root.path().join("frame");
        let mut runtime = Runtime::new(Framebuffer::test_file(&path, 800, 600, 3200).unwrap());
        let origin = crate::input::test_origin();
        assert!(runtime.suspend_presentation().is_err());
        runtime.enable_attention(true);
        assert!(runtime.suspend_presentation().is_err());
        runtime.attention(&origin, true).unwrap();
        runtime.drain_attention(&origin).unwrap();
        runtime.lock_session(&origin).unwrap();
        assert!(runtime.suspend_presentation().unwrap().is_none());
        runtime.attention(&origin, false).unwrap();
        assert!(runtime.suspend_presentation().unwrap().unwrap().on_glass());
        assert!(runtime.session_locked());
    }

    #[test]
    fn trusted_prompt_receipt_requires_complete_private_presentation() {
        use crate::authority::consent::{Operation, Request, Role};
        let cleanup = Cleanup(std::env::temp_dir().join(format!(
            "td-trusted-prompt-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )));
        let mut runtime = Runtime::new(Framebuffer::test_file(&cleanup.0, 800, 600, 3200).unwrap());
        let origin = crate::input::test_origin();
        let request = Request::new(
            [1; 32],
            1000,
            Operation::Unlock {
                role: Role::Primary,
            },
        )
        .unwrap();
        assert!(runtime
            .present_attention_request(&origin, request.clone())
            .is_err());
        runtime.enable_attention(true);
        runtime.attention(&origin, true).unwrap();
        let inert = std::fs::read(&cleanup.0).unwrap();
        let mut public = vec![0; inert.len()];
        runtime.scene.render(&mut public, 800, 600, 3200);
        runtime.begin_compound_commit().unwrap();
        assert!(runtime
            .present_attention_request(&origin, request.clone())
            .is_err());
        runtime.finish_compound_commit().unwrap();
        assert!(runtime.scene.attention_request().is_none());

        let receipt = runtime
            .present_attention_request(&origin, request.clone())
            .unwrap();
        assert_eq!(receipt.into_request(), request);
        let presented = std::fs::read(&cleanup.0).unwrap();
        assert_ne!(presented, inert);
        let mut capture = vec![0; inert.len()];
        runtime.scene.render(&mut capture, 800, 600, 3200);
        assert_eq!(capture, public);
        assert!(runtime
            .present_attention_request(&origin, request.clone())
            .is_err());
        assert_eq!(std::fs::read(&cleanup.0).unwrap(), presented);
        runtime.drain_attention(&origin).unwrap();
        assert!(runtime.scene.attention_request().is_none());
        assert!(runtime
            .present_attention_request(&origin, request.clone())
            .is_err());
        runtime.attention(&origin, false).unwrap();
        runtime.attention(&origin, true).unwrap();
        runtime.fail_next_repaint();
        assert!(runtime
            .present_attention_request(&origin, request.clone())
            .is_err());
        assert_eq!(runtime.last_submission(), None);
        assert!(runtime.scene.attention_visible());
        assert!(runtime.scene.attention_request().is_none());
        assert!(runtime.present_attention_request(&origin, request).is_err());
        runtime.flush_paint().unwrap();
        assert_eq!(std::fs::read(&cleanup.0).unwrap(), inert);
    }

    #[test]
    fn repeated_entry_and_failed_close_cannot_reopen_a_prompt_slot() {
        use crate::authority::consent::{Operation, Request, Role};
        for fail_prompt in [false, true] {
            let cleanup = Cleanup(std::env::temp_dir().join(format!(
                "td-prompt-slot-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            )));
            let mut runtime =
                Runtime::new(Framebuffer::test_file(&cleanup.0, 800, 600, 3200).unwrap());
            let origin = crate::input::test_origin();
            let request = Request::new(
                [1; 32],
                1000,
                Operation::Unlock {
                    role: Role::Primary,
                },
            )
            .unwrap();
            runtime.enable_attention(true);
            runtime.attention(&origin, true).unwrap();
            if fail_prompt {
                runtime.fail_next_repaint();
            }
            assert_eq!(
                runtime
                    .present_attention_request(&origin, request.clone())
                    .is_err(),
                fail_prompt
            );
            runtime.attention(&origin, true).unwrap();
            assert!(runtime
                .present_attention_request(&origin, request.clone())
                .is_err());
            runtime.fail_next_repaint();
            assert!(runtime.attention(&origin, false).is_err());
            assert!(runtime
                .present_attention_request(&origin, request.clone())
                .is_err());
            runtime.attention(&origin, false).unwrap();
            runtime.attention(&origin, true).unwrap();
            assert!(runtime.present_attention_request(&origin, request).is_ok());
        }
    }

    #[test]
    fn attention_repaints_private_pixels_after_focus_or_output_failure() {
        for closing in [false, true] {
            for fail_write in [false, true] {
                let cleanup = Cleanup(std::env::temp_dir().join(format!(
                    "td-attention-recovery-{}-{}",
                    std::process::id(),
                    SEQ.fetch_add(1, Ordering::Relaxed)
                )));
                let mut runtime =
                    Runtime::new(Framebuffer::test_file(&cleanup.0, 240, 120, 960).unwrap());
                let key = SurfaceKey {
                    client: 1,
                    object: 1,
                };
                runtime.commit(key, surface([1, 2, 3, 0])).unwrap();
                let rect = runtime.layout_snapshot().get(&key).unwrap().rect;
                runtime
                    .pointer_frame(
                        1,
                        i32::try_from(rect.x + 4).unwrap(),
                        i32::try_from(rect.y + 4).unwrap(),
                        &[],
                        PointerScroll::default(),
                    )
                    .unwrap();
                assert!(runtime.pointer_snapshot().focus.is_some());
                runtime.enable_attention(true);
                let origin = crate::input::test_origin();
                runtime.attention(&origin, true).unwrap();
                if closing {
                    runtime.drain_attention(&origin).unwrap();
                }
                let private = std::fs::read(&cleanup.0).unwrap();
                if !closing {
                    runtime.attention(&origin, false).unwrap();
                }
                if fail_write {
                    runtime.framebuffer_for_test().fail_next_write();
                } else {
                    runtime.exhaust_pointer_revision();
                }
                let error = runtime.attention(&origin, !closing).unwrap_err();
                assert!(runtime.scene.attention_visible());
                assert!(
                    std::fs::read(&cleanup.0).unwrap() == private,
                    "closing={closing} fail_write={fail_write}: {error}"
                );
                assert_eq!(runtime.scene.attention_draining(), closing);
                assert!(runtime.keyboard_snapshot().focus.is_none());
            }
        }
    }

    #[test]
    fn attention_cutoff_is_sampled_after_the_ordinary_frame_is_written() {
        let cleanup = Cleanup(std::env::temp_dir().join(format!(
            "td-attention-clock-order-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )));
        let mut runtime = Runtime::new(Framebuffer::test_file(&cleanup.0, 240, 120, 960).unwrap());
        runtime.enable_attention(true);
        let origin = crate::input::test_origin();
        runtime.attention(&origin, true).unwrap();
        let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let saved = std::sync::Arc::clone(&observed);
        runtime.framebuffer_for_test().after_next_write(move || {
            // Separate the observations even on a coarse host clock.
            std::thread::sleep(std::time::Duration::from_millis(2));
            *saved.lock().unwrap() = Some(crate::sys::monotonic_time().unwrap());
        });
        let cutoff = runtime.attention(&origin, false).unwrap();
        let after_write = observed.lock().unwrap().unwrap();
        assert!(
            cutoff >= after_write,
            "cutoff preceded ordinary frame publication"
        );
    }

    /// An 800x600 output that keeps a copy of every frame it is handed.
    struct Recorded {
        frame: Vec<u8>,
        frames: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl OutputBackend for Recorded {
        fn output(&self) -> Output {
            Output {
                id: crate::output::OutputId::FIRST,
                dimensions: crate::output::OutputDimensions {
                    width: 800,
                    height: 600,
                },
                scale: crate::output::OutputScale::ONE,
                transform: crate::output::OutputTransform::Normal,
            }
        }
        fn supported_formats(&self) -> &[crate::output::Fourcc] {
            &[crate::output::DRM_FORMAT_XRGB8888]
        }
        fn begin_frame(&mut self, _: Damage) -> Result<crate::output::FrameTarget<'_>, String> {
            Ok(crate::output::FrameTarget {
                pixels: &mut self.frame,
                width: 800,
                height: 600,
                stride: 3200,
            })
        }
        fn target_stride(&self) -> usize {
            3200
        }
        fn completed(&self) -> Option<crate::output::FrameView<'_>> {
            None
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
        fn present(&mut self) -> Result<Submission, String> {
            self.frames.lock().unwrap().push(self.frame.clone());
            Ok(Submission::Presented)
        }
        fn frame_presented(&mut self, _: FrameId) -> Result<(), String> {
            Err("this backend queues nothing".into())
        }
        fn recover_stalled_frame(&mut self, _: FrameId) -> Result<(), String> {
            Err("this backend queues nothing".into())
        }
    }

    static DESKTOP_ALLOWANCE: crate::allocation::Alloc = crate::allocation::Alloc::UNLIMITED;

    fn recorded(paired: bool) -> (Runtime, Arc<Mutex<Vec<Vec<u8>>>>) {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut runtime = Runtime::new(Recorded {
            frame: vec![0; 3200 * 600],
            frames: Arc::clone(&frames),
        });
        runtime.enable_attention(paired);
        (runtime, frames)
    }

    /// Root's `9a` for `state`, as the worker keeps it.
    fn login(state: &[u8]) -> crate::authority::Login {
        let login = crate::authority::Login::default();
        login
            .answer(&[&[0x9a][..], state, b"\x06tester\x09td-laptop\x00\x00\x00"].concat())
            .unwrap();
        login
    }

    fn lock_surface(answer: Option<&crate::authority::Answer>) -> Vec<u8> {
        let mut frame = vec![0; 3200 * 600];
        crate::attention::paint_lock(
            &mut frame,
            800,
            600,
            3200,
            &crate::attention::lock_rows(answer),
        );
        frame
    }

    fn ordinary() -> Vec<u8> {
        let mut frame = vec![0; 3200 * 600];
        Scene::new().render(&mut frame, 800, 600, 3200);
        frame
    }

    /// The generation's first paint decides the lock, so the first frame
    /// the output is ever handed is the lock surface where root's `1a`
    /// answer is enrolled or unavailable, for every cause: no frame of the
    /// desktop precedes it. Unenrolled, which is also how root answers on
    /// the live medium, starts unlocked; so does the paired profile with
    /// no answer, and the direct development profile, which has no
    /// authority, whatever it were given. There is one first paint.
    #[test]
    fn the_first_frame_is_the_lock_surface_where_root_answers_enrolled_or_unavailable() {
        let states: &[(&[u8], bool)] = &[
            (&[1, 1, 7, 7, 7, 7], true),
            (&[1, 2, 7, 7, 7, 7, 8, 8, 8, 8], true),
            (&[2, 0x0a], true),
            (&[2, 0x0b], true),
            (&[2, 0x0c], true),
            (&[2, 0x0d], true),
            (&[0], false),
        ];
        for (state, locks) in states {
            let answer = login(state).current().unwrap();
            assert_eq!(answer.locks(), *locks);
            let (mut runtime, frames) = recorded(true);
            runtime.first_paint(Some(&answer), None).unwrap();
            assert_eq!(runtime.session_locked(), *locks, "{state:02x?}");
            let expected = if *locks {
                lock_surface(Some(&answer))
            } else {
                ordinary()
            };
            let frames = frames.lock().unwrap();
            assert_eq!(frames.len(), 1, "{state:02x?}");
            assert!(frames[0] == expected, "{state:02x?}");
            assert_eq!(runtime.paints, 1);
            drop(frames);
            assert!(runtime.first_paint(Some(&answer), None).is_err());
            assert_eq!(runtime.session_locked(), *locks);
        }
        let handle = login(&[1, 1, 7, 7, 7, 7]);
        let enrolled = handle.current().unwrap();
        for (paired, answer, handle) in [
            (true, None, None),
            (false, None, None),
            (false, Some(&enrolled), Some(&handle)),
        ] {
            let (mut runtime, frames) = recorded(paired);
            runtime.first_paint(answer, handle).unwrap();
            assert!(!runtime.session_locked());
            assert!(*frames.lock().unwrap() == [ordinary()]);
        }
    }

    /// A connect-time answer whose admission byte is `01` paints the
    /// session first, whatever its state (td-install/ENCRYPTION.md,
    /// "Verified account handoff"); the rows still follow the answer, and
    /// the live lock still works.
    #[test]
    fn an_admitted_generation_paints_the_session_first() {
        for state in [
            &[1, 1, 7, 7, 7, 7][..],
            &[2, 0x0b],
            &[2, 0x0c],
            &[2, 0x0d],
            &[0],
        ] {
            let login = crate::authority::Login::default();
            login
                .answer(&[&[0x9a][..], state, b"\x06tester\x09td-laptop\x00\x01\x00"].concat())
                .unwrap();
            let answer = login.current().unwrap();
            assert!(answer.admitted());
            let (mut runtime, frames) = recorded(true);
            runtime.first_paint(Some(&answer), Some(&login)).unwrap();
            assert!(!runtime.session_locked(), "{state:02x?}");
            assert!(*frames.lock().unwrap() == [ordinary()], "{state:02x?}");
        }
    }

    #[test]
    fn viewer_navigates_an_empty_workspace_behind_the_lock() {
        use crate::desktop_wire::{Reply, Request};
        let (mut rt, frames) = recorded(true);
        let enrolled = login(&[1, 1, 7, 7, 7, 7]).current().unwrap();
        rt.first_paint(Some(&enrolled), None).unwrap();
        assert!(rt.attach_desktop());
        let empty = rt.desktop_image().unwrap().unwrap().pixels;
        let tap = |rt: &mut Runtime, code| {
            for down in [true, false] {
                assert_eq!(
                    rt.desktop_input(&DESKTOP_ALLOWANCE, Request::Key { code, down })
                        .unwrap(),
                    Reply::Applied
                );
            }
        };
        tap(&mut rt, 66);
        assert_ne!(rt.desktop_image().unwrap().unwrap().pixels, empty);
        tap(&mut rt, 3);
        assert_eq!(rt.control_snapshot().active_workspace, 2);
        assert!(rt.desktop.launcher.is_none());
        tap(&mut rt, 66);
        rt.protect_desktop().unwrap();
        assert!(rt.desktop.launcher.is_none());
        assert_eq!(
            rt.desktop_input(
                &DESKTOP_ALLOWANCE,
                Request::Key {
                    code: 66,
                    down: true
                }
            )
            .unwrap(),
            Reply::Unavailable
        );
        rt.detach_desktop().unwrap();
        let lock = lock_surface(Some(&enrolled));
        assert!(frames.lock().unwrap().iter().all(|frame| frame == &lock));
    }

    #[test]
    fn remote_launcher_refusal_preserves_held_input_and_revision() {
        let (mut rt, _) = recorded(true);
        rt.first_paint(None, None).unwrap();
        assert!(rt.attach_desktop());
        rt.desktop_key(30, true).unwrap();
        rt.desktop_pointer_buttons(1, PointerScroll::default())
            .unwrap();
        let keys = rt.desktop.remote_keys;
        let revision = rt.vm_revision;
        assert!(rt
            .desktop_input(
                &crate::allocation::Alloc::new(0),
                crate::desktop_wire::Request::Key {
                    code: 66,
                    down: true
                }
            )
            .is_err());
        assert_eq!(rt.desktop.remote_keys, keys);
        assert_eq!(rt.desktop.buttons, 1);
        assert_eq!(rt.desktop.menu_buttons, 0);
        assert!(rt.desktop.launcher.is_none());
        assert_eq!(rt.vm_revision, revision);

        rt.open_desktop_menu(&crate::allocation::Alloc::new(1))
            .unwrap();
        assert!(rt.desktop.launcher.is_some());
        assert_eq!(rt.desktop.remote_keys, [0; 4]);
        assert_eq!(rt.desktop.buttons, 0);
        assert_eq!(rt.desktop.menu_buttons, 1);
        assert_eq!(rt.vm_revision, revision + 1);
    }

    #[test]
    fn viewer_click_opens_the_remote_launcher_only_on_a_free_left_press() {
        use crate::desktop_wire::{Position, Reply, Request};
        let (mut rt, frames) = recorded(true);
        let enrolled = login(&[1, 1, 7, 7, 7, 7]).current().unwrap();
        rt.first_paint(Some(&enrolled), None).unwrap();
        let key = SurfaceKey {
            client: 1,
            object: 10,
        };
        rt.commit(key, surface([9, 8, 7, 0])).unwrap();
        assert!(rt.attach_desktop());
        let native = rt.desktop_image().unwrap().unwrap().output;
        let image = rt
            .desktop_frame(
                &crate::allocation::Alloc::new(usize::MAX),
                &mut Vec::new(),
                Request::SizedFrame {
                    width: 631,
                    height: 419,
                },
            )
            .unwrap()
            .unwrap();
        let pointer = |output, x, y, buttons| Request::Pointer {
            at: Position { output, x, y },
            buttons,
        };
        assert_eq!(
            rt.desktop_input(&DESKTOP_ALLOWANCE, pointer(native, 12, 12, 1))
                .unwrap(),
            Reply::StaleOutput
        );
        let send = |rt: &mut Runtime, x, y, buttons| {
            rt.desktop_input(&DESKTOP_ALLOWANCE, pointer(image.output, x, y, buttons))
                .unwrap()
        };
        assert_eq!(send(&mut rt, 40, 60, 2), Reply::Applied);
        assert_eq!(rt.pointer.grab_surface(), Some(key));
        for (x, y, buttons) in [
            (12, 12, 3),
            (12, 12, 0),
            (24, 12, 1),
            (12, 12, 1),
            (12, 12, 0),
            (12, 12, 2),
            (12, 12, 0),
        ] {
            assert_eq!(send(&mut rt, x, y, buttons), Reply::Applied);
            assert!(rt.desktop.launcher.is_none());
        }
        assert_eq!(send(&mut rt, 12, 12, 1), Reply::Applied);
        assert!(rt.desktop.launcher.is_some());
        assert!(!rt.scene.launcher_visible());
        let open = rt.desktop_image().unwrap().unwrap();
        assert_eq!(&image.pixels[..4], &crate::bar::BACKGROUND);
        assert_eq!(&open.pixels[..4], &crate::bar::INK);
        for buttons in [1, 0] {
            assert_eq!(send(&mut rt, 12, 12, buttons), Reply::Applied);
            assert!(rt.desktop.launcher.is_some());
        }
        assert_eq!(send(&mut rt, 12, 12, 1), Reply::Applied);
        assert!(rt.desktop.launcher.is_none());
        assert_eq!(send(&mut rt, 12, 12, 0), Reply::Applied);
        assert_eq!(rt.desktop_image().unwrap().unwrap().pixels, image.pixels);
        rt.protect_desktop().unwrap();
        assert_eq!(send(&mut rt, 12, 12, 1), Reply::Unavailable);
        assert!(rt.desktop.launcher.is_none());
        let lock = lock_surface(Some(&enrolled));
        assert!(frames.lock().unwrap().iter().all(|frame| frame == &lock));
    }

    #[test]
    fn viewer_size_configures_the_shared_scene_and_restores_native_on_detach() {
        use crate::desktop_wire::{Position, Reply, Request};
        let (mut rt, frames) = recorded(true);
        rt.first_paint(None, None).unwrap();
        let key = SurfaceKey {
            client: 1,
            object: 10,
        };
        rt.commit(key, surface([9, 8, 7, 0])).unwrap();
        assert!(rt.attach_desktop());
        let native = rt
            .desktop_frame(
                &crate::allocation::Alloc::new(usize::MAX),
                &mut Vec::new(),
                Request::Frame,
            )
            .unwrap()
            .unwrap();
        let small = Request::SizedFrame {
            width: 631,
            height: 419,
        };
        let before = frames.lock().unwrap().len();
        {
            let zero = crate::allocation::Alloc::new(0);
            assert!(rt
                .desktop_frame(&zero, &mut Vec::new(), Request::ReleaseAll)
                .is_err());
            for attempts in 0..2 {
                let admission = crate::allocation::Alloc::new(attempts);
                assert!(rt
                    .desktop_frame(&admission, &mut Vec::new(), small)
                    .is_err());
                assert_eq!(rt.desktop_image().unwrap().unwrap().output, native.output);
                assert_eq!(frames.lock().unwrap().len(), before);
            }
        }
        let resized = rt
            .desktop_frame(&crate::allocation::Alloc::new(2), &mut Vec::new(), small)
            .unwrap()
            .unwrap();
        assert_eq!((resized.width, resized.height), (631, 419));
        assert_eq!(rt.width(), 800);
        assert_eq!(rt.height(), 600);
        let glass = frames.lock().unwrap().last().unwrap().clone();
        assert_eq!(&glass[..4], &[0; 4]);
        let source = 4 * (200 * 631 + 300);
        let offset = 4 * ((90 + 200) * 800 + 84 + 300);
        assert_eq!(
            &glass[offset..offset + 4],
            &resized.pixels[source..source + 4]
        );
        let original_position = Position {
            output: native.output,
            x: 50,
            y: 80,
        };
        let pointer = Request::Pointer {
            at: original_position,
            buttons: 0,
        };
        assert_eq!(
            rt.desktop_input(&DESKTOP_ALLOWANCE, pointer).unwrap(),
            Reply::StaleOutput
        );
        let restored = rt
            .desktop_frame(
                &crate::allocation::Alloc::new(usize::MAX),
                &mut Vec::new(),
                Request::Frame,
            )
            .unwrap()
            .unwrap();
        assert_eq!((restored.width, restored.height), (800, 600));
        assert_ne!(native.output, restored.output);
        assert_eq!(
            rt.desktop_input(&DESKTOP_ALLOWANCE, pointer).unwrap(),
            Reply::StaleOutput
        );
        let zero = Fraction {
            numerator: 0,
            denominator: 1,
        };
        rt.desktop_frame(
            &crate::allocation::Alloc::new(usize::MAX),
            &mut Vec::new(),
            small,
        )
        .unwrap();
        rt.launcher(LauncherAction::Open).unwrap();
        rt.pointer_frame_at(1, zero, zero, &[], PointerScroll::default())
            .unwrap();
        assert_eq!(rt.pointer_launcher(true), None);
        rt.launcher(LauncherAction::Close).unwrap();
        rt.lock_session(&crate::input::test_origin()).unwrap();
        let lock = frames.lock().unwrap().last().unwrap().clone();
        let large = rt
            .desktop_frame(
                &crate::allocation::Alloc::new(usize::MAX),
                &mut Vec::new(),
                Request::SizedFrame {
                    width: 1000,
                    height: 730,
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!((large.width, large.height), (1000, 730));
        assert_eq!(frames.lock().unwrap().last(), Some(&lock));
        rt.detach_desktop().unwrap();
        assert_eq!(rt.desktop_dimensions(), rt.backend.dimensions());
        assert!(rt.session_locked());
    }

    /// Every generation relocks on the same rule: a restarted compositor
    /// keeps nothing of the last one's unlock, so on an answer that is
    /// still enrolled or unavailable it starts on the lock surface again.
    #[test]
    fn attached_viewer_uses_the_running_desktop_across_a_physical_lock() {
        use crate::desktop_wire::{Position, Reply, Request};
        use crate::keyboard::KeyState;
        let (mut rt, frames) = recorded(true);
        let enrolled = login(&[1, 1, 7, 7, 7, 7]).current().unwrap();
        rt.first_paint(Some(&enrolled), None).unwrap();
        let key = SurfaceKey {
            client: 1,
            object: 10,
        };
        rt.commit(key, surface([9, 8, 7, 0])).unwrap();
        assert_eq!(
            frames.lock().unwrap().last(),
            Some(&lock_surface(Some(&enrolled)))
        );
        assert!(rt.attach_desktop());
        assert!(!rt.attach_desktop());
        let image = rt.desktop_image().unwrap().unwrap();
        assert!(image.pixels.as_chunks::<4>().0.contains(&[9, 8, 7, 0]));
        assert_ne!(image.pixels, lock_surface(Some(&enrolled)));
        assert_eq!(
            rt.desktop_input(
                &DESKTOP_ALLOWANCE,
                Request::Key {
                    code: 29,
                    down: true
                }
            )
            .unwrap(),
            Reply::Applied
        );
        assert_eq!(rt.keyboard_snapshot().focus, Some(key));
        assert_eq!(rt.keyboard_snapshot().keys, vec![29]);
        rt.key(KeyInput {
            time: 1,
            key: 30,
            state: KeyState::Pressed,
        })
        .unwrap();
        assert_eq!(rt.keyboard_snapshot().keys, vec![29]);
        rt.desktop_input(
            &DESKTOP_ALLOWANCE,
            Request::Pointer {
                at: Position {
                    output: image.output,
                    x: 40,
                    y: 60,
                },
                buttons: 1,
            },
        )
        .unwrap();
        rt.desktop_input(&DESKTOP_ALLOWANCE, Request::ReleaseAll)
            .unwrap();
        assert!(rt.keyboard_snapshot().keys.is_empty());
        assert_eq!(
            frames.lock().unwrap().last(),
            Some(&lock_surface(Some(&enrolled)))
        );
        let origin = crate::input::test_origin();
        rt.attention(&origin, true).unwrap();
        assert!(rt.desktop_image().unwrap().is_none());
        assert_eq!(
            rt.desktop_input(
                &DESKTOP_ALLOWANCE,
                Request::Key {
                    code: 28,
                    down: true
                }
            )
            .unwrap(),
            Reply::Unavailable
        );
        assert!(rt.desktop_snapshot().is_none());
        rt.attention(&origin, false).unwrap();
        // Detach while the client owns a drag. Inspect the seat before a new
        // viewer can send a buttonless pointer report and clear the grab.
        rt.desktop_input(
            &DESKTOP_ALLOWANCE,
            Request::Pointer {
                at: Position {
                    output: image.output,
                    x: 40,
                    y: 60,
                },
                buttons: 1,
            },
        )
        .unwrap();
        assert_eq!(rt.pointer.grab_surface(), Some(key));
        rt.detach_desktop().unwrap();
        assert_eq!(rt.desktop.buttons, 0);
        assert_eq!(rt.pointer.grab_surface(), None);
        assert!(rt.session_locked());
        assert_eq!(rt.keyboard_snapshot().focus, None);
        assert_eq!(
            frames.lock().unwrap().last(),
            Some(&lock_surface(Some(&enrolled)))
        );
    }

    #[test]
    fn attaching_to_an_unlocked_console_preserves_local_input_and_protected_windows() {
        use crate::desktop_wire::{Reply, Request};
        use crate::keyboard::KeyState;
        let (mut rt, _frames) = recorded(true);
        rt.first_paint(None, None).unwrap();
        rt.commit(
            SurfaceKey {
                client: 1,
                object: 10,
            },
            surface([9, 8, 7, 0]),
        )
        .unwrap();
        let physical = KeyInput {
            time: 1,
            key: 42,
            state: KeyState::Pressed,
        };
        rt.key(physical).unwrap();
        assert!(rt.attach_desktop());
        rt.desktop_input(
            &DESKTOP_ALLOWANCE,
            Request::Key {
                code: 42,
                down: true,
            },
        )
        .unwrap();
        rt.desktop_input(&DESKTOP_ALLOWANCE, Request::ReleaseAll)
            .unwrap();
        assert_eq!(rt.keyboard_snapshot().keys, vec![42]);
        rt.desktop_input(
            &DESKTOP_ALLOWANCE,
            Request::Key {
                code: 29,
                down: true,
            },
        )
        .unwrap();
        let revision = rt.desktop_snapshot().unwrap();
        rt.launcher(LauncherAction::Open).unwrap();
        assert_eq!(rt.keyboard_snapshot().keys, vec![42]);
        rt.launcher(LauncherAction::Close).unwrap();
        assert_eq!(
            rt.desktop_input(
                &DESKTOP_ALLOWANCE,
                Request::WriteText {
                    revision,
                    text: "old focus"
                }
            )
            .unwrap(),
            Reply::Unavailable
        );
        rt.protect_desktop().unwrap();
        assert!(rt.desktop_image().unwrap().is_none());
        assert_eq!(
            rt.desktop_input(
                &DESKTOP_ALLOWANCE,
                Request::WriteText {
                    revision: 0,
                    text: "sample"
                }
            )
            .unwrap(),
            Reply::Unavailable
        );
        rt.unprotect_desktop();
        assert!(rt.desktop_image().unwrap().is_some());
        rt.desktop_input(
            &DESKTOP_ALLOWANCE,
            Request::Key {
                code: 29,
                down: true,
            },
        )
        .unwrap();
        rt.remove_client(1).unwrap();
        assert!(rt.keyboard_snapshot().focus.is_none());
        assert_eq!(
            rt.desktop_input(
                &DESKTOP_ALLOWANCE,
                Request::Key {
                    code: 29,
                    down: false
                }
            )
            .unwrap(),
            Reply::Applied
        );
        assert_eq!(
            rt.desktop_input(
                &DESKTOP_ALLOWANCE,
                Request::Key {
                    code: 29,
                    down: true
                }
            )
            .unwrap(),
            Reply::Unavailable
        );
        rt.commit(
            SurfaceKey {
                client: 2,
                object: 10,
            },
            surface([5, 6, 7, 0]),
        )
        .unwrap();
        assert_eq!(rt.keyboard_snapshot().keys, vec![42]);
        rt.detach_desktop().unwrap();
        assert!(!rt.session_locked());
        assert_eq!(rt.keyboard_snapshot().keys, vec![42]);
    }

    #[test]
    fn a_desktop_session_reuses_both_images_and_refuses_a_larger_frame_before_resize() {
        use crate::desktop_wire::{Reply, Request};
        use std::io::Read;
        use std::os::unix::net::UnixStream;

        let (mut rt, frames) = recorded(true);
        rt.first_paint(None, None).unwrap();
        assert!(rt.attach_desktop());
        let rt = Mutex::new(rt);
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        std::thread::scope(|threads| {
            let worker = threads.spawn(|| {
                let admission = crate::allocation::Alloc::new(3);
                crate::desktop::session(
                    &admission,
                    server,
                    &rt,
                    &mut [0; crate::desktop_wire::MAX_REQUEST],
                )
            });
            let small = Request::SizedFrame {
                width: 64,
                height: 48,
            };
            let mut request = |req: Request<'_>| {
                let body = req.with_bytes(|parts| parts.concat()).unwrap();
                client
                    .write_all(&(body.len() as u32).to_be_bytes())
                    .unwrap();
                client.write_all(&body).unwrap();
                let mut size = [0; 4];
                client.read_exact(&mut size)?;
                let size = u32::from_be_bytes(size) as usize;
                assert!(size <= crate::desktop_wire::MAX_REPLY);
                let mut bytes = vec![0; size];
                client.read_exact(&mut bytes)?;
                Ok::<_, std::io::Error>(bytes)
            };
            assert!(matches!(
                Reply::decode(&request(small).unwrap()),
                Ok(Reply::Frame {
                    width: 64,
                    height: 48,
                    ..
                })
            ));
            for _ in 0..4 {
                assert_eq!(Reply::decode(&request(small).unwrap()), Ok(Reply::Applied));
            }
            rt.lock().unwrap().protect_desktop().unwrap();
            for _ in 0..2 {
                assert_eq!(
                    Reply::decode(&request(small).unwrap()),
                    Ok(Reply::Unavailable)
                );
            }
            rt.lock().unwrap().unprotect_desktop();
            assert!(matches!(
                Reply::decode(&request(small).unwrap()),
                Ok(Reply::Frame { .. })
            ));
            assert_eq!(Reply::decode(&request(small).unwrap()), Ok(Reply::Applied));
            let before = frames.lock().unwrap().len();
            assert_eq!(
                request(Request::Frame).unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
            assert!(worker.join().unwrap().is_err());
            assert_eq!(frames.lock().unwrap().len(), before);
            assert_eq!(rt.lock().unwrap().desktop_dimensions().width, 64);
        });
    }

    #[test]
    fn desktop_socket_round_trips_frames_keys_and_text_under_the_physical_lock() {
        use crate::desktop_wire::{Reply, Request};
        use std::io::Read;
        use std::os::unix::net::UnixStream;
        let (mut rt, scanout) = recorded(true);
        let enrolled = login(&[1, 1, 7, 7, 7, 7]).current().unwrap();
        rt.first_paint(Some(&enrolled), None).unwrap();
        rt.commit(
            SurfaceKey {
                client: 4,
                object: 5,
            },
            surface([8, 9, 10, 0]),
        )
        .unwrap();
        rt.clipboard_writer(Some(crate::vm_bridge::start_clipboard_writer().unwrap()));
        assert!(rt.attach_desktop());
        let rt = Mutex::new(rt);
        std::thread::scope(|threads| {
            let (mut client, server) = UnixStream::pair().unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            threads.spawn(|| {
                let admission = crate::allocation::Alloc::new(4);
                let _ = crate::desktop::session(
                    &admission,
                    server,
                    &rt,
                    &mut [0; crate::desktop_wire::MAX_REQUEST],
                );
            });
            let mut exchange = |request: Request<'_>| {
                let encoded = request.with_bytes(|fields| fields.concat()).unwrap();
                client
                    .write_all(&(encoded.len() as u32).to_be_bytes())
                    .unwrap();
                client.write_all(&encoded).unwrap();
                let mut size = [0; 4];
                client.read_exact(&mut size).unwrap();
                let size = u32::from_be_bytes(size) as usize;
                assert!(size <= crate::desktop_wire::MAX_REPLY);
                let mut reply = vec![0; size];
                client.read_exact(&mut reply).unwrap();
                reply
            };
            assert!(matches!(
                Reply::decode(&exchange(Request::Frame)),
                Ok(Reply::Frame {
                    width: 800,
                    height: 600,
                    ..
                })
            ));
            assert_eq!(Reply::decode(&exchange(Request::Frame)), Ok(Reply::Applied));
            assert_eq!(
                Reply::decode(&exchange(Request::Key {
                    code: 42,
                    down: true
                })),
                Ok(Reply::Applied)
            );
            assert_eq!(rt.lock().unwrap().keyboard_snapshot().keys, vec![42]);
            let Ok(Reply::Revision(revision)) = Reply::decode(&exchange(Request::PrepareText))
            else {
                panic!("expected clipboard focus revision");
            };
            for _ in 0..3 {
                assert_eq!(
                    Reply::decode(&exchange(Request::ReadText)),
                    Ok(Reply::Unavailable)
                );
            }
            assert_eq!(
                Reply::decode(&exchange(Request::WriteText {
                    revision: revision.wrapping_add(1),
                    text: &"x".repeat(crate::desktop_wire::MAX_TEXT),
                })),
                Ok(Reply::Unavailable)
            );
            assert_eq!(
                Reply::decode(&exchange(Request::WriteText {
                    revision,
                    text: "remote\nselection"
                })),
                Ok(Reply::Applied)
            );
            for _ in 0..3 {
                assert_eq!(
                    Reply::decode(&exchange(Request::ReadText)),
                    Ok(Reply::Text("remote\nselection"))
                );
            }
            {
                let mut rt = rt.lock().unwrap();
                let revision = rt.desktop_snapshot().unwrap();
                assert!(rt
                    .desktop_input(
                        &crate::allocation::Alloc::new(0),
                        Request::WriteText {
                            revision,
                            text: "replacement"
                        }
                    )
                    .is_err());
                assert_eq!(rt.desktop_snapshot(), Some(revision));
            }
            assert_eq!(
                Reply::decode(&exchange(Request::ReadText)),
                Ok(Reply::Text("remote\nselection"))
            );
            rt.lock().unwrap().protect_desktop().unwrap();
            assert_eq!(
                Reply::decode(&exchange(Request::ReadText)),
                Ok(Reply::Unavailable)
            );
            assert_eq!(
                Reply::decode(&exchange(Request::Frame)),
                Ok(Reply::Unavailable)
            );
        });
        let mut rt = rt.into_inner().unwrap();
        rt.detach_desktop().unwrap();
        assert!(rt.keyboard_snapshot().keys.is_empty());
        assert_eq!(
            scanout.lock().unwrap().last(),
            Some(&lock_surface(Some(&enrolled)))
        );
    }

    #[test]
    fn every_generation_starts_locked_again() {
        let origin = crate::input::test_origin();
        for state in [&[1, 1, 7, 7, 7, 7][..], &[2, 0x0c]] {
            for _generation in 0..3 {
                let handle = login(state);
                let answer = handle.current().unwrap();
                let (mut runtime, frames) = recorded(true);
                runtime.first_paint(Some(&answer), Some(&handle)).unwrap();
                assert!(runtime.session_locked());
                assert!(frames.lock().unwrap()[0] == lock_surface(Some(&answer)));
                // Unlocked as root's success leaves it, then the
                // generation ends.
                runtime.attention(&origin, true).unwrap();
                runtime.unlock_session(&origin).unwrap();
                runtime.attention(&origin, false).unwrap();
                assert!(!runtime.session_locked());
            }
        }
    }

    /// The rows follow each later answer and repaint the lock surface on
    /// glass; an answer never locks an unlocked session or unlocks a
    /// locked one.
    #[test]
    fn later_answers_change_the_rows_and_never_the_lock() {
        let first = login(&[1, 1, 7, 7, 7, 7]);
        let (mut runtime, frames) = recorded(true);
        runtime
            .first_paint(first.current().as_ref(), Some(&first))
            .unwrap();
        for state in [&[2, 0x0c][..], &[0], &[1, 1, 7, 7, 7, 7]] {
            let answer = login(state).current().unwrap();
            runtime.follow_login(&answer).unwrap();
            assert!(runtime.session_locked());
            assert!(*frames.lock().unwrap().last().unwrap() == lock_surface(Some(&answer)));
        }
        // An unchanged answer paints nothing.
        let painted = frames.lock().unwrap().len();
        runtime
            .follow_login(&login(&[1, 1, 7, 7, 7, 7]).current().unwrap())
            .unwrap();
        assert_eq!(frames.lock().unwrap().len(), painted);
        let (mut runtime, frames) = recorded(true);
        let unenrolled = login(&[0]);
        runtime
            .first_paint(unenrolled.current().as_ref(), Some(&unenrolled))
            .unwrap();
        for state in [&[2, 0x0a][..], &[1, 1, 7, 7, 7, 7]] {
            runtime
                .follow_login(&login(state).current().unwrap())
                .unwrap();
            assert!(!runtime.session_locked());
        }
        assert!(*frames.lock().unwrap() == [ordinary()]);
    }

    /// `9a`'s `02` and `03` notices follow each answer: on the lock surface
    /// with its rows, and on an open attention screen below its rows, which
    /// a change repaints; neither locks nor unlocks.
    #[test]
    fn a_failed_revocations_notice_follows_the_answers() {
        let revoked = |state: &[u8], byte: u8| {
            let login = crate::authority::Login::default();
            login
                .answer(
                    &[
                        &[0x9a][..],
                        state,
                        b"\x06tester\x09td-laptop",
                        &[byte, 0, 0],
                    ]
                    .concat(),
                )
                .unwrap();
            login.current().unwrap()
        };
        let first = login(&[1, 1, 7, 7, 7, 7]);
        let (mut runtime, frames) = recorded(true);
        runtime
            .first_paint(first.current().as_ref(), Some(&first))
            .unwrap();
        for byte in [1, 2, 3, 0] {
            let answer = revoked(&[1, 1, 7, 7, 7, 7], byte);
            runtime.follow_login(&answer).unwrap();
            assert!(runtime.session_locked());
            assert!(*frames.lock().unwrap().last().unwrap() == lock_surface(Some(&answer)));
        }
        // An unlocked session's attention screen shows it below its rows.
        let unenrolled = login(&[0]);
        let (mut runtime, frames) = recorded(true);
        runtime
            .first_paint(unenrolled.current().as_ref(), Some(&unenrolled))
            .unwrap();
        let origin = crate::input::test_origin();
        runtime.attention(&origin, true).unwrap();
        let menu = |revocation: Option<&str>| {
            let mut frame = vec![0; 3200 * 600];
            crate::attention::paint(
                &mut frame,
                800,
                600,
                3200,
                false,
                false,
                crate::attention::Notice::default(),
                revocation,
            );
            frame
        };
        assert!(*frames.lock().unwrap().last().unwrap() == menu(None));
        for (byte, notice) in [
            (2, Some(crate::attention::RESTARTING_NOTICE)),
            (3, Some(crate::attention::HELD_NOTICE)),
        ] {
            runtime.follow_login(&revoked(&[0], byte)).unwrap();
            assert!(!runtime.session_locked());
            assert!(*frames.lock().unwrap().last().unwrap() == menu(notice));
        }
        // Unchanged, or pending, the screen is not painted again.
        let painted = frames.lock().unwrap().len();
        runtime.follow_login(&revoked(&[0], 3)).unwrap();
        assert_eq!(frames.lock().unwrap().len(), painted);
        runtime.follow_login(&revoked(&[0], 1)).unwrap();
        assert!(*frames.lock().unwrap().last().unwrap() == menu(None));
        runtime.follow_login(&revoked(&[0], 0)).unwrap();
        assert_eq!(frames.lock().unwrap().len(), painted + 1);
        runtime.attention(&origin, false).unwrap();
        assert!(!runtime.session_locked());
    }

    /// The decision is the answer at connect's alone: an unreadable state
    /// that the handle has since read unenrolled still starts locked,
    /// showing the latest rows; an unenrolled connect answer starts
    /// unlocked whatever the handle reads since.
    #[test]
    fn the_first_paint_locks_on_the_connect_answer_not_a_later_one() {
        let handle = login(&[2, 0x0c]);
        let connected = handle.current().unwrap();
        handle
            .answer(&[&[0x9a, 0][..], b"\x06tester\x09td-laptop\x00\x00\x00"].concat())
            .unwrap();
        let latest = handle.current().unwrap();
        assert!(!latest.locks());
        let (mut runtime, frames) = recorded(true);
        runtime
            .first_paint(Some(&connected), Some(&handle))
            .unwrap();
        assert!(runtime.session_locked());
        assert!(*frames.lock().unwrap() == [lock_surface(Some(&latest))]);
        let (mut runtime, frames) = recorded(true);
        runtime
            .first_paint(Some(&latest), Some(&login(&[2, 0x0c])))
            .unwrap();
        assert!(!runtime.session_locked());
        assert!(*frames.lock().unwrap() == [ordinary()]);
    }

    /// The rows of an answer the worker stores after the generation's
    /// watch and before its first paint: the watcher's `follow_login`
    /// runs first, unlocked and painting nothing, and the first paint,
    /// reading the handle under the runtime's guard, draws that answer,
    /// not the one stored before it. An answer read before the guard was
    /// taken would draw "could not be read" while the chord, reading the
    /// handle, offered an unlock, and no poll would follow to repaint it.
    #[test]
    fn an_answer_stored_before_the_first_paint_is_the_one_it_draws() {
        let handle = login(&[2, 0x0c]);
        let connected = handle.current().unwrap();
        let frames = Arc::new(Mutex::new(Vec::new()));
        let mut runtime = Runtime::new(Recorded {
            frame: vec![0; 3200 * 600],
            frames: Arc::clone(&frames),
        });
        runtime.enable_attention(true);
        let runtime = Arc::new(Mutex::new(runtime));
        watch_login(&runtime, &handle);
        handle
            .answer(
                &[
                    &[0x9a, 1, 1, 7, 7, 7, 7][..],
                    b"\x06tester\x09td-laptop\x00\x00\x00",
                ]
                .concat(),
            )
            .unwrap();
        let enrolled = handle.current().unwrap();
        assert!(frames.lock().unwrap().is_empty());
        runtime
            .lock()
            .unwrap()
            .first_paint(Some(&connected), Some(&handle))
            .unwrap();
        assert!(runtime.lock().unwrap().session_locked());
        assert!(*frames.lock().unwrap() == [lock_surface(Some(&enrolled))]);
        // An answer stored after the read reaches the watcher after the
        // paint, and repaints the rows.
        handle
            .answer(&[&[0x9a, 2, 0x0b][..], b"\x06tester\x09td-laptop\x00\x00\x00"].concat())
            .unwrap();
        let damaged = handle.current().unwrap();
        assert!(*frames.lock().unwrap().last().unwrap() == lock_surface(Some(&damaged)));
        assert_eq!(frames.lock().unwrap().len(), 2);
    }
}

/// The open-with card's request, pick and answers (open_with.rs).
#[cfg(test)]
mod open_with_tests {
    use super::*;
    use crate::keyboard::{KeyInput, KeyState};

    const PORTAL: u64 = 9;
    const KEY_ESC: u32 = 1;
    const KEY_1: u32 = 2;

    struct Fixture {
        runtime: Runtime,
        deliveries: Receiver<KeyboardDelivery>,
        queued: crate::authority::Queued,
        launcher: crate::authority::Launcher,
        _stop: KeyboardSubscriptionStop,
        _dir: crate::temp_dir::TempDir,
    }

    /// A runtime with the image's launcher table, Firefox installed, the
    /// paired authority's queue, and the portal's client subscribed.
    fn fixture() -> Fixture {
        let dir = crate::temp_dir::TempDir::new("td-runtime-open-with").unwrap();
        let framebuffer =
            Framebuffer::test_file(&dir.path().join("fb"), 640, 480, 640 * 4).unwrap();
        let mut runtime = Runtime::new(framebuffer);
        let (launcher, queued) = crate::authority::Queued::launcher();
        let installed = crate::authority::Installed::default();
        runtime.set_launcher_table(crate::launcher_table::tests::image());
        runtime.set_installed(installed.clone());
        installed.answer(b"\x88\x01\x01\x07firefox").unwrap();
        runtime.set_application_outcome(launcher.application());
        runtime.set_application_starter(launcher.clone());
        let (deliveries, stop) = runtime.subscribe_keyboard(PORTAL).unwrap().split();
        Fixture {
            runtime,
            deliveries,
            queued,
            launcher,
            _stop: stop,
            _dir: dir,
        }
    }

    fn identity(object: u32) -> PortalChoiceIdentity {
        PortalChoiceIdentity {
            client: PORTAL,
            object,
            generation: u64::from(object),
        }
    }

    fn request(object: u32, names: &str) -> ChoiceRequest {
        ChoiceRequest {
            identity: identity(object),
            handlers: crate::open_with::handlers(names).unwrap(),
            caller: "mail".into(),
            file: "a.pdf".into(),
        }
    }

    fn answer(deliveries: &Receiver<KeyboardDelivery>) -> (PortalChoiceIdentity, ChoiceAnswer) {
        loop {
            match deliveries.try_recv() {
                Ok(KeyboardDelivery::PortalChoice(identity, answer)) => return (identity, answer),
                Ok(_) => {}
                Err(error) => panic!("no open-with answer: {error}"),
            }
        }
    }

    fn unanswered(deliveries: &Receiver<KeyboardDelivery>) -> bool {
        deliveries
            .try_iter()
            .all(|delivery| !matches!(delivery, KeyboardDelivery::PortalChoice(..)))
    }

    fn press(runtime: &mut Runtime, key: u32) {
        let input = |state| KeyInput {
            time: 0,
            key,
            state,
        };
        runtime.key(input(KeyState::Pressed)).unwrap();
        runtime.key(input(KeyState::Released)).unwrap();
    }

    fn settle() {
        std::thread::sleep(crate::open_with::SETTLE + Duration::from_millis(50));
    }

    /// The card offers only the compositor's own handlers that root says
    /// are installed; a number key, once it has settled, starts that one
    /// with `0d` and the portal is told once root has accepted.
    #[test]
    fn a_pick_starts_the_handler_and_answers_once_root_accepts() {
        let mut f = fixture();
        f.runtime
            .choose_handler(request(30, "pdf firefox mail"))
            .unwrap();
        assert!(f.runtime.scene.open_with_visible());
        // pdf has no launcher row in this image, and mail is no handler.
        assert_eq!(f.runtime.scene.open_with_row(0), Some("firefox"));
        assert!(f.runtime.scene.open_with_row(1).is_none());
        // A key before it settles picks nothing and reaches no client.
        press(&mut f.runtime, KEY_1);
        assert!(f.runtime.scene.open_with_visible());
        assert_eq!(f.queued.supervised(), None);
        settle();
        press(&mut f.runtime, KEY_1);
        assert!(!f.runtime.scene.open_with_visible());
        assert_eq!(
            f.queued.supervised(),
            Some(crate::authority::Supervised::Handler("firefox"))
        );
        f.runtime.advance_choice(Instant::now()).unwrap();
        assert!(unanswered(&f.deliveries), "answered before root did");
        f.launcher.application().answer(false, None).unwrap();
        f.runtime.advance_choice(Instant::now()).unwrap();
        assert_eq!(
            answer(&f.deliveries),
            (identity(30), ChoiceAnswer::Chosen("firefox"))
        );
    }

    /// The control report says the card is up, with the rows it offers, and
    /// says it settled only once a key would pick: an oracle reads it rather
    /// than the screen, and a key it sends before then picks nothing.
    #[test]
    fn the_control_report_says_when_the_card_is_up_and_takes_a_key() {
        let mut f = fixture();
        let line = |runtime: &Runtime| {
            crate::control::report(&runtime.control_snapshot())
                .lines()
                .find(|line| line.starts_with("open-with "))
                .map(str::to_string)
        };
        assert_eq!(
            line(&f.runtime).as_deref(),
            Some("open-with shown=no rows= settled=no")
        );
        f.runtime.choose_handler(request(38, "firefox")).unwrap();
        assert_eq!(
            line(&f.runtime).as_deref(),
            Some("open-with shown=yes rows=firefox settled=no")
        );
        settle();
        assert_eq!(
            line(&f.runtime).as_deref(),
            Some("open-with shown=yes rows=firefox settled=yes")
        );
        // Reading the report starts no wait: the key still picks.
        press(&mut f.runtime, KEY_1);
        assert!(!f.runtime.scene.open_with_visible());
        assert_eq!(
            line(&f.runtime).as_deref(),
            Some("open-with shown=no rows= settled=no")
        );
    }

    /// Root's answer to another application's start, which moves the same
    /// count, is not the handler's.
    #[test]
    fn another_applications_answer_is_not_the_handlers() {
        let mut f = fixture();
        f.runtime.choose_handler(request(37, "firefox")).unwrap();
        settle();
        press(&mut f.runtime, KEY_1);
        f.launcher.application().answer_for("mail", true);
        f.runtime.advance_choice(Instant::now()).unwrap();
        assert!(unanswered(&f.deliveries));
        f.launcher.application().answer_for("firefox", false);
        f.runtime.advance_choice(Instant::now()).unwrap();
        assert_eq!(
            answer(&f.deliveries),
            (identity(37), ChoiceAnswer::Chosen("firefox"))
        );
    }

    #[test]
    fn root_refusing_the_start_refuses_the_request() {
        let mut f = fixture();
        f.runtime.choose_handler(request(31, "firefox")).unwrap();
        settle();
        press(&mut f.runtime, KEY_1);
        f.launcher.application().answer(true, None).unwrap();
        f.runtime.advance_choice(Instant::now()).unwrap();
        assert_eq!(answer(&f.deliveries), (identity(31), ChoiceAnswer::Refused));
    }

    /// No card while another lives, for names that are no handler, behind
    /// another overlay, or without the authority that starts one.
    #[test]
    fn a_request_the_card_cannot_take_is_refused_at_once() {
        let mut f = fixture();
        f.runtime.choose_handler(request(32, "mail")).unwrap();
        assert_eq!(answer(&f.deliveries), (identity(32), ChoiceAnswer::Refused));
        f.runtime.choose_handler(request(33, "firefox")).unwrap();
        f.runtime.choose_handler(request(34, "firefox")).unwrap();
        assert_eq!(answer(&f.deliveries), (identity(34), ChoiceAnswer::Refused));
        assert!(f.runtime.scene.open_with_visible());

        let mut f = fixture();
        f.runtime.launcher(LauncherAction::Open).unwrap();
        f.runtime.choose_handler(request(35, "firefox")).unwrap();
        assert_eq!(answer(&f.deliveries), (identity(35), ChoiceAnswer::Refused));

        let mut f = fixture();
        f.runtime.starter = None;
        f.runtime.choose_handler(request(36, "firefox")).unwrap();
        assert_eq!(answer(&f.deliveries), (identity(36), ChoiceAnswer::Refused));
    }

    /// Escape cancels; another overlay opening takes the card down and the
    /// next tick answers it cancelled; and each card closed without a pick
    /// doubles the gap before the next.
    #[test]
    fn a_card_closed_without_a_pick_is_cancelled_and_widens_the_gap() {
        let mut f = fixture();
        f.runtime.choose_handler(request(40, "firefox")).unwrap();
        settle();
        press(&mut f.runtime, KEY_ESC);
        assert!(!f.runtime.scene.open_with_visible());
        assert_eq!(
            answer(&f.deliveries),
            (identity(40), ChoiceAnswer::Cancelled)
        );
        assert_eq!(f.queued.supervised(), None);
        // Within the gap, refused.
        f.runtime.choose_handler(request(41, "firefox")).unwrap();
        assert_eq!(answer(&f.deliveries), (identity(41), ChoiceAnswer::Refused));
        let now = Instant::now();
        assert!(!f.runtime.choice_gap_passed(now + Duration::from_secs(3)));
        assert!(f.runtime.choice_gap_passed(now + Duration::from_secs(4)));
        f.runtime.choice_closed = Some((now - Duration::from_secs(5), 1));
        f.runtime.choose_handler(request(42, "firefox")).unwrap();
        assert!(f.runtime.scene.open_with_visible());
        f.runtime.launcher(LauncherAction::Open).unwrap();
        assert!(!f.runtime.scene.open_with_visible());
        f.runtime.advance_choice(Instant::now()).unwrap();
        assert_eq!(
            answer(&f.deliveries),
            (identity(42), ChoiceAnswer::Cancelled)
        );
        let (_, unpicked) = f.runtime.choice_closed.unwrap();
        assert_eq!(unpicked, 2);
        assert!(!f
            .runtime
            .choice_gap_passed(Instant::now() + Duration::from_secs(7)));
        // The gap never passes the card's own life.
        f.runtime.choice_closed = Some((now, 30));
        assert!(f.runtime.choice_gap_passed(now + crate::open_with::LIFE));
    }

    #[test]
    fn a_card_left_unanswered_expires_cancelled() {
        let mut f = fixture();
        f.runtime.choose_handler(request(50, "firefox")).unwrap();
        f.runtime.advance_choice(Instant::now()).unwrap();
        assert!(f.runtime.scene.open_with_visible());
        let later = Instant::now() + crate::open_with::LIFE;
        f.runtime.advance_choice(later).unwrap();
        assert!(!f.runtime.scene.open_with_visible());
        assert_eq!(
            answer(&f.deliveries),
            (identity(50), ChoiceAnswer::Cancelled)
        );
    }

    /// A withdrawn request's card comes down unanswered, by its object's
    /// destruction or its connection's end; another's is left alone.
    #[test]
    fn a_withdrawn_request_takes_its_card_down_unanswered() {
        let mut f = fixture();
        f.runtime.choose_handler(request(60, "firefox")).unwrap();
        f.runtime
            .withdraw_choice(|live| live == identity(61))
            .unwrap();
        assert!(f.runtime.scene.open_with_visible());
        f.runtime
            .withdraw_choice(|live| live == identity(60))
            .unwrap();
        assert!(!f.runtime.scene.open_with_visible());
        assert!(unanswered(&f.deliveries));
        f.runtime.choice_closed = None;
        f.runtime.choose_handler(request(62, "firefox")).unwrap();
        assert!(f.runtime.scene.open_with_visible());
        f.runtime.unsubscribe_keyboard(PORTAL);
        assert!(!f.runtime.scene.open_with_visible());
    }

    /// Root's installed set decides the rows: a handler it says is not
    /// installed is none, and a request waits for a set not yet known.
    #[test]
    fn the_rows_follow_roots_installed_set() {
        let mut f = fixture();
        let installed = crate::authority::Installed::default();
        f.runtime.set_installed(installed.clone());
        f.runtime.choose_handler(request(70, "firefox")).unwrap();
        assert!(!f.runtime.scene.open_with_visible());
        assert!(unanswered(&f.deliveries));
        installed.answer(b"\x88\x01\x00\x07firefox").unwrap();
        f.runtime.advance_choice(Instant::now()).unwrap();
        assert_eq!(answer(&f.deliveries), (identity(70), ChoiceAnswer::Refused));
    }

    /// A press off the card, once settled, cancels it, and the press
    /// reaches no client.
    #[test]
    fn a_press_off_the_card_cancels_it() {
        let mut f = fixture();
        f.runtime.choose_handler(request(80, "firefox")).unwrap();
        settle();
        let corner = Fraction {
            numerator: 0,
            denominator: 1,
        };
        let press = PointerButtonInput {
            time: 0,
            button: POINTER_BUTTON_LEFT,
            state: PointerButtonState::Pressed,
        };
        f.runtime
            .pointer_frame_at(0, corner, corner, &[press], PointerScroll::default())
            .unwrap();
        assert!(!f.runtime.scene.open_with_visible());
        assert_eq!(
            answer(&f.deliveries),
            (identity(80), ChoiceAnswer::Cancelled)
        );
    }
}
