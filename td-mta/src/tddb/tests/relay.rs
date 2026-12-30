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
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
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
    /// The same, but the connection stays for so long.
    Late(Duration),
}

/// What to do with a transaction, given how many there were before it.
type Fate = dyn Fn(usize) -> Option<Cut> + Send + Sync;

/// What happens before a snapshot or a transaction, given how many there were
/// before it.
type Act = dyn Fn(usize) + Send + Sync;

/// An answer, after how many more queries it comes.
pub type Instead = Mutex<Option<(usize, Vec<u8>)>>;

pub struct Relay {
    dir: TempDir,
    socket: PathBuf,
    over: Arc<AtomicBool>,
    /// How many transactions still lose their connection.
    pub cuts: Arc<AtomicUsize>,
    /// How many pages the store was asked for.
    pub pages: Arc<AtomicUsize>,
    /// How many uploads it was sent.
    pub uploads: Arc<AtomicUsize>,
    /// How many uploads still lose their connection.
    pub broken: Arc<AtomicUsize>,
    /// What a query gets instead of the store's answer.
    pub instead: Arc<Instead>,
    /// How many more frames get through once a transaction lost its
    /// answer. The store is gone after them.
    pub last: Arc<AtomicUsize>,
    /// How many snapshots were begun.
    pub snapshots: Arc<AtomicUsize>,
    steps: Arc<Steps>,
}

/// Without this each test would leave a thread behind, with its stack and heap.
impl Drop for Relay {
    fn drop(&mut self) {
        self.over.store(true, Ordering::SeqCst);
        // Wakes the thread that waits for a client.
        let _ = UnixStream::connect(&self.socket);
        if !std::thread::panicking() {
            self.rest();
        }
    }
}

/// The snapshots and transactions so far, and what comes before each.
struct Steps {
    count: Mutex<usize>,
    act: Box<Act>,
    failed: AtomicBool,
}

impl Steps {
    /// Do what comes before the next one, and say whether that went well.
    /// Another connection waits here meanwhile: whoever did not wait for the
    /// answer and asks again does not get past it.
    fn step(&self) -> bool {
        let mut count = self.count.lock().unwrap();
        let now = *count;
        *count += 1;
        let done = catch_unwind(AssertUnwindSafe(|| (self.act)(now))).is_ok();
        if !done {
            self.failed.store(true, Ordering::SeqCst);
        }
        done
    }
}

impl Relay {
    pub fn new(run: &Path, role: Role, cut: Cut, cuts: usize) -> Self {
        Self::later(run, role, cut, 0, cuts)
    }

    /// The first `skip` transactions get through.
    pub fn later(run: &Path, role: Role, cut: Cut, skip: usize, cuts: usize) -> Self {
        let cuts = Arc::new(AtomicUsize::new(cuts));
        let left = cuts.clone();
        let mut relay = Self::with(run, role, move |before| {
            let count = |n: usize| n.checked_sub(1);
            let lost = before >= skip
                && left
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, count)
                    .is_ok();
            lost.then_some(cut)
        });
        relay.cuts = cuts;
        relay
    }

    /// `fate` is asked about each transaction, and may take its time.
    pub fn with(
        run: &Path,
        role: Role,
        fate: impl Fn(usize) -> Option<Cut> + Send + Sync + 'static,
    ) -> Self {
        Self::between(run, role, fate, |_| {})
    }

    /// The same, and `act` comes before each time that the store is looked at
    /// or written, so between any two steps of whoever is at it. It may take
    /// longer than they wait. It must not go through this relay itself.
    pub fn between(
        run: &Path,
        role: Role,
        fate: impl Fn(usize) -> Option<Cut> + Send + Sync + 'static,
        act: impl Fn(usize) + Send + Sync + 'static,
    ) -> Self {
        let dir = TempDir::new("store-relay").unwrap();
        let relay = Self {
            socket: dir.path().join(role.name()).join("socket"),
            over: Arc::default(),
            dir,
            cuts: Arc::default(),
            pages: Arc::default(),
            uploads: Arc::default(),
            broken: Arc::default(),
            instead: Arc::default(),
            last: Arc::new(AtomicUsize::new(usize::MAX)),
            snapshots: Arc::default(),
            steps: Arc::new(Steps {
                count: Mutex::default(),
                act: Box::new(act),
                failed: AtomicBool::default(),
            }),
        };
        let name = Path::new(role.name());
        let own = relay.run().join(name);
        fs::DirBuilder::new().mode(0o700).create(&own).unwrap();
        let socket = own.join("socket");
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        let store = run.join(name).join("socket");
        let fate = Arc::new(Fates {
            fate: (AtomicUsize::new(0), Box::new(fate)),
            steps: relay.steps.clone(),
        });
        let over = relay.over.clone();
        let counts = [
            &relay.pages,
            &relay.uploads,
            &relay.snapshots,
            &relay.broken,
            &relay.last,
            &Arc::new(AtomicUsize::new(usize::MAX)),
        ];
        let counts = counts.map(Arc::clone);
        let instead = relay.instead.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                if over.load(Ordering::SeqCst) {
                    break;
                }
                let (client, fate) = (client.unwrap(), fate.clone());
                let (counts, instead) = (counts.clone(), instead.clone());
                let store = UnixStream::connect(&store).unwrap();
                std::thread::spawn(move || serve(client, store, &fate, &instead, &counts));
            }
        });
        relay
    }

    pub fn run(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }

    /// Wait for what still happens before a step that nobody waits for any
    /// more, such as the last thing that a run tells the store.
    pub fn rest(&self) {
        drop(self.steps.count.lock().unwrap());
        let failed = self.steps.failed.load(Ordering::SeqCst);
        assert!(!failed, "what came between two steps failed");
    }
}

struct Fates {
    fate: (AtomicUsize, Box<Fate>),
    steps: Arc<Steps>,
}

fn serve(
    client: UnixStream,
    store: UnixStream,
    Fates {
        fate: (count, fate),
        steps,
    }: &Fates,
    instead: &Instead,
    [pages, uploads, snapshots, broken, last, left]: &[Arc<AtomicUsize>; 6],
) {
    let lost = Arc::new(AtomicBool::new(false));
    let late = Arc::new(Mutex::new(Duration::ZERO));
    let (from, to) = (store.try_clone().unwrap(), client.try_clone().unwrap());
    let answers = {
        let (lost, late) = (lost.clone(), late.clone());
        std::thread::spawn(move || {
            let (mut from, mut to) = (from, to);
            while let Ok((_, frame)) = frame(&mut from) {
                if lost.load(Ordering::SeqCst) {
                    std::thread::sleep(*late.lock().unwrap());
                    break;
                }
                if to.write_all(&frame).is_err() {
                    break;
                }
            }
            let _ = to.shutdown(Shutdown::Both);
        })
    };
    let (mut from, mut to) = (client, store);
    while let Ok((kind, frame)) = frame(&mut from) {
        match kind {
            Kind::Query => pages.fetch_add(1, Ordering::SeqCst),
            Kind::BlobBegin => uploads.fetch_add(1, Ordering::SeqCst),
            Kind::Begin => snapshots.fetch_add(1, Ordering::SeqCst),
            _ => 0,
        };
        if matches!(kind, Kind::Begin | Kind::Txn) && !steps.step() {
            break;
        }
        if kind == Kind::Query {
            let mut instead = instead.lock().unwrap();
            match &mut *instead {
                Some((0, answer)) => {
                    from.write_all(answer).unwrap();
                    *instead = None;
                    continue;
                }
                Some((more, _)) => *more -= 1,
                None => {}
            }
        }
        let count_down = |n: usize| {
            if n == usize::MAX {
                Some(n)
            } else {
                n.checked_sub(1)
            }
        };
        if left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, count_down)
            .is_err()
        {
            break;
        }
        let cut = match kind {
            Kind::Txn => fate(count.fetch_add(1, Ordering::SeqCst)),
            _ => None,
        };
        let one = |n: usize| n.checked_sub(1);
        let torn = kind == Kind::BlobBegin
            && broken
                .try_update(Ordering::SeqCst, Ordering::SeqCst, one)
                .is_ok();
        if cut == Some(Cut::Before) || torn {
            break;
        }
        let now = cut.is_some();
        if now {
            if let Some(Cut::Late(time)) = cut {
                *late.lock().unwrap() = time;
            }
            lost.store(true, Ordering::SeqCst);
            left.store(last.load(Ordering::SeqCst), Ordering::SeqCst);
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
