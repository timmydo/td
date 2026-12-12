//! Route one driven request without a transport or renderer.

use super::{
    parse, Capture, CustomReply, Input, Outcome, OutcomeReply, Request, StateReply, ARGUMENTS,
    KEY_BYTES,
};
use crate::control::{
    self,
    actions::{Binding, Listing},
    Error, ErrorCode,
};
use td_std::string::String;

/// An action or input whose outcome already has reply storage.
pub enum Command<'a> {
    Action(&'a str, &'a [&'a str]),
    Input(Input<'a>),
}

/// The parts of driven dispatch that depend on a particular application.
pub trait Target {
    type Error: From<Error> + ErrorCode;
    /// Caller-owned storage for readback across requests.
    type Scratch: ?Sized;

    fn bindings(&self) -> &[Binding];
    fn reply_reservations(&self) -> &dyn td_alloc::Reservations;
    fn state(&self, reply: StateReply<'_>) -> Result<(), Self::Error>;
    /// Check rendering limits before admitting an outcome.
    fn validate_resize(&self, width: usize, height: usize, scale: u8) -> control::Result<()>;
    /// The action name is bound. The application checks its arguments.
    fn apply(&mut self, command: Command<'_>) -> Result<Outcome, Self::Error>;
    /// Append a complete success for the current scene.
    fn capture(
        &self,
        scratch: &mut Self::Scratch,
        request: Capture,
        id: u64,
        out: &mut String,
    ) -> Result<(), Self::Error>;
    /// Handle a verb outside the generic set or return a protocol error.
    fn request(
        &mut self,
        name: &str,
        arguments: &[&str],
        reply: CustomReply<'_>,
    ) -> Result<(), Self::Error>;
}

/// Replace the caller's reply, including on refusal. Reserve an outcome
/// after validating the command and before delivering it to the target.
pub fn request_into<T: Target>(
    target: &mut T,
    scratch: &mut T::Scratch,
    input: &[u8],
    out: &mut String,
) {
    control::respond_into(input, out, |line, out| {
        let (id, name) = (line.id, line.name);
        let mut fields = [""; ARGUMENTS];
        let arguments = line.arguments_into(&mut fields)?;
        let mut storage = [0; KEY_BYTES];
        let command = match parse(name, arguments, &mut storage)? {
            Request::State => {
                return target.state(StateReply::new(id, out, target.reply_reservations()));
            }
            Request::Actions => {
                return Ok(Listing(target.bindings()).append_ok(
                    target.reply_reservations(),
                    out,
                    id,
                )?);
            }
            Request::Action(action, rest) => {
                if !target.bindings().iter().any(|b| b.name == action) {
                    return Err(Error::Protocol.into());
                }
                Command::Action(action, rest)
            }
            Request::Input(input) => {
                if let Input::Resize {
                    width,
                    height,
                    scale,
                } = input
                {
                    target.validate_resize(width, height, scale)?;
                }
                Command::Input(input)
            }
            Request::Capture(request) => return target.capture(scratch, request, id, out),
            Request::Custom(name, arguments) => {
                return target.request(name, arguments, CustomReply::new(id, out));
            }
        };
        let reply = OutcomeReply::reserve(target.reply_reservations(), out, id)?;
        let outcome = target.apply(command)?;
        Ok(reply.send(outcome)?)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Counter {
        admission: td_alloc::Alloc,
        calls: usize,
    }

    impl Target for Counter {
        type Error = Error;
        type Scratch = usize;

        fn bindings(&self) -> &[Binding] {
            &[Binding {
                name: "add",
                chord: None,
                arguments: "",
                help: "Increment",
            }]
        }

        fn reply_reservations(&self) -> &dyn td_alloc::Reservations {
            &self.admission
        }

        fn state(&self, reply: StateReply<'_>) -> control::Result<()> {
            reply.send(self.calls)
        }

        fn validate_resize(&self, width: usize, height: usize, scale: u8) -> control::Result<()> {
            match (width, height, scale) {
                (8, 4, 1) => Ok(()),
                _ => Err(Error::Protocol),
            }
        }

        fn apply(&mut self, command: Command<'_>) -> control::Result<Outcome> {
            self.calls += 1;
            match command {
                Command::Action("add", []) => Ok(Outcome::Changed),
                Command::Input(Input::Resize { .. }) => Ok(Outcome::Ignored),
                _ => Err(Error::Protocol),
            }
        }

        fn capture(
            &self,
            scratch: &mut usize,
            request: Capture,
            id: u64,
            out: &mut String,
        ) -> control::Result<()> {
            *scratch += 1;
            assert_eq!(request, Capture::Text);
            super::super::Readback::Text {
                rows: 1,
                columns: 1,
            }
            .reply(id, 1)?
            .append_text(&self.admission, out, "x".chars())
        }

        fn request(
            &mut self,
            name: &str,
            arguments: &[&str],
            reply: CustomReply<'_>,
        ) -> control::Result<()> {
            assert_eq!((name, arguments), ("extra", &["a", ""][..]));
            reply.send(&self.admission, "extra")
        }
    }

    #[test]
    fn validate_then_reserve_then_deliver() {
        let mut target = Counter {
            admission: td_alloc::Alloc::new(0),
            calls: 0,
        };
        for (verb, code) in [
            ("action\tmissing", "protocol"),
            ("resize\t8\t4\t2", "protocol"),
            ("action\tadd", "limit"),
            ("resize\t8\t4\t1", "limit"),
        ] {
            let mut out = String::new();
            request_into(
                &mut target,
                &mut 0,
                format!("1\t4\t{verb}").as_bytes(),
                &mut out,
            );
            assert!(out.starts_with(&format!("1\t4\terror\t{code}\t")), "{out}");
        }
        assert_eq!(target.calls, 0);

        target.admission = td_alloc::Alloc::new(1);
        let mut out = String::new();
        request_into(&mut target, &mut 0, b"1\t4\taction\tadd", &mut out);
        assert_eq!(out, "1\t4\tok\tchanged");
        request_into(&mut target, &mut 0, b"1\t5\tresize\t8\t4\t1", &mut out);
        assert_eq!(out, "1\t5\tok\tignored");
        assert_eq!(target.calls, 2);
    }

    #[test]
    fn reads_and_extensions_bypass_command_dispatch() {
        let mut target = Counter {
            admission: td_alloc::Alloc::UNLIMITED,
            calls: 0,
        };
        let mut reads = 0;
        let mut out = String::new();
        for (verb, body) in [
            ("state", "0"),
            ("extra\ta\t", "extra"),
            ("text", "1\t1\t78"),
        ] {
            request_into(
                &mut target,
                &mut reads,
                format!("1\t3\t{verb}").as_bytes(),
                &mut out,
            );
            assert_eq!(out, format!("1\t3\tok\t{body}"));
        }
        request_into(&mut target, &mut reads, b"1\t7\ttext\tx", &mut out);
        assert!(out.starts_with("1\t7\terror\tprotocol\t"));
        assert_eq!(reads, 1);
        assert_eq!(target.calls, 0);
    }
}
