//! The pre-auth worker: every byte an unauthenticated peer can send is parsed
//! here, in a jailed process that holds no host key (DESIGN.md section 4).
//!
//! The socket and the monitor's stream are `File`s because `File` issues the
//! `read` and `write` the seccomp allowlist admits, where `TcpStream` would use
//! `recv` and `send`.

use super::credentials;
use super::ipc::{self, TransportState};
use super::jail;
use super::log;
use crate::conn;
use crate::error::{Error, Result};
use crate::kex::{Kex, KexEnvironment, RandomSource, Role, DEFAULT_KEX};
use crate::msg;
use crate::packet::{exchange_versions, PacketReader, PacketWriter, IDENTIFICATION};
use crate::wire::{Reader, Writer};
use std::fs::File;
use std::mem::ManuallyDrop;
use std::os::fd::AsFd;

struct WorkerEnv<'a> {
    admission: &'a td_alloc::Alloc,
    random: RandomSource<&'a File>,
    monitor: &'a File,
    host_key: Vec<u8>,
}

impl KexEnvironment for WorkerEnv<'_> {
    fn random(&mut self, out: &mut [u8]) -> Result<()> {
        self.random.fill(out)
    }

    fn host_key_blob(&mut self) -> Result<Vec<u8>> {
        Ok(td_alloc::copy_vec(self.admission, &self.host_key)?)
    }

    fn sign(
        &mut self,
        hash: &crate::kex::ExchangeHash,
        transcript: &crate::kex::Transcript<'_>,
    ) -> Result<Vec<u8>> {
        ipc::write_sign_request(&mut self.monitor, true, hash, transcript)?;
        let reply = ipc::read_frame(self.admission, &mut self.monitor)?;
        let mut reader = Reader::new(&reply);
        if reader.u8()? != ipc::MONITOR_SIGNATURE {
            return Err(Error::protocol("the monitor refused to sign"));
        }
        Ok(td_alloc::copy_vec(self.admission, reader.string()?)?)
    }

    fn check_host_key(&mut self, _blob: &[u8]) -> Result<()> {
        Err(Error::protocol("the server checks no host key"))
    }
}

fn duplicate(source: impl AsFd) -> std::io::Result<File> {
    source.as_fd().try_clone_to_owned().map(File::from)
}

/// Runs the worker. Everything fallible before the jail exits before a byte of
/// the peer's is read.
pub fn main(drop_identity: bool) -> i32 {
    match setup_and_run(drop_identity) {
        Ok(()) => 0,
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => 0,
        // A peer's orderly goodbye is no error of anyone's.
        Err(Error::Disconnected(_)) => 0,
        Err(error) => {
            log::line(format_args!("td-sshd: pre-auth: {error}"));
            1
        }
    }
}

fn setup_and_run(drop_identity: bool) -> Result<()> {
    // Closed by the process ending and never before: a debug build of std checks a
    // descriptor with `fcntl` as it drops, which the filter would answer with
    // SIGSYS before a failure could be logged.
    let admission = td_alloc::Alloc::UNLIMITED;
    let socket = ManuallyDrop::new(duplicate(std::io::stdin())?);
    let socket_writer = ManuallyDrop::new(socket.try_clone()?);
    let monitor = ManuallyDrop::new(duplicate(std::io::stdout())?);
    let random = ManuallyDrop::new(File::open("/dev/random")?);
    let status = credentials::open_status()?;
    jail::enter(status, drop_identity).map_err(Error::refused)?;

    let mut monitor_reader: &File = &monitor;
    let init = ipc::read_frame(&admission, &mut monitor_reader)?;
    let mut reader = Reader::new(&init);
    if reader.u8()? != ipc::MONITOR_INIT {
        return Err(Error::protocol("unexpected first frame from the monitor"));
    }
    let host_key = td_alloc::copy_vec(&admission, reader.string()?)?;

    let client_version = exchange_versions(&mut &*socket, false)?;
    let mut env = WorkerEnv {
        admission: &admission,
        random: RandomSource(&*random),
        monitor: &monitor,
        host_key,
    };
    let mut kex_engine = Kex::new(
        Role::Server,
        &client_version,
        IDENTIFICATION,
        DEFAULT_KEX.to_vec(),
    );
    kex_engine.use_server_key(&env.host_key)?;
    let mut packet_reader = PacketReader::new(&*socket);
    let mut packet_writer = PacketWriter::new(&*socket_writer);
    let session_id = conn::initial_kex(
        &mut packet_reader,
        &mut packet_writer,
        &mut kex_engine,
        &mut env,
    )?;
    userauth(
        &admission,
        &mut packet_reader,
        &mut packet_writer,
        env.monitor,
    )?;

    let state = TransportState {
        client_version,
        session_id,
        tx_key: packet_writer
            .take_key()
            .ok_or_else(|| Error::protocol("no transmit key"))?,
        rx_key: packet_reader
            .take_key()
            .ok_or_else(|| Error::protocol("no receive key"))?,
        tx: packet_writer.counters(),
        rx: packet_reader.counters(),
    };
    let mut frame = ipc::frame_writer(&admission)?;
    frame.u8(ipc::WORKER_AUTHENTICATED);
    state.encode(&mut frame);
    ipc::write_frame(&mut monitor_reader, &frame.into_wiped())?;
    Ok(())
}

fn failure(writer: &mut PacketWriter<&File>) -> Result<()> {
    let mut reply = Writer::message(msg::USERAUTH_FAILURE);
    reply.str("publickey").bool(false);
    writer.write_packet(reply.as_slice())
}

/// Asks the monitor one question. True means yes; a too-many answer ends the
/// connection with the same word OpenSSH's clients show.
fn ask_monitor(
    admission: &td_alloc::Alloc,
    mut monitor: &File,
    writer: &mut PacketWriter<&File>,
    tag: u8,
    fields: &[&[u8]],
    reply: &mut crate::wire::Wiped,
) -> Result<bool> {
    ipc::write_strings(&mut monitor, Some(tag), fields)?;
    ipc::fill_frame(admission, &mut monitor, reply)?;
    let mut reader = Reader::new(reply);
    match reader.u8()? {
        ipc::MONITOR_ANSWER => reader.bool(),
        ipc::MONITOR_TOO_MANY => {
            let mut bye = Writer::message(msg::DISCONNECT);
            bye.u32(msg::DISCONNECT_NO_MORE_AUTH_METHODS)
                .str("Too many authentication failures")
                .str("");
            writer.write_packet(bye.as_slice())?;
            Err(Error::refused("too many authentication failures"))
        }
        _ => Err(Error::protocol("unexpected monitor answer")),
    }
}

/// The `ssh-userauth` service: only `none`, as the method probe, and `publickey`.
/// Returns once the monitor has accepted and the client has been told.
fn userauth(
    admission: &td_alloc::Alloc,
    reader: &mut PacketReader<&File>,
    writer: &mut PacketWriter<&File>,
    monitor: &File,
) -> Result<()> {
    let mut answer = crate::wire::Wiped::default();
    let mut service_requested = false;
    loop {
        let payload = reader.read_packet()?;
        let number = payload.first().copied().unwrap_or(0);
        let mut message = Reader::new(payload.get(1..).unwrap_or_default());
        match number {
            msg::IGNORE | msg::DEBUG | msg::EXT_INFO | msg::UNIMPLEMENTED => {}
            msg::DISCONNECT => return Err(Error::Disconnected(String::new())),
            msg::SERVICE_REQUEST => {
                if message.str()? != "ssh-userauth" || service_requested {
                    return Err(Error::protocol("unexpected service request"));
                }
                service_requested = true;
                let mut accept = Writer::message(msg::SERVICE_ACCEPT);
                accept.str("ssh-userauth");
                writer.write_packet(accept.as_slice())?;
            }
            msg::USERAUTH_REQUEST if service_requested => {
                let user = message.str()?;
                let service = message.str()?;
                let method = message.str()?;
                if service != "ssh-connection" || method != "publickey" {
                    failure(writer)?;
                    continue;
                }
                let has_signature = message.bool()?;
                let algorithm = message.str()?;
                let key = message.string()?;
                match crate::signature::Material::parse_in(admission, key) {
                    Ok(material) if material.algorithm() == algorithm => {}
                    Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::OutOfMemory => {
                        return Err(Error::Io(error));
                    }
                    _ => {
                        failure(writer)?;
                        continue;
                    }
                }
                if has_signature {
                    let signature = message.string()?;
                    if ask_monitor(
                        admission,
                        monitor,
                        writer,
                        ipc::WORKER_AUTHENTICATE,
                        &[user.as_bytes(), key, signature],
                        &mut answer,
                    )? {
                        writer.write_packet(&[msg::USERAUTH_SUCCESS])?;
                        return Ok(());
                    }
                    failure(writer)?;
                } else {
                    if ask_monitor(
                        admission,
                        monitor,
                        writer,
                        ipc::WORKER_KEY_ACCEPTABLE,
                        &[user.as_bytes(), key],
                        &mut answer,
                    )? {
                        let mut ok = Writer::message(msg::USERAUTH_PK_OK);
                        ok.str(algorithm).string(key);
                        writer.write_packet(ok.as_slice())?;
                    } else {
                        failure(writer)?;
                    }
                }
            }
            msg::KEXINIT => return Err(Error::protocol("rekey before authentication")),
            // RFC 4253 section 11.4, as for any message this side has no use for.
            _ => {
                let mut reply = Writer::message(msg::UNIMPLEMENTED);
                reply.u32(reader.counters().seq.wrapping_sub(1));
                writer.write_packet(reply.as_slice())?;
            }
        }
    }
}
