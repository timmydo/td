//! One Wayland connection: requests out, events in, and the bookkeeping
//! every wait needs — answering pings, acknowledging configures, noting
//! buffer releases, and telling a protocol error or a closed socket apart
//! from the event a caller waits for.

use crate::fail::{Fail, Res};
use crate::wire::{self, Args, Request};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Instant;

/// The core objects' fixed ids and opcodes.
pub const DISPLAY: u32 = 1;
const DISPLAY_SYNC: u16 = 0;
const DISPLAY_GET_REGISTRY: u16 = 1;
const DISPLAY_ERROR: u16 = 0;
const DISPLAY_DELETE_ID: u16 = 1;
const REGISTRY_BIND: u16 = 0;
const REGISTRY_GLOBAL: u16 = 0;
const CALLBACK_DONE: u16 = 0;
const WM_BASE_PONG: u16 = 3;
const WM_BASE_PING: u16 = 0;
const XDG_SURFACE_ACK: u16 = 4;
const XDG_SURFACE_CONFIGURE: u16 = 0;
const BUFFER_RELEASE: u16 = 0;

/// An event's body is kept up to this many bytes: every event the probe
/// reads is far shorter, and a longer one (an error's message) is cut.
const BODY: usize = 512;
/// Objects of one kind a connection tracks.
const TRACKED: usize = 64;

/// One event, its body copied out of the read buffer.
pub struct Event {
    pub object: u32,
    pub opcode: u16,
    body: [u8; BODY],
    len: usize,
}

impl Event {
    pub fn args(&self) -> Args<'_> {
        Args::new(self.body.get(..self.len).unwrap_or_default())
    }
}

/// How a wait ended.
#[derive(Debug, Eq, PartialEq)]
pub enum Outcome<T> {
    Got(T),
    /// `wl_display.error` on `object` with `code`.
    Error {
        object: u32,
        code: u32,
    },
    /// The compositor closed the connection.
    Closed,
    TimedOut,
}

/// The globals the probe binds, each its name and version.
#[derive(Clone, Copy, Default)]
pub struct Globals {
    pub compositor: Option<(u32, u32)>,
    pub subcompositor: Option<(u32, u32)>,
    pub wm_base: Option<(u32, u32)>,
    pub dmabuf: Option<(u32, u32)>,
}

/// A small set of object ids with a count each.
struct Tracked {
    ids: [(u32, u32); TRACKED],
    len: usize,
}

impl Tracked {
    const fn new() -> Tracked {
        Tracked {
            ids: [(0, 0); TRACKED],
            len: 0,
        }
    }

    fn add(&mut self, id: u32) -> Res<()> {
        let slot = self
            .ids
            .get_mut(self.len)
            .ok_or(Fail::new("too many tracked objects"))?;
        *slot = (id, 0);
        self.len += 1;
        Ok(())
    }

    fn count(&self, id: u32) -> Option<u32> {
        self.ids
            .get(..self.len)?
            .iter()
            .find(|(known, _)| *known == id)
            .map(|(_, count)| *count)
    }

    fn bump(&mut self, id: u32) -> bool {
        let Some(live) = self.ids.get_mut(..self.len) else {
            return false;
        };
        match live.iter_mut().find(|(known, _)| *known == id) {
            Some((_, count)) => {
                *count = count.saturating_add(1);
                true
            }
            None => false,
        }
    }
}

pub struct Conn {
    stream: UnixStream,
    next_id: u32,
    buf: [u8; 2 * wire::MAX_MESSAGE],
    have: usize,
    registry: u32,
    wm_base: u32,
    xdg_surfaces: Tracked,
    buffers: Tracked,
    pub globals: Globals,
}

impl Conn {
    /// Connect, list the globals and bind the four the probe uses, at the
    /// versions it speaks.
    pub fn open(path: &Path, deadline: Instant) -> Res<Conn> {
        let stream = UnixStream::connect(path).map_err(|e| Fail::io("connect to Wayland", &e))?;
        let mut conn = Conn {
            stream,
            next_id: 2,
            buf: [0; 2 * wire::MAX_MESSAGE],
            have: 0,
            registry: 0,
            wm_base: 0,
            xdg_surfaces: Tracked::new(),
            buffers: Tracked::new(),
            globals: Globals::default(),
        };
        let registry = conn.new_id();
        conn.send(Request::new(DISPLAY, DISPLAY_GET_REGISTRY).uint(registry))?;
        let done = conn.new_id();
        conn.send(Request::new(DISPLAY, DISPLAY_SYNC).uint(done))?;
        let mut globals = Globals::default();
        let listed = conn.wait(deadline, |event| {
            if event.object == registry && event.opcode == REGISTRY_GLOBAL {
                let mut args = event.args();
                let (Some(name), Some(interface), Some(version)) =
                    (args.uint(), args.string(), args.uint())
                else {
                    return None;
                };
                let slot = match interface {
                    "wl_compositor" => &mut globals.compositor,
                    "wl_subcompositor" => &mut globals.subcompositor,
                    "xdg_wm_base" => &mut globals.wm_base,
                    "zwp_linux_dmabuf_v1" => &mut globals.dmabuf,
                    _ => return None,
                };
                *slot = Some((name, version));
                return None;
            }
            (event.object == done && event.opcode == CALLBACK_DONE).then_some(())
        })?;
        if listed != Outcome::Got(()) {
            return Err(Fail::new("the registry was not listed"));
        }
        conn.globals = globals;
        conn.registry = registry;
        Ok(conn)
    }

    pub fn new_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    pub fn send(&mut self, mut request: Request) -> Res<()> {
        let bytes = request.finish().ok_or(Fail::new("a request overflowed"))?;
        self.stream
            .write_all(bytes)
            .map_err(|e| Fail::io("send a request", &e))
    }

    pub fn send_fd(&mut self, mut request: Request, fd: &impl AsRawFd) -> Res<()> {
        let bytes = request.finish().ok_or(Fail::new("a request overflowed"))?;
        crate::sys::send_with_fd(&self.stream, bytes, fd.as_raw_fd())
            .map_err(|e| Fail::io("send a descriptor", &e))
    }

    /// Bind global `name` as `interface` at `version`; xdg_wm_base is
    /// remembered so its pings are answered.
    pub fn bind(&mut self, global: (u32, u32), interface: &str, version: u32) -> Res<u32> {
        let id = self.new_id();
        self.send(
            Request::new(self.registry, REGISTRY_BIND)
                .uint(global.0)
                .string(interface)
                .uint(version)
                .uint(id),
        )?;
        if interface == "xdg_wm_base" {
            self.wm_base = id;
        }
        Ok(id)
    }

    /// Note an xdg_surface, whose configures every wait acknowledges.
    pub fn track_xdg_surface(&mut self, id: u32) -> Res<()> {
        self.xdg_surfaces.add(id)
    }

    /// How many configures `xdg_surface` has had acknowledged.
    pub fn configures(&self, xdg_surface: u32) -> u32 {
        self.xdg_surfaces.count(xdg_surface).unwrap_or(0)
    }

    /// Note a wl_buffer, whose releases every wait counts.
    pub fn track_buffer(&mut self, id: u32) -> Res<()> {
        self.buffers.add(id)
    }

    /// How many times `buffer` has been released.
    pub fn releases(&self, buffer: u32) -> u32 {
        self.buffers.count(buffer).unwrap_or(0)
    }

    /// The next event, or `None` when the compositor closed the connection
    /// or the deadline passed (`timed_out` says which).
    fn read_event(&mut self, deadline: Instant) -> Res<Result<Event, bool>> {
        loop {
            if let Some(header) = wire::header(self.buf.get(..self.have).unwrap_or_default()) {
                if self.have >= header.size {
                    let body = self
                        .buf
                        .get(wire::HEADER..header.size)
                        .ok_or(Fail::new("an event's body is out of range"))?;
                    let mut event = Event {
                        object: header.object,
                        opcode: header.opcode,
                        body: [0; BODY],
                        len: body.len().min(BODY),
                    };
                    if let (Some(slot), Some(from)) =
                        (event.body.get_mut(..event.len), body.get(..event.len))
                    {
                        slot.copy_from_slice(from);
                    }
                    self.buf.copy_within(header.size..self.have, 0);
                    self.have -= header.size;
                    return Ok(Ok(event));
                }
            } else if self.have >= wire::HEADER {
                return Err(Fail::new("the compositor sent a malformed event"));
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(Err(true));
            };
            if left.is_zero() {
                return Ok(Err(true));
            }
            self.stream
                .set_read_timeout(Some(left))
                .map_err(|e| Fail::io("set a read timeout", &e))?;
            let free = self
                .buf
                .get_mut(self.have..)
                .ok_or(Fail::new("the read buffer is full"))?;
            match self.stream.read(free) {
                Ok(0) => return Ok(Err(false)),
                Ok(count) => self.have += count,
                Err(error) => match error.kind() {
                    ErrorKind::WouldBlock | ErrorKind::TimedOut => return Ok(Err(true)),
                    ErrorKind::Interrupted => {}
                    ErrorKind::ConnectionReset | ErrorKind::BrokenPipe => return Ok(Err(false)),
                    _ => return Err(Fail::io("read an event", &error)),
                },
            }
        }
    }

    /// Read events until `until` takes one, a protocol error, the socket
    /// closing or the deadline. Pings are answered, configures acknowledged
    /// and releases counted on the way.
    pub fn wait<T>(
        &mut self,
        deadline: Instant,
        mut until: impl FnMut(&Event) -> Option<T>,
    ) -> Res<Outcome<T>> {
        loop {
            let event = match self.read_event(deadline)? {
                Ok(event) => event,
                Err(true) => return Ok(Outcome::TimedOut),
                Err(false) => return Ok(Outcome::Closed),
            };
            if event.object == DISPLAY && event.opcode == DISPLAY_ERROR {
                let mut args = event.args();
                let (Some(object), Some(code)) = (args.uint(), args.uint()) else {
                    return Err(Fail::new("a malformed protocol error"));
                };
                return Ok(Outcome::Error { object, code });
            }
            if event.object == DISPLAY && event.opcode == DISPLAY_DELETE_ID {
                continue;
            }
            if event.object == self.wm_base && event.opcode == WM_BASE_PING {
                let serial = event.args().uint().ok_or(Fail::new("a malformed ping"))?;
                self.send(Request::new(self.wm_base, WM_BASE_PONG).uint(serial))?;
                continue;
            }
            if event.opcode == XDG_SURFACE_CONFIGURE
                && self.xdg_surfaces.count(event.object).is_some()
            {
                let serial = event
                    .args()
                    .uint()
                    .ok_or(Fail::new("a malformed configure"))?;
                self.send(Request::new(event.object, XDG_SURFACE_ACK).uint(serial))?;
                self.xdg_surfaces.bump(event.object);
            } else if event.opcode == BUFFER_RELEASE {
                self.buffers.bump(event.object);
            }
            if let Some(value) = until(&event) {
                return Ok(Outcome::Got(value));
            }
        }
    }

    /// A round trip: `wl_display.sync` and its callback's `done`.
    pub fn sync(&mut self, deadline: Instant) -> Res<Outcome<()>> {
        let done = self.new_id();
        self.send(Request::new(DISPLAY, DISPLAY_SYNC).uint(done))?;
        self.wait(deadline, |event| {
            (event.object == done && event.opcode == CALLBACK_DONE).then_some(())
        })
    }

    /// Wait for callback `callback`'s `done`.
    pub fn done(&mut self, callback: u32, deadline: Instant) -> Res<Outcome<()>> {
        self.wait(deadline, |event| {
            (event.object == callback && event.opcode == CALLBACK_DONE).then_some(())
        })
    }
}
