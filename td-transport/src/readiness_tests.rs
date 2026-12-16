use super::*;
use std::{
    io::{Read, Write},
    time::Duration,
};

#[test]
fn set_observes_wake_listener_and_stream_without_consuming_input() -> io::Result<()> {
    let (wake, mut signal) = UnixStream::pair()?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let (mut stream, mut writer) = UnixStream::pair()?;
    let until = || Instant::now() + Duration::from_secs(1);
    let interest = Interest {
        read: true,
        write: false,
    };
    let mut poll = PollSet::new(&wake);
    poll.add_tcp_listener(&listener)?;
    poll.add_connected(Connected::unix(&stream), interest)?;
    let mut byte = [0; 1];
    let client = TcpStream::connect(listener.local_addr()?)?;
    poll.wait(until())?;
    let [wake_fd, listener_fd, stream_fd, ..] = &poll.fds;
    assert_eq!(wake_fd.revents, 0);
    assert_ne!(listener_fd.revents & IN, 0);
    assert_eq!(stream_fd.revents, 0);
    let (_accepted, peer) = listener.accept()?;
    assert_eq!(peer, client.local_addr()?);

    writer.write_all(b"a")?;
    signal.write_all(b"b")?;
    poll.wait(until())?;
    let [wake_fd, listener_fd, stream_fd, ..] = &poll.fds;
    assert_ne!(wake_fd.revents & IN, 0);
    assert_eq!(listener_fd.revents, 0);
    assert_ne!(stream_fd.revents & IN, 0);
    stream.read_exact(&mut byte)?;
    assert_eq!(&byte, b"a");
    Ok(())
}

#[test]
fn set_waits_through_idle_deadline_and_rejects_size_overrun() -> io::Result<()> {
    let (wake, _sender) = UnixStream::pair()?;
    let (socket, _peer) = UnixStream::pair()?;
    let mut poll = PollSet::new(&wake);
    let interest = Interest {
        read: true,
        write: false,
    };
    for _ in 1..MAX_FDS {
        poll.add_connected(Connected::unix(&socket), interest)?;
    }
    assert_eq!(
        poll.add_connected(Connected::unix(&socket), interest)
            .err()
            .map(|e| e.kind()),
        Some(io::ErrorKind::InvalidInput)
    );
    let until = Instant::now() + Duration::from_millis(8);
    poll.wait(until)?;
    assert!(Instant::now() >= until);
    Ok(())
}

#[test]
fn wake_and_socket_lend_independent_readiness() -> Result<(), crate::ports::Error> {
    use crate::{
        network_wake::Notifications,
        ports::{Error, IoProgress, Transport},
        transport::Socket,
        unix_transport::UnixTransport,
    };
    let wake = Notifications::default();
    let receiver = wake.attach()?;
    assert!(matches!(wake.attach(), Err(Error::Busy)));
    let (stream, mut peer) = UnixStream::pair()?;
    let mut transport = UnixTransport::from_stream(stream)?;
    let mut set = receiver.poll_set();
    set.add_connected(
        transport.connected()?,
        Interest {
            read: true,
            write: false,
        },
    )?;
    wake.notify();
    set.wait(Instant::now() + Duration::from_secs(1))?;
    let [signal, client, ..] = &set.fds;
    assert_ne!(signal.revents & IN, 0);
    assert_eq!(client.revents, 0);
    receiver.consume()?;
    peer.write_all(b"x")?;
    set.wait(Instant::now() + Duration::from_secs(1))?;
    let [signal, client, ..] = &set.fds;
    assert_eq!(signal.revents, 0);
    assert_ne!(client.revents & IN, 0);
    let mut byte = [0];
    assert_eq!(transport.read(&mut byte)?, IoProgress::Bytes(1));
    assert_eq!(&byte, b"x");
    transport.abort();
    assert!(matches!(transport.connected(), Err(Error::Invalid)));
    drop(receiver);
    let _next = wake.attach()?;
    Ok(())
}
