//! A widget window borrowed for one event, turn or draw.
use crate::clipboard::{Cancel, Device, Transfers, WindowClipboard};
use crate::window::{
    finish_callback, Clipboard, Control, Flow, Handler, Input, PointerContext, View,
};
use td_keyboard::keyboard::Held;
use td_std::string::String;

type Result<T> = core::result::Result<T, String>;

pub trait Host: Device + Control {
    type SendError;
    fn cancel_send(transfer: Self::Outgoing) -> core::result::Result<(), Self::SendError>;
    fn pointer_state(&self) -> (bool, Held);
}

/// All callbacks in one operation share the same clock sample.
pub struct Session<'a, H, C: Host> {
    pub client: &'a mut C,
    pub handler: &'a mut H,
    pub view: &'a mut View,
    pub board: &'a mut Transfers<C::Incoming, C::Outgoing>,
    pub clock: u64,
    pub storage: &'a dyn td_alloc::Reservations,
}

impl<H: Handler, C: Host> Session<'_, H, C> {
    /// Hands the handler an input, unless the window is closed: a handler
    /// that quit hears nothing more, not even the resize or focus loss
    /// that followed the input it quit on. A clipboard request the
    /// connection refused is the loop's error once the input is handled.
    pub fn deliver(&mut self, input: Input<'_>) -> Result<()> {
        self.deliver_with(None, |handler, clipboard| handler.input(input, clipboard))
    }

    /// `deliver`, the handler told by `tell`, and the same edges asked
    /// after it.
    pub fn deliver_with(
        &mut self,
        serial: Option<u32>,
        tell: impl FnOnce(&mut H, &mut dyn Clipboard) -> Flow,
    ) -> Result<()> {
        if self.client.closed() {
            return Ok(());
        }
        let mut clipboard =
            WindowClipboard::new_in(self.storage, self.client, self.board, serial, self.clock);
        let flow = tell(self.handler, &mut clipboard);
        let result = clipboard.finish(|message| self.handler.notice(message));
        self.after_handler(flow, result)
    }

    /// Take the same requests after input and after polling.
    pub fn after_handler(&mut self, flow: Flow, result: Result<()>) -> Result<()> {
        if finish_callback(
            self.client,
            self.handler,
            self.board,
            C::cancel_send,
            flow,
            result,
        )? {
            self.show_keys()?;
        }
        Ok(())
    }

    pub fn cancel_paste(&mut self, reason: Cancel) {
        self.board
            .cancel_paste(reason, |why| self.handler.notice(why));
    }

    /// Ends a held button without a release.
    pub fn cancel_pointer(&mut self) -> Result<()> {
        if self.view.pointer.cancel() {
            self.deliver(Input::CancelPointer)?;
        }
        Ok(())
    }

    pub fn reset_pointer(&mut self) -> Result<()> {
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
    pub fn show_keys(&mut self) -> Result<()> {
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
        }
        self.moved();
        Ok(())
    }

    /// Motion precedes Control hover, including on device loss.
    pub fn update_pointer(&mut self) -> Result<()> {
        self.moved();
        self.hover()
    }
}
