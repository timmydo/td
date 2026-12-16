//! At most one pending block each way. Keep draining a slow reader
//! without blocking replies in the opposite direction.
use super::{invalid, Control, Duration, Instant, Shutdown, TcpStream, UnixStream};
use std::io::{self, Read, Write};
use td_transport::readiness_sys::{Connected, Interest, PollSet};

struct Pipe {
    buf: [u8; 16384],
    pos: usize,
    used: usize,
    eof: bool,
}

fn blocked(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

impl Pipe {
    fn new(eof: bool) -> Self {
        Self {
            buf: [0; 16384],
            pos: 0,
            used: 0,
            eof,
        }
    }
    fn empty(&self) -> bool {
        self.used == self.pos
    }
    fn step(&mut self, mut from: impl Read, mut to: impl Write) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        if self.empty() {
            match from.read(&mut self.buf) {
                Ok(0) => self.eof = true,
                Ok(n) => {
                    self.pos = 0;
                    self.used = n;
                }
                Err(e) if blocked(&e) => return Ok(false),
                Err(e) => return Err(e),
            }
        } else {
            match to.write(self.buf.get(self.pos..self.used).ok_or_else(invalid)?) {
                Ok(0) => return Err(invalid()),
                Ok(n) => self.pos += n,
                Err(e) if blocked(&e) => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    fn interest(&self, other: &Self) -> Interest {
        Interest {
            read: !self.eof && self.empty(),
            write: !other.empty(),
        }
    }
}

pub(super) fn copy(
    client: &TcpStream,
    backend: &UnixStream,
    end: Instant,
    control: &Control,
    both: bool,
) -> io::Result<()> {
    let (wake, _owner) = UnixStream::pair()?;
    let mut up = Pipe::new(!both);
    let mut down = Pipe::new(false);
    let mut idle = end.min(Instant::now() + Duration::from_secs(40));
    while !control.stopped() && Instant::now() < idle {
        let mut moved = down.step(backend, client)?;
        if down.eof {
            let _ = client.shutdown(Shutdown::Write);
            return Ok(());
        }
        if !up.eof {
            match up.step(client, backend) {
                Ok(progress) => moved |= progress,
                // An early response can outlive the gateway's read side.
                Err(_) if !up.empty() => {
                    up.pos = up.used;
                    up.eof = true;
                }
                Err(e) => return Err(e),
            }
            if up.eof {
                let _ = backend.shutdown(Shutdown::Write);
            }
        }
        if moved {
            idle = end.min(Instant::now() + Duration::from_secs(40));
            continue;
        }
        let mut poll = PollSet::new(&wake);
        let external = up.interest(&down);
        if external.read || external.write {
            poll.add_connected(Connected::tcp(client), external)?;
        }
        let internal = down.interest(&up);
        if internal.read || internal.write {
            poll.add_connected(Connected::unix(backend), internal)?;
        }
        poll.wait(idle.min(Instant::now() + Duration::from_millis(250)))?;
    }
    Err(io::ErrorKind::TimedOut.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn early_reply_drains_after_gateway_rejects_more_input() -> io::Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let mut peer = TcpStream::connect(listener.local_addr()?)?;
        peer.set_read_timeout(Some(Duration::from_secs(5)))?;
        let (client, _) = listener.accept()?;
        let (backend, mut app) = UnixStream::pair()?;
        client.set_nonblocking(true)?;
        backend.set_nonblocking(true)?;
        peer.write_all(b"pending upload")?;
        app.set_write_timeout(Some(Duration::from_secs(5)))?;
        let response = [42; 40 * 1024];
        app.write_all(&response)?;
        drop(app);
        copy(
            &client,
            &backend,
            Instant::now() + Duration::from_secs(5),
            &Control::default(),
            true,
        )?;
        drop(client);
        let mut actual = [0; 40 * 1024];
        peer.read_exact(&mut actual)?;
        assert_eq!(actual, response);
        Ok(())
    }
}
