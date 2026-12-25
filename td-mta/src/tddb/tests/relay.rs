//! A run directory with one role's socket, which leads to a store's own and can
//! lose the connection at a transaction.
use std::{
    fs,
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};
use td_db_client::wire::{Head, Kind, HEAD};
use td_fs::TempDir;
use td_mta_schema::write::Role;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cut {
    /// The store never sees the transaction.
    Before,
    /// The store commits it, and its answer is lost.
    After,
}

pub struct Relay {
    dir: TempDir,
    /// How many transactions still lose their connection.
    pub cuts: Arc<AtomicUsize>,
}

impl Relay {
    pub fn new(run: &Path, role: Role, cut: Cut, cuts: usize) -> Self {
        let relay = Self {
            dir: TempDir::new("store-relay").unwrap(),
            cuts: Arc::new(AtomicUsize::new(cuts)),
        };
        let name = Path::new(role.name());
        let own = relay.run().join(name);
        fs::DirBuilder::new().mode(0o700).create(&own).unwrap();
        let socket = own.join("socket");
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let store = run.join(name).join("socket");
        let left = relay.cuts.clone();
        // Ends with the test's process.
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let (client, left) = (client.unwrap(), left.clone());
                let store = UnixStream::connect(&store).unwrap();
                std::thread::spawn(move || serve(client, store, cut, &left));
            }
        });
        relay
    }

    pub fn run(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }
}

fn serve(client: UnixStream, store: UnixStream, cut: Cut, left: &AtomicUsize) {
    let lost = Arc::new(AtomicBool::new(false));
    let (from, to) = (store.try_clone().unwrap(), client.try_clone().unwrap());
    let answers = {
        let lost = lost.clone();
        std::thread::spawn(move || {
            let (mut from, mut to) = (from, to);
            while let Ok((_, frame)) = frame(&mut from) {
                if lost.load(Ordering::SeqCst) || to.write_all(&frame).is_err() {
                    break;
                }
            }
            let _ = to.shutdown(Shutdown::Both);
        })
    };
    let (mut from, mut to) = (client, store);
    while let Ok((kind, frame)) = frame(&mut from) {
        let now = kind == Kind::Txn
            && left
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
        if now && cut == Cut::Before {
            break;
        }
        if now {
            lost.store(true, Ordering::SeqCst);
        }
        if to.write_all(&frame).is_err() {
            break;
        }
        if now {
            // The other thread waits for the answer it is to lose.
            answers.join().unwrap();
            return;
        }
    }
    let _ = to.shutdown(Shutdown::Both);
    answers.join().unwrap();
}

fn frame(from: &mut UnixStream) -> io::Result<(Kind, Vec<u8>)> {
    let mut frame = vec![0; HEAD];
    from.read_exact(&mut frame)?;
    let head = Head::parse(&frame).unwrap();
    frame.resize(HEAD + head.body, 0);
    from.read_exact(&mut frame[HEAD..])?;
    Ok((head.kind, frame))
}
