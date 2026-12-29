//! A widget window over a caller-owned handler and a host display.
use crate::client::{Handled, KeyboardEvent};
use crate::clipboard::{Cancel, ClipboardEvent, Device, Transfers, WindowClipboard};
use crate::transfer::Source;
use crate::window::{
    finish_callback, Action, Clipboard, Control, Flow, Handler, Input, PointerContext, Presenter,
    Turn, TurnTarget, View,
};
use crate::wire::Message;
use td_keyboard::keyboard::Held;
use td_std::{string::String, vec::Vec};

type Result<T> = core::result::Result<T, String>;

/// Theme persistence is supplied by the host.
pub trait Themes {
    fn current(&self) -> &'static crate::theme::Theme;
    fn advance(&mut self) -> Result<()>;
}

/// The host owns the destination and restores it on completion or cancellation.
pub trait Destination: Sized {
    type Right;
    type Error;
    fn begin(right: Self::Right, text: Source, now: u64) -> Option<Self>;
    fn expired(&self, now: u64) -> bool;
    fn step(&mut self, now: u64) -> core::result::Result<bool, Self::Error>;
    fn cancel(self) -> core::result::Result<(), Self::Error>;
}

/// A read that reaches EOF hands over the complete payload.
pub trait Reader<E> {
    fn expired(&self, now: u64) -> bool;
    fn read_step(
        &mut self,
        storage: &dyn td_alloc::Reservations,
        now: u64,
    ) -> core::result::Result<bool, E>;
    fn into_bytes(self) -> core::result::Result<Vec<u8>, E>;
}

pub trait Host:
    Device<Outgoing: Destination, Incoming: Reader<<Self as Device>::Error>> + Control + Presenter
{
    fn enable_pool_retry(&mut self);
    fn acknowledge(&mut self, serial: u32) -> Result<()>;
    fn wait_ms(&self, now: u64) -> u64;
    fn set_wait(&mut self, millis: u64);
    fn repeat_chord_into<'a>(
        &mut self,
        now: u64,
        storage: &'a mut [u8; td_keyboard::keyboard::KEY_BYTES],
    ) -> Result<Option<&'a str>>;
    fn arm(&mut self, key: u32, now: u64);
    fn cancel_repeat(&mut self);
    /// Take the current event's decoded key release, if any.
    fn take_release(&mut self) -> Option<u32>;
    fn pointer_state(&self) -> (bool, Held);
}

/// All callbacks in an operation share the same clock sample.
pub struct Session<'a, H, C: Host, T: Themes> {
    pub client: C,
    pub handler: &'a mut H,
    pub view: View,
    pub theme: T,
    clock: u64,
    // Only translated presses delivered to the handler can pair with
    // releases. The keyboard's held set also includes enter snapshots.
    delivered: Vec<u32>,
    latest: Option<u32>,
    board: Transfers<C::Incoming, C::Outgoing>,
    storage: &'a (dyn td_alloc::Reservations + Sync),
}

impl<'a, H: Handler, C: Host, T: Themes> Session<'a, H, C, T> {
    pub fn new_in(
        storage: &'a (dyn td_alloc::Reservations + Sync),
        handler: &'a mut H,
        mut client: C,
        theme: T,
    ) -> Result<Self> {
        if handler.retry_live_pool_writes() {
            client.enable_pool_retry();
        }
        Ok(Self {
            client,
            handler,
            view: View::new_in(storage)?,
            theme,
            clock: 0,
            delivered: td_alloc::with_capacity_in(storage, td_keyboard::repeat::MAX_DOWN)
                .map_err(|_| String::new())?,
            latest: None,
            board: Transfers::default(),
            storage,
        })
    }

    pub fn tick(&mut self, now: u64) {
        self.clock = now;
    }

    pub fn dispatch(
        &mut self,
        message: &Message,
        decode: impl FnOnce(
            &mut C,
            &Message,
            u64,
        ) -> Result<Handled<<C::Outgoing as Destination>::Right>>,
    ) -> Result<()> {
        let event = decode(&mut self.client, message, self.clock)?;
        self.event(event, message)
    }

    pub fn end_turn(&mut self, now: u64, idle: bool) -> Result<()> {
        self.tick(now);
        let turn = if idle { Turn::Idle } else { Turn::Busy };
        turn.finish(self, now)
    }

    pub fn event(
        &mut self,
        event: Handled<<C::Outgoing as Destination>::Right>,
        message: &Message,
    ) -> Result<()> {
        let released = self.client.take_release();
        match &event {
            Handled::Keyboard(KeyboardEvent::Key { key, .. }) => self.latest = Some(*key),
            Handled::Keyboard(KeyboardEvent::Keymap(_) | KeyboardEvent::Focus(_)) => {
                self.cancel_keys()
            }
            _ => {}
        }
        match event {
            Handled::Bound => self.bind()?,
            Handled::Configure { size, serial } => self.configure(size, serial)?,
            Handled::CloseRequested => self.close_requested()?,
            Handled::Keyboard(event) => self.keyboard(event)?,
            Handled::Pointer(event) => self.pointer(event)?,
            Handled::Clipboard(event) => self.clipboard(event),
            // The widget window never asks for the primary selection.
            Handled::Primary(_) => {}
            Handled::Capabilities { keyboard, pointer } => self.capabilities(keyboard, pointer)?,
            Handled::SeatRemoved => self.seat_removed()?,
            Handled::GlobalRemoved { required: true, .. } => {
                return Err(td_alloc::string_in(
                    self.storage,
                    "required Wayland global was removed",
                )
                .unwrap_or_default())
            }
            Handled::Unhandled => {
                return Err(crate::client::unexpected_event_in(self.storage, message))
            }
            // Input already in the socket can precede the recovered frame.
            // The compositor orders its callback among those input events.
            Handled::FrameDone => self.view.frame.frame_done(),
            Handled::Done => {
                if let Some(key) = released {
                    self.key_released(key)?;
                }
            }
            Handled::GlobalRemoved { .. } => {}
        }
        // Whatever moved the pointer, Control, focus or the devices: the
        // motion first, then the hover.
        self.update_pointer()
    }

    fn cancel_keys(&mut self) {
        self.latest = None;
        if !self.delivered.is_empty() {
            self.delivered.clear();
            if !self.client.closed() {
                self.handler.cancel_keys();
            }
        }
    }

    fn key_released(&mut self, key: u32) -> Result<()> {
        if self.latest == Some(key) {
            self.latest = None;
        }
        let before = self.delivered.len();
        self.delivered.retain(|&id| id != key);
        if self.delivered.len() != before
            && !self.client.closed()
            && self.view.focused()
            && !self.view.frame.paused()
            && !self.view.help().is_open()
        {
            let held = self.client.pointer_state().1;
            self.handler.key_released(key, held);
            self.after_handler(Flow::Continue, Ok(()))?;
        }
        Ok(())
    }

    fn keyboard(&mut self, event: KeyboardEvent) -> Result<()> {
        let action = self
            .view
            .keyboard_in(self.storage, &event, |why| self.handler.notice(why));
        self.act(action)
    }

    pub fn draw(&mut self) -> Result<()> {
        self.draw_with(|view, storage, client, handler, theme| {
            view.draw_in(storage, client, handler, theme)
        })
    }

    pub fn draw_with(
        &mut self,
        draw: impl FnOnce(
            &mut View,
            &dyn td_alloc::Reservations,
            &mut C,
            &mut H,
            &'static crate::theme::Theme,
        ) -> Result<bool>,
    ) -> Result<()> {
        if self.client.closed() {
            return Ok(());
        }
        if draw(
            &mut self.view,
            self.storage,
            &mut self.client,
            self.handler,
            self.theme.current(),
        )? {
            // A paint can advance a handler's hit targets before the file
            // write fails. Discard gestures aimed at the old frame.
            self.client.cancel_repeat();
            self.cancel_keys();
            self.reset_pointer()?;
            self.cancel_paste(Cancel::Deferred);
            self.update_pointer()?;
        }
        Ok(())
    }

    fn bind(&mut self) -> Result<()> {
        let resize = self
            .view
            .bind_in(self.storage, &mut self.client, self.handler)?;
        self.deliver(resize)
    }

    /// A refused or unchanged extent still consumes its configure serial.
    fn configure(&mut self, size: Option<(i32, i32)>, serial: u32) -> Result<()> {
        if let Some(surface) = self
            .view
            .configure_in(self.storage, size, |why| self.handler.notice(why))
        {
            self.cancel_pointer()?;
            self.deliver(Input::Resize(surface))?;
        }
        self.client.acknowledge(serial)
    }

    /// Hands the handler an input, unless the window is closed: a handler
    /// that quit hears nothing more, not even the resize or focus loss
    /// that followed the input it quit on. A clipboard request the
    /// connection refused is the loop's error once the input is handled.
    fn deliver(&mut self, input: Input<'_>) -> Result<()> {
        self.deliver_with(None, |handler, clipboard| handler.input(input, clipboard))
    }

    /// `deliver`, the handler told by `tell`, and the same edges asked
    /// after it.
    fn deliver_with(
        &mut self,
        serial: Option<u32>,
        tell: impl FnOnce(&mut H, &mut dyn Clipboard) -> Flow,
    ) -> Result<()> {
        if self.client.closed() {
            return Ok(());
        }
        let mut clipboard = WindowClipboard::new_in(
            self.storage,
            &mut self.client,
            &mut self.board,
            serial,
            self.clock,
        );
        let flow = tell(self.handler, &mut clipboard);
        let result = clipboard.finish(|message| self.handler.notice(message));
        self.after_handler(flow, result)
    }

    /// Take the same requests after input and after polling.
    fn after_handler(&mut self, flow: Flow, result: Result<()>) -> Result<()> {
        if finish_callback(
            &mut self.client,
            self.handler,
            &mut self.board,
            C::Outgoing::cancel,
            flow,
            result,
        )? {
            self.show_keys()?;
        }
        Ok(())
    }

    fn clipboard(&mut self, event: ClipboardEvent<<C::Outgoing as Destination>::Right>) {
        self.board.event(
            event,
            |right, text| C::Outgoing::begin(right, text, self.clock),
            C::Outgoing::cancel,
            |why| self.handler.notice(why),
        );
    }

    /// Keeping the window after a close request requires a fresh paste.
    fn close_requested(&mut self) -> Result<()> {
        self.cancel_paste(Cancel::Close);
        self.deliver(Input::Close)
    }

    fn capabilities(&mut self, keyboard: bool, pointer: bool) -> Result<()> {
        if !pointer {
            self.reset_pointer()?;
        }
        if !keyboard {
            self.lose_focus()?;
        }
        Ok(())
    }

    /// The client released the data device with the seat.
    fn seat_removed(&mut self) -> Result<()> {
        self.reset_pointer()?;
        self.clipboard(ClipboardEvent::Released);
        self.lose_focus()
    }

    fn lose_focus(&mut self) -> Result<()> {
        self.cancel_keys();
        let action = self.view.focus(false);
        self.act(action)
    }

    fn cancel_paste(&mut self, reason: Cancel) {
        self.board
            .cancel_paste(reason, |why| self.handler.notice(why));
    }

    /// Ends a held button without a release.
    fn cancel_pointer(&mut self) -> Result<()> {
        if self.view.pointer.cancel() {
            self.deliver(Input::CancelPointer)?;
        }
        Ok(())
    }

    fn reset_pointer(&mut self) -> Result<()> {
        if self.view.pointer.reset() {
            self.deliver(Input::CancelPointer)?;
        }
        Ok(())
    }

    fn pointer_context(&self) -> PointerContext {
        let (entered, held) = self.client.pointer_state();
        self.view.pointer_context(entered, held)
    }

    /// Tells the handler where the pointer is with no button held, or
    /// that it no longer is: a change only.
    fn moved(&mut self) {
        if !self.client.closed() {
            if let Some(at) = self.view.pointer.motion_change(self.pointer_context()) {
                self.handler.motion(at);
            }
        }
    }

    /// Tells the handler where the pointer is while Control is held over
    /// the surface, as the keyboard's synchronized state reports it while
    /// the window has focus, or that it no longer is: a change only.
    fn hover(&mut self) -> Result<()> {
        if let Some(at) = self.view.pointer.hover_change(self.pointer_context()) {
            self.deliver(Input::Hover(at))?;
        }
        Ok(())
    }

    /// Opens the key list from its top with the handler's keys as they
    /// are now, then the window's own. A drag under way ends first, as
    /// the list takes the pointer; a closed window opens nothing.
    fn show_keys(&mut self) -> Result<()> {
        if self.client.closed() {
            return Ok(());
        }
        self.cancel_pointer()?;
        // The cancellation callback can quit the window.
        if self.client.closed() {
            return Ok(());
        }
        if self
            .view
            .open_keys_in(self.storage, self.handler.keys())
            .is_err()
        {
            self.handler.notice("key list storage refused");
        } else {
            self.cancel_keys();
        }
        self.moved();
        Ok(())
    }

    fn next_theme(&mut self) {
        if let Err(why) = self.theme.advance() {
            self.handler.notice(&why);
        }
        self.handler.theme_changed(self.theme.current());
    }

    fn act(&mut self, action: Action<'_>) -> Result<()> {
        match action {
            Action::Middle(x, y) => self.deliver_with(None, |handler, _| handler.middle(x, y))?,
            Action::Theme => self.next_theme(),
            Action::OpenKeys => self.show_keys()?,
            Action::Arm(key) => self.client.arm(key, self.clock),
            Action::CancelRepeat => self.client.cancel_repeat(),
            Action::Ignore => {}
            Action::Deliver { serial, input, arm } => {
                if matches!(input, Input::Focus(false)) {
                    self.cancel_paste(Cancel::Focus);
                }
                if let (Input::Key { chord, repeat }, Some(key)) = (input, self.latest) {
                    if !repeat {
                        if self.delivered.len() >= td_keyboard::repeat::MAX_DOWN {
                            return Err(td_alloc::string_in(
                                self.storage,
                                "keyboard: held-key budget",
                            )
                            .unwrap_or_default());
                        }
                        td_alloc::push_in(self.storage, &mut self.delivered, key)
                            .map_err(|_| String::new())?;
                    }
                    let held = self.client.pointer_state().1;
                    self.deliver_with(serial, |handler, board| {
                        handler.physical_key(key, chord, repeat, held, board)
                    })?;
                } else {
                    self.deliver_with(serial, |handler, clipboard| {
                        handler.input(input, clipboard)
                    })?;
                }
                if let Some(key) = self.view.arm_after_input(self.client.closed(), arm) {
                    self.client.arm(key, self.clock);
                }
            }
        }
        Ok(())
    }

    fn pointer(&mut self, event: crate::pointer::Event) -> Result<()> {
        let (entered, held) = self.client.pointer_state();
        let action = self.view.pointer_in(self.storage, event, entered, held)?;
        if let Action::Deliver {
            input: Input::Wheel { rows, columns },
            ..
        } = action
        {
            if held.control {
                return self.deliver_with(None, |handler, board| {
                    handler.control_wheel(rows, columns, board)
                });
            }
        }
        self.act(action)
    }

    /// Motion precedes Control hover, including on device loss.
    fn update_pointer(&mut self) -> Result<()> {
        self.moved();
        self.hover()
    }
}

impl<H: Handler, C: Host, T: Themes> TurnTarget for Session<'_, H, C, T> {
    fn closed(&self) -> bool {
        self.client.closed()
    }

    fn poll(&mut self, now: u64) -> Result<()> {
        let flow = self.handler.poll(now);
        self.after_handler(flow, Ok(()))
    }

    fn schedule_wait(&mut self, now: u64) {
        let wait = Turn::wait_ms(
            self.client.wait_ms(now),
            self.handler.wait_ms(now),
            self.board.pending(),
        );
        self.client.set_wait(wait);
    }

    fn receive_paste(&mut self, now: u64, turn: Turn) -> Result<()> {
        match self.board.paste.receive(
            turn,
            self.view.focused(),
            |incoming| incoming.expired(now),
            |incoming| incoming.read_step(self.storage, now),
            C::Incoming::into_bytes,
        ) {
            Ok(None) => {}
            Ok(Some(payload)) => self.deliver(payload.input())?,
            Err(notice) => self.handler.notice(notice.render(&mut [0; 128])),
        }
        Ok(())
    }

    fn send_copy(&mut self, now: u64, turn: Turn) {
        self.board.write(
            turn,
            |outgoing| outgoing.expired(now),
            |outgoing| outgoing.step(now),
            |why| self.handler.notice(why),
        );
    }

    fn repeat_key(&mut self, now: u64) -> Result<()> {
        let mut storage = [0; td_keyboard::keyboard::KEY_BYTES];
        if let Some(chord) = self.client.repeat_chord_into(now, &mut storage)? {
            let action = self.view.repeat_key(chord);
            self.act(action)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::Access;
    use crate::raster::{Raster, Surface};
    use crate::transfer::{BeginError, Receiver};

    #[derive(Default)]
    struct Display {
        retry: bool,
        closed: bool,
        serials: Vec<u32>,
        armed: Option<(u32, u64)>,
        waits: Vec<u64>,
        repeats: usize,
        held: Held,
        cancellations: usize,
        release: Option<u32>,
        submission: Option<crate::window::Submission>,
        requests: Vec<&'static str>,
        acknowledged: Vec<u32>,
    }

    impl Device for Display {
        type Incoming = Vec<u8>;
        type Outgoing = Send;
        type Error = &'static str;
        fn access(&self) -> Access {
            Access {
                device: true,
                focused: true,
            }
        }
        fn has_text(&self) -> bool {
            true
        }
        fn has_image(&self) -> bool {
            false
        }
        fn publish(&mut self, serial: u32) -> Result<()> {
            self.serials.push(serial);
            Ok(())
        }
        type Peer = ();
        fn begin_error(_: BeginError) -> Self::Error {
            "storage"
        }
        fn open(&mut self, _: Receiver) -> core::result::Result<(Vec<u8>, ()), Self::Error> {
            Ok((b"text".to_vec(), ()))
        }
        fn receive_text(&mut self, _: &()) -> Result<()> {
            Ok(())
        }
        fn receive_image(&mut self, _: &()) -> Result<String> {
            Err("disabled".into())
        }
    }
    impl Control for Display {
        fn closed(&self) -> bool {
            self.closed
        }
        fn withdraw(&mut self) -> Result<()> {
            Ok(())
        }
        fn scrub(&mut self) -> Result<()> {
            Ok(())
        }
        fn close(&mut self) {
            self.closed = true;
        }
    }
    impl Reader<&'static str> for Vec<u8> {
        fn expired(&self, now: u64) -> bool {
            now >= 30
        }
        fn read_step(
            &mut self,
            _: &dyn td_alloc::Reservations,
            now: u64,
        ) -> core::result::Result<bool, &'static str> {
            if self.expired(now) {
                Err("deadline")
            } else {
                Ok(true)
            }
        }
        fn into_bytes(self) -> core::result::Result<Vec<u8>, &'static str> {
            Ok(self)
        }
    }
    struct Send(u64, Source);
    impl Destination for Send {
        type Right = u64;
        type Error = ();
        fn begin(right: u64, text: Source, now: u64) -> Option<Self> {
            assert_eq!(now, 27);
            Some(Self(right, text))
        }
        fn expired(&self, now: u64) -> bool {
            now >= self.0
        }
        fn step(&mut self, now: u64) -> core::result::Result<bool, ()> {
            assert_eq!(&*self.1, "copy");
            if self.expired(now) {
                Err(())
            } else {
                Ok(true)
            }
        }
        fn cancel(self) -> core::result::Result<(), ()> {
            Ok(())
        }
    }
    impl Presenter for Display {
        fn ready(&self) -> bool {
            true
        }
        fn title(&mut self, _: &str) -> Result<()> {
            self.requests.push("title");
            Ok(())
        }
        fn app_id(&mut self, _: &str) -> Result<()> {
            self.requests.push("app");
            Ok(())
        }
        fn commit(&mut self) -> Result<()> {
            self.requests.push("commit");
            Ok(())
        }
        fn submit(
            &mut self,
            surface: Surface,
            _describe: bool,
            paint: &mut crate::window::PaintFrame<'_>,
        ) -> Result<crate::window::Submission> {
            use crate::window::Submission;
            let result = self.submission.unwrap_or(Submission::NoBuffer);
            if result != Submission::NoBuffer {
                paint(&mut vec![0; surface.width * surface.height * 4], None, None)?;
            }
            Ok(result)
        }
    }
    impl Host for Display {
        fn enable_pool_retry(&mut self) {
            self.retry = true;
        }
        fn acknowledge(&mut self, serial: u32) -> Result<()> {
            self.acknowledged.push(serial);
            Ok(())
        }
        fn wait_ms(&self, _: u64) -> u64 {
            100
        }
        fn set_wait(&mut self, millis: u64) {
            self.waits.push(millis);
        }
        fn repeat_chord_into<'a>(
            &mut self,
            _: u64,
            _: &'a mut [u8; td_keyboard::keyboard::KEY_BYTES],
        ) -> Result<Option<&'a str>> {
            self.repeats += 1;
            Ok(Some("a"))
        }
        fn arm(&mut self, key: u32, now: u64) {
            self.armed = Some((key, now));
        }
        fn cancel_repeat(&mut self) {
            self.cancellations += 1;
            self.armed = None;
        }
        fn take_release(&mut self) -> Option<u32> {
            self.release.take()
        }
        fn pointer_state(&self) -> (bool, Held) {
            (true, self.held)
        }
    }
    impl Themes for () {
        fn current(&self) -> &'static crate::theme::Theme {
            &crate::theme::SAND
        }
        fn advance(&mut self) -> Result<()> {
            Err("theme failed".into())
        }
    }

    #[derive(Default)]
    struct App {
        retry: bool,
        calls: Vec<&'static str>,
        help: bool,
        quit: bool,
    }
    impl Handler for App {
        fn theme_changed(&mut self, theme: &'static crate::theme::Theme) {
            self.calls.push(theme.name);
        }
        fn retry_live_pool_writes(&self) -> bool {
            self.retry
        }
        fn app_id(&self) -> &str {
            "test"
        }
        fn title(&self) -> &str {
            "test"
        }
        fn poll(&mut self, _: u64) -> Flow {
            Flow::Continue
        }
        fn wait_ms(&self, _: u64) -> u64 {
            55
        }
        fn needs_redraw(&self) -> bool {
            true
        }
        fn frame_submitted(&mut self, _: Surface) {
            self.calls.push("submitted");
        }
        fn paint(&mut self, _: &mut Raster<'_, '_>, _: Surface) -> Result<()> {
            self.calls.push("paint");
            Ok(())
        }
        fn motion(&mut self, at: Option<(i64, i64)>) {
            self.calls.push(if at.is_some() {
                "motion"
            } else {
                "motion ended"
            });
        }
        fn notice(&mut self, _: &str) {
            self.calls.push("notice");
        }
        fn take_show_keys(&mut self) -> bool {
            core::mem::take(&mut self.help)
        }
        fn cancel_keys(&mut self) {
            self.calls.push("cancel keys");
        }
        fn key_released(&mut self, _: u32, _: Held) {
            self.calls.push("release");
        }
        fn control_wheel(&mut self, rows: isize, columns: isize, _: &mut dyn Clipboard) -> Flow {
            assert_eq!((rows, columns), (-3, 0));
            self.calls.push("control wheel");
            Flow::Continue
        }
        fn input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) -> Flow {
            match input {
                Input::Key { repeat: false, .. } => {
                    self.calls.push("key");
                    assert_eq!(clipboard.copy("copy".into()), Ok(()));
                }
                Input::Key { repeat: true, .. } => {
                    assert_eq!(
                        clipboard.copy("copy".into()),
                        Err(crate::clipboard::Refusal::NoSerial)
                    );
                    self.calls.push("repeat");
                }
                Input::Paste(text) => {
                    assert_eq!(text, "text");
                    assert!(!clipboard.pasting());
                    assert_eq!(
                        clipboard.copy("copy".into()),
                        Err(crate::clipboard::Refusal::NoSerial)
                    );
                    self.calls.push("paste");
                }
                Input::Resize(_) => self.calls.push("resize"),
                Input::Hover(at) => {
                    self.calls
                        .push(if at.is_some() { "hover" } else { "hover ended" })
                }
                Input::CancelPointer => self.calls.push("cancel"),
                Input::Close | Input::Focus(false) => {
                    assert!(!clipboard.pasting());
                    self.calls.push(if input == Input::Close {
                        "close"
                    } else {
                        "blur"
                    });
                }
                _ => self.calls.push("input"),
            }
            if self.quit {
                Flow::Quit
            } else {
                Flow::Continue
            }
        }
    }

    fn run(check: impl FnOnce(&mut Session<'_, App, Display, ()>) -> Result<()>) -> Result<()> {
        let storage = td_alloc::Alloc::UNLIMITED;
        let mut app = App::default();
        let mut session = Session::new_in(&storage, &mut app, Display::default(), ())?;
        session.tick(27);
        check(&mut session)
    }

    #[test]
    fn session_retains_the_clock_and_retry_choice_across_callbacks() -> Result<()> {
        let storage = td_alloc::Alloc::UNLIMITED;
        for retry in [false, true] {
            let mut app = App {
                retry,
                ..App::default()
            };
            let mut session = Session::new_in(&storage, &mut app, Display::default(), ())?;
            assert_eq!(session.client.retry, retry);
            let message = Message {
                object: 1,
                opcode: 0,
                payload: Vec::new(),
            };
            session.tick(3);
            session.dispatch(&message, |_, _, now| {
                assert_eq!(now, 3);
                Ok(Handled::Done)
            })?;
            session.end_turn(7, false)?;
            assert_eq!(session.client.repeats, 0);
            session.dispatch(&message, |_, _, now| {
                assert_eq!(now, 7);
                Ok(Handled::Done)
            })?;
            session.end_turn(8, true)?;
            assert_eq!(session.client.repeats, 1);
        }
        Ok(())
    }

    fn drag(window: &mut Session<'_, App, Display, ()>) -> Result<()> {
        window.pointer(crate::pointer::Event::Button {
            serial: 3,
            button: 0x110,
            pressed: true,
        })
    }

    #[test]
    fn dispatch_routes_notices_and_rejects_unknown_events_before_pointer_updates() -> Result<()> {
        run(|window| {
            let message = Message {
                object: 123,
                opcode: 45,
                payload: Vec::new(),
            };
            assert_eq!(
                window.event(Handled::Unhandled, &message),
                Err("unexpected Wayland event 123:45".into())
            );
            assert_eq!(
                window.event(
                    Handled::GlobalRemoved {
                        id: 42,
                        required: true
                    },
                    &message
                ),
                Err("required Wayland global was removed".into())
            );
            assert!(window.handler.calls.is_empty());
            window.event(
                Handled::Keyboard(KeyboardEvent::Refused("key".into())),
                &message,
            )?;
            window.event(Handled::Primary(ClipboardEvent::Send(7)), &message)?;
            assert_eq!(window.handler.calls, ["notice", "motion"]);
            Ok(())
        })
    }

    #[test]
    fn a_request_to_close_or_a_lost_device_retires_the_paste_before_delivery() -> Result<()> {
        for seat in [true, false] {
            run(|window| {
                let focus = window.view.focus(true);
                window.act(focus)?;
                drag(window)?;
                window.deliver_with(None, |_, clipboard| {
                    assert_eq!(clipboard.paste(), Ok(()));
                    Flow::Continue
                })?;
                if seat {
                    window.seat_removed()?;
                } else {
                    window.capabilities(false, false)?;
                }
                window.seat_removed()?;
                assert_eq!(
                    window.handler.calls,
                    ["input", "input", "cancel", "notice", "blur"]
                );
                assert!(!window.view.focused());
                Ok(())
            })?;
        }
        run(|window| {
            window.deliver_with(None, |_, clipboard| {
                assert_eq!(clipboard.paste(), Ok(()));
                Flow::Continue
            })?;
            window.close_requested()?;
            window.close_requested()?;
            assert_eq!(window.handler.calls, ["notice", "close", "close"]);
            assert!(!window.client.closed);
            Ok(())
        })
    }

    #[test]
    fn control_on_a_wheel_frame_selects_the_alternate_handler() -> Result<()> {
        run(|window| {
            use crate::pointer::Event;
            for control in [true, false] {
                window.client.held.control = control;
                window.pointer(Event::Discrete(0, -1))?;
                window.pointer(Event::Frame)?;
            }
            assert_eq!(window.handler.calls, ["control wheel", "input"]);
            Ok(())
        })
    }

    #[test]
    fn a_deferred_frame_ends_motion_before_control_hover() -> Result<()> {
        run(|window| {
            window.client.held.control = true;
            window.update_pointer()?;
            window.client.submission = Some(crate::window::Submission::Deferred);
            window.draw()?;
            window.draw()?;
            assert_eq!(
                window.handler.calls,
                [
                    "motion",
                    "hover",
                    "paint",
                    "motion ended",
                    "hover ended",
                    "paint"
                ]
            );
            Ok(())
        })
    }

    #[test]
    fn a_deferred_frame_cancels_old_input_once_and_waits_for_the_callback() -> Result<()> {
        use crate::window::Submission;
        run(|window| {
            window.configure(Some((40, 30)), 1)?;
            drag(window)?;
            window.deliver_with(None, |_, clipboard| {
                assert_eq!(clipboard.paste(), Ok(()));
                Flow::Continue
            })?;
            window.act(Action::Arm(3))?;
            window.draw()?;
            assert!(window.board.pending());
            assert_eq!(window.client.armed, Some((3, 27)));
            window.client.submission = Some(Submission::Deferred);
            window.draw()?;
            assert!(window.view.frame.paused());
            assert!(!window.board.pending());
            assert_eq!(window.client.armed, None);
            window.draw()?;
            window.client.submission = Some(Submission::Presented);
            window.draw()?;
            assert!(window.view.frame.paused());
            assert_eq!(window.client.cancellations, 1);
            assert_eq!(
                window.handler.calls,
                [
                    "resize",
                    "input",
                    "paint",
                    "cancel",
                    "notice",
                    "paint",
                    "paint",
                    "submitted"
                ]
            );
            window.event(
                Handled::FrameDone,
                &Message {
                    object: 3,
                    opcode: 0,
                    payload: Vec::new(),
                },
            )?;
            assert!(!window.view.frame.paused());
            Ok(())
        })
    }

    #[test]
    fn only_a_changed_surface_cancels_a_drag_but_every_configure_is_acknowledged() -> Result<()> {
        run(|window| {
            window.bind()?;
            assert_eq!(window.client.requests, ["title", "app", "commit"]);
            drag(window)?;
            window.configure(None, 1)?;
            window.configure(Some((i32::MAX, 0)), 2)?;
            window.configure(Some((123, 87)), 3)?;
            window.configure(Some((123, 87)), 4)?;
            assert_eq!(window.client.acknowledged, [1, 2, 3, 4]);
            assert_eq!(
                window.handler.calls,
                ["resize", "input", "notice", "cancel", "resize"]
            );
            Ok(())
        })
    }

    #[test]
    fn a_pending_paste_caps_the_busy_wait_then_precedes_idle_repeat() -> Result<()> {
        run(|window| {
            let focus = window.view.focus(true);
            window.act(focus)?;
            window.deliver_with(None, |_, clipboard| {
                assert_eq!(clipboard.paste(), Ok(()));
                Flow::Continue
            })?;
            window.end_turn(27, false)?;
            assert_eq!(window.client.waits, [10]);
            assert_eq!(window.client.repeats, 0);
            window.end_turn(29, true)?;
            assert_eq!(window.handler.calls, ["input", "paste", "repeat"]);
            assert_eq!(window.client.repeats, 1);
            assert_eq!(window.client.waits, [10, 55]);
            Ok(())
        })
    }

    #[test]
    fn paste_waits_for_idle_but_not_past_its_deadline() -> Result<()> {
        for (turn, now, expected) in [(Turn::Idle, 29, "paste"), (Turn::Busy, 30, "notice")] {
            run(|window| {
                let focus = window.view.focus(true);
                window.act(focus)?;
                window.deliver_with(Some(1), |_, clipboard| {
                    assert_eq!(clipboard.paste(), Ok(()));
                    Flow::Continue
                })?;
                window.receive_paste(28, Turn::Busy)?;
                assert!(window.board.pending());
                window.receive_paste(now, turn)?;
                assert!(!window.board.pending());
                assert_eq!(window.handler.calls, ["input", expected]);
                assert!(window.client.serials.is_empty());
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn cancelled_sources_keep_an_accepted_send_until_completion_or_expiry() -> Result<()> {
        for (turn, now, failed) in [(Turn::Idle, 29, false), (Turn::Busy, 30, true)] {
            run(|window| {
                window.deliver_with(Some(1), |_, clipboard| {
                    assert_eq!(clipboard.copy("copy".into()), Ok(()));
                    Flow::Continue
                })?;
                window.clipboard(ClipboardEvent::Send(30));
                window.clipboard(ClipboardEvent::Cancelled);
                window.send_copy(28, Turn::Busy);
                assert!(window.board.pending());
                window.send_copy(now, turn);
                assert!(!window.board.pending());
                assert_eq!(window.handler.calls.len(), usize::from(failed));
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn physical_press_storage_stays_bounded_and_a_deferred_frame_clears_it() -> Result<()> {
        run(|window| {
            let msg = Message {
                object: 1,
                opcode: 0,
                payload: Vec::new(),
            };
            window.event(Handled::Keyboard(KeyboardEvent::Focus(true)), &msg)?;
            let press = |key| {
                Handled::Keyboard(KeyboardEvent::Key {
                    key,
                    serial: 7,
                    stroke: td_keyboard::keyboard::Stroke {
                        chord: "a".into(),
                        repeat: false,
                        text: Some('a'),
                    },
                })
            };
            let max = td_keyboard::repeat::MAX_DOWN as u32;
            for key in 0..max {
                window.event(press(key), &msg)?;
            }
            // Even an inconsistent host cannot grow the keyboard's bound.
            assert!(window.event(press(max), &msg).is_err());
            window.client.release = Some(1);
            window.event(Handled::Done, &msg)?;
            window.event(press(max), &msg)?;
            window.client.submission = Some(crate::window::Submission::Deferred);
            window.draw()?;
            window.draw()?;
            window.event(Handled::FrameDone, &msg)?;
            window.client.release = Some(max);
            window.event(Handled::Done, &msg)?;
            assert_eq!(
                window
                    .handler
                    .calls
                    .iter()
                    .filter(|&&c| c == "release")
                    .count(),
                1
            );
            assert_eq!(
                window
                    .handler
                    .calls
                    .iter()
                    .filter(|&&c| c == "cancel keys")
                    .count(),
                1
            );
            assert_eq!(window.client.serials.len(), max as usize + 1);
            Ok(())
        })
    }

    #[test]
    fn only_a_key_that_returns_to_the_handler_arms_repeat() -> Result<()> {
        for (quit, help, armed) in [
            (false, false, Some((13, 27))),
            (true, false, None),
            (false, true, None),
        ] {
            run(|window| {
                window.act(Action::Theme)?;
                window.handler.quit = quit;
                window.handler.help = help;
                window.act(Action::Deliver {
                    serial: Some(7),
                    input: Input::Key {
                        chord: "a",
                        repeat: false,
                    },
                    arm: Some(13),
                })?;
                assert_eq!(window.client.serials, [7]);
                assert_eq!(window.client.armed, armed);
                assert_eq!(window.view.help().is_open(), help);
                assert_eq!(window.client.closed, quit);
                assert_eq!(window.handler.calls, ["notice", "sand", "key"]);
                Ok(())
            })?;
        }
        Ok(())
    }
}
