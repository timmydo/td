//! One named, non-terminal virtio console port for the td-vm supervisor.
use crate::{
    invalid,
    modern::{Backend, Function, Queue},
    virtio::{part, store, Descriptor, QUEUE},
};
use std::{
    fs::{File, Permissions},
    io::{self, Read, Write},
    os::unix::{
        fs::{FileExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
};

pub(super) type Device = Function<Port, 4>;

// Even a whole maximum-sized td-vm wire frame fits in one guest write.
const MAX_TX: usize = 131_200;
const NAME: &[u8] = b"org.td.vm.1";
const DEVICE_READY: u16 = 0;
const PORT_ADD: u16 = 1;
const PORT_READY: u16 = 3;
const PORT_OPEN: u16 = 6;
const PORT_NAME: u16 = 7;

#[derive(Default, PartialEq, Eq)]
enum State {
    #[default]
    Initial,
    Add,
    Added,
    Name,
    Open,
    Active,
}

#[derive(Default)]
pub(super) struct Port {
    state: State,
    guest_open: bool,
    generation: u64,
}

impl Backend<4> for Port {
    const ID: u16 = 3;
    const REQUIRED: u32 = 1 << 1; // MULTIPORT supplies the control queues.
    const CLASS: [u8; 4] = [1, 0, 0x80, 7];
    const CONFIG_LEN: usize = 12;

    fn config(&mut self, offset: usize, data: &mut [u8], write: bool) {
        if !write {
            data.fill(0);
            if let Some(byte) = 4usize.checked_sub(offset).and_then(|i| data.get_mut(i)) {
                *byte = 1; // max_nr_ports
            }
        }
    }

    fn reset(&mut self) {
        self.state = State::Initial;
        self.guest_open = false;
        self.generation = self.generation.wrapping_add(1);
    }

    fn bus_master(&mut self, enabled: bool) {
        if !enabled {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    fn notify(&mut self, queue: u32, queues: &mut [Queue; 4], mem: &File) -> io::Result<bool> {
        if !matches!(queue, 2 | 3) {
            return Ok(false);
        }
        let [_, _, rx, tx] = queues;
        let mut irq = false;
        if tx.enabled {
            irq |= tx.cursor.drain(mem, tx.ring, QUEUE, |chain| {
                let mut msg = [0; 8];
                if read_chain(mem, chain, &mut msg)? != msg.len() {
                    return Err(invalid("short VM port command"));
                }
                let id = u32::from_le_bytes(part(&msg, 0)?);
                let event = u16::from_le_bytes(part(&msg, 4)?);
                let value = u16::from_le_bytes(part(&msg, 6)?);
                match (id, event, value) {
                    (u32::MAX, DEVICE_READY, 1) if self.state == State::Initial => {
                        self.state = State::Add
                    }
                    (0, PORT_READY, 1) if self.state == State::Added => self.state = State::Name,
                    (0, PORT_OPEN, 0 | 1) => {
                        self.guest_open = value == 1;
                        if !self.guest_open {
                            self.generation = self.generation.wrapping_add(1);
                        }
                    }
                    _ => (),
                }
                Ok(0)
            })?;
        }
        // Linux can post fresh control buffers after kicking the command.
        while rx.enabled {
            let (event, next) = match self.state {
                State::Add => (PORT_ADD, State::Added),
                State::Name => (PORT_NAME, State::Open),
                State::Open => (PORT_OPEN, State::Active),
                _ => break,
            };
            let Some(interrupt) = rx.cursor.drain_batch(mem, rx.ring, 1, 1, |chain| {
                let mut msg = [0; 8 + NAME.len()];
                store(&mut msg, 4, &event.to_le_bytes())?;
                store(&mut msg, 6, &1u16.to_le_bytes())?;
                let data = if event == PORT_NAME {
                    store(&mut msg, 8, NAME)?;
                    msg.as_slice()
                } else {
                    msg.get(..8).ok_or_else(|| invalid("VM port header"))?
                };
                let n = write_chain(mem, chain, data)?;
                if n != data.len() {
                    return Err(invalid("short VM port control buffer"));
                }
                Ok(n as u32)
            })?
            else {
                break;
            };
            irq |= interrupt;
            self.state = next;
        }
        Ok(irq)
    }
}

fn read_chain(mem: &File, chain: &[Descriptor], mut buf: &mut [u8]) -> io::Result<usize> {
    let capacity = buf.len();
    for d in chain {
        if d.flags & 2 != 0 {
            return Err(invalid("writable VM port transmit descriptor"));
        }
        let (dest, rest) = buf
            .split_at_mut_checked(d.len as usize)
            .ok_or_else(|| invalid("oversize VM port message"))?;
        mem.read_exact_at(dest, d.addr)?;
        buf = rest;
    }
    Ok(capacity - buf.len())
}

fn write_chain(mem: &File, chain: &[Descriptor], mut buf: &[u8]) -> io::Result<usize> {
    let len = buf.len();
    for d in chain {
        if d.flags & 2 == 0 {
            return Err(invalid("read-only VM port receive descriptor"));
        }
        let (src, rest) = buf.split_at((d.len as usize).min(buf.len()));
        mem.write_all_at(src, d.addr)?;
        buf = rest;
    }
    Ok(len - buf.len())
}

pub(super) fn listen(endpoint: &crate::endpoint::Endpoint<'_>) -> io::Result<UnixListener> {
    let path = endpoint.bind_path()?;
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

// The relay stays open to the guest. The supervisor serializes clients
// and reconnects for each conversation, including after a timeout.
pub(super) struct Relay {
    client: Option<UnixStream>,
    generation: u64,
    input: [u8; 4096],
    incoming: std::ops::Range<usize>,
    output: [u8; MAX_TX],
    outgoing: std::ops::Range<usize>,
}

impl Relay {
    pub(super) fn new() -> Self {
        Self {
            client: None,
            generation: 0,
            input: [0; 4096],
            incoming: 0..0,
            output: [0; MAX_TX],
            outgoing: 0..0,
        }
    }

    fn set_client(&mut self, client: Option<UnixStream>) {
        self.client = client;
        self.incoming = 0..0;
        self.outgoing = 0..0;
    }

    // Socket I/O runs outside the bus lock.
    pub(super) fn poll(&mut self, listener: &UnixListener) -> io::Result<()> {
        // Prefer the latest queued supervisor connection without allowing
        // a continuous stream of connects to starve either data queue.
        for _ in 0..16 {
            match listener.accept() {
                Ok((client, _)) => {
                    client.set_nonblocking(true)?;
                    self.set_client(Some(client));
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => continue,
                // ENFILE and EMFILE can clear while the guest keeps running.
                Err(e) if retry(&e) || matches!(e.raw_os_error(), Some(23 | 24)) => break,
                Err(e) => return Err(e),
            }
        }
        let Some(client) = &mut self.client else {
            return Ok(());
        };
        if !self.outgoing.is_empty() {
            let bytes = self
                .output
                .get(self.outgoing.start..self.outgoing.end)
                .ok_or_else(|| invalid("VM port write range"))?;
            match client.write(bytes) {
                Ok(0) => self.set_client(None),
                Ok(n) => self.outgoing.start += n,
                Err(e) if retry(&e) => (),
                Err(_) => self.set_client(None),
            }
        }
        if self.incoming.is_empty() {
            let Some(client) = &mut self.client else {
                return Ok(());
            };
            match client.read(&mut self.input) {
                Ok(0) => self.set_client(None),
                Ok(n) => self.incoming = 0..n,
                Err(e) if retry(&e) => (),
                Err(_) => self.set_client(None),
            }
        }
        Ok(())
    }

    // Before accepting a fresh client, and again in case the device
    // changed while the bus was unlocked for socket I/O.
    pub(super) fn synchronize(&mut self, port: &Device) -> bool {
        let active = port.command & 4 != 0
            && port.status & 0xcc == 12
            && port.backend.state == State::Active
            && port.backend.guest_open;
        if !active || self.generation != port.backend.generation {
            self.set_client(None);
            self.generation = port.backend.generation;
        }
        active
    }

    pub(super) fn transfer(&mut self, port: &mut Device, mem: &File) -> io::Result<bool> {
        if !self.synchronize(port) {
            return Ok(false);
        }
        let [rx, tx, _, _] = &mut port.queues;
        let mut progress = false;
        if rx.enabled && !self.incoming.is_empty() {
            port.irq |= rx.cursor.drain(mem, rx.ring, 1, |chain| {
                let bytes = self
                    .input
                    .get(self.incoming.start..self.incoming.end)
                    .ok_or_else(|| invalid("VM port read range"))?;
                let n = write_chain(mem, chain, bytes)?;
                self.incoming.start += n;
                progress = n != 0;
                Ok(n as u32)
            })?;
        }
        if tx.enabled && self.outgoing.is_empty() {
            port.irq |= tx.cursor.drain(mem, tx.ring, 1, |chain| {
                let n = read_chain(mem, chain, &mut self.output)?;
                if self.client.is_some() {
                    self.outgoing = 0..n;
                }
                progress |= n != 0;
                Ok(0)
            })?;
        }
        Ok(progress)
    }
}

fn retry(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing)]

    use super::*;
    use crate::virtio::{read_at, Ring};

    const BAR: u64 = 0xe000_3000;

    fn device() -> Device {
        let mut port = Device::with_backend(Port::default(), 256 << 20, BAR as u32);
        port.command = 6;
        for (index, queue) in port.queues.iter_mut().enumerate() {
            let base = index as u64 * 512;
            queue.ring = Ring {
                table: base,
                avail: base + 128,
                used: base + 256,
                size: 8,
            };
            queue.enabled = true;
        }
        port
    }

    fn post(mem: &File, ring: Ring, addr: u64, len: u32, flags: u16) -> io::Result<()> {
        let n = u16::from_le_bytes(read_at(mem, ring.avail + 2)?);
        let at = ring.table + u64::from(n) * 16;
        mem.write_all_at(&addr.to_le_bytes(), at)?;
        mem.write_all_at(&len.to_le_bytes(), at + 8)?;
        mem.write_all_at(&flags.to_le_bytes(), at + 12)?;
        mem.write_all_at(&n.to_le_bytes(), ring.avail + 4 + u64::from(n) * 2)?;
        mem.write_all_at(&(n + 1).to_le_bytes(), ring.avail + 2)
    }

    #[test]
    fn multiport_handshake_waits_for_each_control_buffer() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-port")?;
        let mem = File::create_new(dir.path().join("ram"))?;
        mem.set_len(8192)?;
        let mut port = device();
        let mut word = [0; 4];
        port.access(BAR + 4, &mut word, false, &mem)?;
        assert_eq!(u32::from_le_bytes(word), 2);
        port.access(BAR + 0x204, &mut word, false, &mem)?;
        assert_eq!(u32::from_le_bytes(word), 1);
        let mut feature = |page: u32, value: u32| -> io::Result<u8> {
            port.access(BAR + 8, &mut page.to_le_bytes(), true, &mem)?;
            port.access(BAR + 12, &mut value.to_le_bytes(), true, &mem)?;
            port.access(BAR + 20, &mut [15], true, &mem)?;
            Ok(port.status & 8)
        };
        assert_eq!(feature(1, 1)?, 0);
        assert_eq!(feature(0, 2)?, 8);
        let rx = port.queues[2].ring;
        let tx = port.queues[3].ring;
        let mut command = |id: u32, event: u16| -> io::Result<()> {
            mem.write_all_at(&id.to_le_bytes(), 4096)?;
            mem.write_all_at(&event.to_le_bytes(), 4100)?;
            mem.write_all_at(&1u16.to_le_bytes(), 4102)?;
            post(&mem, tx, 4096, 8, 0)?;
            port.access(BAR + 0x8c, &mut [3, 0], true, &mem)
        };
        post(&mem, rx, 4200, 32, 2)?;
        command(u32::MAX, DEVICE_READY)?;
        assert_eq!(read_at::<8>(&mem, 4200)?, [0, 0, 0, 0, 1, 0, 1, 0]);
        post(&mem, rx, 4300, 32, 2)?;
        command(0, PORT_READY)?;
        assert_eq!(
            read_at::<19>(&mem, 4300)?,
            *b"\0\0\0\0\x07\0\x01\0org.td.vm.1"
        );
        command(0, PORT_OPEN)?;
        assert!(port.backend.guest_open);
        assert!(port.backend.state == State::Open);
        post(&mem, rx, 4400, 32, 2)?;
        port.access(BAR + 0x88, &mut [2, 0], true, &mem)?;
        assert_eq!(read_at::<8>(&mem, 4400)?, [0, 0, 0, 0, 6, 0, 1, 0]);
        assert!(port.backend.state == State::Active);
        assert!(port.interrupt());
        Ok(())
    }

    #[test]
    fn stream_retries_short_buffers_and_discards_pending_bytes_on_reset() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-relay")?;
        let mem = File::create_new(dir.path().join("ram"))?;
        mem.set_len(8192)?;
        let mut port = device();
        port.status = 15;
        port.backend.state = State::Active;
        port.backend.guest_open = true;
        let rx = port.queues[0].ring;
        let tx = port.queues[1].ring;
        use std::os::unix::fs::MetadataExt;
        let info = dir.path().metadata()?;
        let pinned = crate::endpoint::Directory::open(dir.path(), info.dev(), info.ino())?;
        let endpoint = crate::endpoint::Endpoint::new("guest".as_ref(), Some(&pinned))?;
        let listener = listen(&endpoint)?;
        let socket = endpoint.bind_path()?;
        assert_eq!(socket.metadata()?.mode() & 0o777, 0o600);
        let mut relay = Relay::new();
        let mut client = UnixStream::connect(socket)?;
        client.set_nonblocking(true)?;
        client.write_all(b"abcdef")?;
        relay.poll(&listener)?;
        assert!(!relay.transfer(&mut port, &mem)?);
        post(&mem, rx, 3000, 3, 2)?;
        mem.write_all_at(b"reply", 4000)?;
        post(&mem, tx, 4000, 5, 0)?;
        post(&mem, tx, 4000, 5, 0)?;
        assert!(relay.transfer(&mut port, &mem)?);
        assert_eq!(read_at::<3>(&mem, 3000)?, *b"abc");
        assert!(!relay.transfer(&mut port, &mem)?);
        assert_eq!(read_at::<2>(&mem, tx.used + 2)?, [1, 0]);
        relay.poll(&listener)?;
        let mut reply = [0; 5];
        client.read_exact(&mut reply)?;
        assert_eq!(reply, *b"reply");
        post(&mem, rx, 3100, 32, 2)?;
        assert!(relay.transfer(&mut port, &mem)?);
        assert_eq!(read_at::<3>(&mem, 3100)?, *b"def");
        assert_eq!(read_at::<4>(&mem, rx.used + 16)?, 3u32.to_le_bytes());
        let mut superseded = UnixStream::connect(socket)?;
        superseded.set_nonblocking(true)?;
        let mut next = UnixStream::connect(socket)?;
        next.set_nonblocking(true)?;
        next.write_all(b"new")?;
        relay.poll(&listener)?;
        assert!(relay.outgoing.is_empty());
        assert_eq!(relay.incoming.len(), 3);
        assert_eq!(client.read(&mut reply)?, 0);
        assert_eq!(superseded.read(&mut reply)?, 0);
        port.access(BAR + 20, &mut [0], true, &mem)?;
        assert!(!relay.transfer(&mut port, &mem)?);
        assert!(relay.incoming.is_empty());
        assert_eq!(next.read(&mut reply)?, 0);
        assert!(!port.interrupt());
        Ok(())
    }

    #[test]
    fn close_reopen_and_master_changes_retire_only_the_old_client() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-port-close")?;
        let mem = File::create_new(dir.path().join("ram"))?;
        mem.set_len(8192)?;
        let mut port = device();
        port.status = 15;
        port.backend.state = State::Active;
        let mut relay = Relay::new();
        let (client, _peer) = UnixStream::pair()?;
        relay.set_client(Some(client));
        assert!(!relay.transfer(&mut port, &mem)?);
        assert!(relay.client.is_none());

        port.backend.guest_open = true;
        post(&mem, port.queues[1].ring, 4000, 8, 0)?;
        assert!(relay.transfer(&mut port, &mem)?);
        assert!(relay.outgoing.is_empty());
        let (old, _peer) = UnixStream::pair()?;
        relay.set_client(Some(old));
        relay.incoming = 0..2;
        for value in [0, 1] {
            mem.write_all_at(&[0, 0, 0, 0, 6, 0, value, 0], 4096)?;
            post(&mem, port.queues[3].ring, 4096, 8, 0)?;
            port.access(BAR + 0x8c, &mut [3, 0], true, &mem)?;
        }
        assert!(relay.synchronize(&port));
        assert!(relay.client.is_none());
        assert!(relay.incoming.is_empty());
        let (new, _peer) = UnixStream::pair()?;
        relay.set_client(Some(new));
        relay.incoming = 0..2;
        assert!(!relay.transfer(&mut port, &mem)?);
        assert!(relay.client.is_some());
        port.config(4, &mut [2, 0], false, &mem)?;
        port.config(4, &mut [6, 0], false, &mem)?;
        assert!(!relay.transfer(&mut port, &mem)?);
        assert!(relay.client.is_none());
        assert!(relay.incoming.is_empty());
        Ok(())
    }

    #[test]
    fn sole_pci_function_routes_config_and_irq() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-port-pci")?;
        let mem = File::create_new(dir.path().join("ram"))?;
        let mut bus = crate::virtio::Bus::new(None, None, None)?;
        let mut port = device();
        port.raise();
        bus.vm_port = Some(port);
        bus.port(0xcf8, &mut 0x8000_5000u32.to_le_bytes(), false, &mem)?;
        let mut word = [0; 4];
        bus.port(0xcfc, &mut word, true, &mem)?;
        assert_eq!(u32::from_le_bytes(word), 0x1043_1af4);
        assert_eq!(bus.irq(), [11, 1]);
        bus.port(0xcf8, &mut 0x8000_5004u32.to_le_bytes(), false, &mem)?;
        bus.port(0xcfc, &mut [6, 4], false, &mem)?;
        assert_eq!(bus.irq(), [11, 0]);
        Ok(())
    }

    #[test]
    fn descriptor_direction_and_transmit_limit_apply_across_the_chain() -> io::Result<()> {
        let dir = td_fs::TempDir::new("td-vmm-port-chain")?;
        let mem = File::create_new(dir.path().join("ram"))?;
        mem.write_all_at(b"abc", 0)?;
        let mut chain = [
            Descriptor {
                addr: 1,
                len: 2,
                flags: 1,
            },
            Descriptor {
                addr: 0,
                len: 1,
                flags: 0,
            },
        ];
        let mut buf = [0; 3];
        assert_eq!(read_chain(&mem, &chain, &mut buf)?, 3);
        assert_eq!(&buf, b"bca");
        assert!(read_chain(&mem, &chain, &mut [0; 2]).is_err());
        assert!(write_chain(&mem, &chain, b"abc").is_err());
        chain[1].flags = 2;
        assert!(read_chain(&mem, &chain, &mut buf).is_err());
        chain[0].flags = 3;
        assert_eq!(write_chain(&mem, &chain, b"abcde")?, 3);
        assert_eq!(read_at::<3>(&mem, 0)?, *b"cab");
        Ok(())
    }
}
