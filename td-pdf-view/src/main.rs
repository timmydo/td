//! `td-pdf-view FILE`, or `-` for standard input: the document read whole
//! into its budget, opened by the render thread, and shown in a window
//! on the compositor the environment names (DESIGN.md, "The program").
//! With `PDF_DOCUMENTS_FROM=portal` it may start with no document and
//! takes the documents the desktop portal hands it (`intake.rs`), each
//! replacing the one shown.

#![forbid(unsafe_code)]

// The bus address and authentication line, the codec every td bus client
// shares, and the portal intake, for the document intake (`intake.rs`).
#[path = "../../td-busd/src/bus_client.rs"]
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(
    dead_code,
    reason = "the shared bus client is broader than the document intake"
)]
mod bus_client;
mod intake;
#[path = "../../td-busd/src/message.rs"]
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod message;
#[path = "../../td-busd/src/name.rs"]
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod name;
#[path = "../../td-busd/src/portal_intake.rs"]
mod portal_intake;
mod render;
mod security;
// td-fs's fixture guard, for tests that own a directory.
#[cfg(test)]
#[path = "../../td-fs/src/temp_dir.rs"]
mod temp_dir;
mod text;
mod window;
#[path = "../../td-busd/src/wire.rs"]
#[cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]
#[allow(
    dead_code,
    reason = "the shared broker codec is broader than one client"
)]
mod wire;

use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::process::ExitCode;

use td_alloc::{Budget, BudgetString, BudgetVec};
use td_ui::raster::{Scale, Surface};

/// The window's own storage: its layout of the pages, its title and
/// the mailbox.
const WINDOW_BYTES: usize = 64 << 20;
/// Where the portal's copies for td-pdf-view are, in its jail: its own
/// handoff directory, mounted read-only (td-pdf/DESIGN.md §8.5).
const OPENED: &str = "/home/td/Opened";
/// The name a window with no document goes by.
const PROGRAM: &str = "td-pdf-view";
/// What `read` says sets the limit of the program's own document.
const HERE: &str = "with the memory there is";
/// The same of a document the portal hands over.
const HANDED_OVER: &str = "from another program; start it in a terminal with the file's name";
const O_NOFOLLOW: i32 = 0x20000;
const O_DIRECTORY: i32 = 0x10000;
/// A FIFO planted as the copy would otherwise hold the open until a
/// writer came; a regular file's reads ignore it.
const O_NONBLOCK: i32 = 0o4000;
const O_NOCTTY: i32 = 0o400;

const USAGE: &str = "usage: td-pdf-view FILE\n       td-pdf-view -    (the document on standard input)\n       td-pdf-view      (with PDF_DOCUMENTS_FROM=portal: the documents the portal hands it)";

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (first, None) = (args.next(), args.next()) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let setting = std::env::var_os(intake::SETTING);
    let Some(path) = first else {
        // With no file, only a viewer the portal hands documents to runs.
        if !intake::asked_for(setting.as_deref()) {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
        return match run(None, PROGRAM, setting.as_deref()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(Stop::Refused(why) | Stop::Failed(why)) => {
                eprintln!("td-pdf-view: {why}");
                ExitCode::FAILURE
            }
        };
    };
    if path == "-h" || path == "--help" {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let shown = path.to_string_lossy();
    let base = std::path::Path::new(&path).file_name();
    let base = base.map(|name| name.to_string_lossy());
    let named = match (path == "-", &base) {
        (true, _) => "standard input",
        (false, Some(name)) => name.as_ref(),
        (false, None) => shown.as_ref(),
    };
    let (why, code) = match run(Some(&path), named, setting.as_deref()) {
        Ok(()) => return ExitCode::SUCCESS,
        Err(Stop::Refused(why)) => (why, ExitCode::from(td_ui::viewer::REFUSED)),
        Err(Stop::Failed(why)) => (why, ExitCode::FAILURE),
    };
    // A refusal with no room to say itself is memory's.
    let why = if why.is_empty() {
        "not enough memory"
    } else {
        why.as_str()
    };
    eprintln!("td-pdf-view: {shown}: {why}");
    code
}

/// The largest document read here, held in memory whole: an eighth of the
/// machine's, since its pages, their pictures and a second document while
/// it opens take as much again, within td-pdf's bound; and 256 MiB on a
/// small machine, or one that does not say.
fn largest() -> usize {
    let mut said = [0u8; 256];
    let read = std::fs::File::open("/proc/meminfo").and_then(|mut file| file.read(&mut said));
    let said = read.ok().and_then(|read| said.get(..read));
    said.and_then(memory)
        .map_or(0, |bytes| bytes / 8)
        .clamp(256 << 20, td_pdf::MAX_INPUT)
}

/// `MemTotal`, the first line of the kernel's account of memory, in bytes.
fn memory(meminfo: &[u8]) -> Option<usize> {
    let line = core::str::from_utf8(meminfo).ok()?.lines().next()?;
    let count = line.strip_prefix("MemTotal:")?.strip_suffix(" kB")?;
    count.trim_start().parse::<usize>().ok()?.checked_mul(1024)
}

/// Reads `source` whole, at most `limit` bytes, into storage charged to
/// `budget`. Its room is doubled as it fills, but never past `limit`, so
/// the bytes held stay charged at no more than the most it reads, and a
/// budget of `read_peak` holds it. `whence` ends the refusal of a larger
/// one: what sets the limit.
fn read(
    source: &mut dyn Read,
    budget: &Budget,
    limit: usize,
    whence: &str,
) -> Result<BudgetVec<u8>, String> {
    let refused = |what: &str| -> String {
        td_alloc::format_in(budget, format_args!("{what}")).unwrap_or_default()
    };
    let memory = || refused("not enough memory for the document");
    let mut bytes = BudgetVec::new(budget).map_err(|_| memory())?;
    let mut chunk = [0u8; PART];
    loop {
        let read = match source.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(td_alloc::format_in(budget, format_args!("{error}")).unwrap_or_default())
            }
        };
        let need = bytes.len().saturating_add(read);
        if need > limit {
            return Err(td_alloc::format_in(
                budget,
                format_args!(
                    "larger than the {} MiB td-pdf-view reads {whence}",
                    limit >> 20
                ),
            )
            .unwrap_or_default());
        }
        if need > bytes.capacity() {
            // Moved into room of its own choosing, held to the limit.
            let mut grown = td_alloc::BudgetVec::with_capacity(budget, room(need, limit))
                .map_err(|_| memory())?;
            grown.try_extend_from_slice(&bytes).map_err(|_| memory())?;
            bytes = grown;
        }
        let part = chunk.get(..read).unwrap_or_default();
        bytes.try_extend_from_slice(part).map_err(|_| memory())?;
    }
}

/// What `read` takes from a source at a time, and the least room it makes.
const PART: usize = 64 << 10;

/// The room `read` makes for `need` bytes. However short the reads were, it
/// is a power of two until it is `limit`, so that what `read_peak` says holds.
fn room(need: usize, limit: usize) -> usize {
    let room = need.max(PART).checked_next_power_of_two();
    room.unwrap_or(limit).min(limit)
}

/// The budget that `read` needs for any document of up to `limit` bytes: its
/// last room, the one before it, the largest power of two below, and the
/// budget's own account.
const fn read_peak(limit: usize) -> usize {
    limit + limit.next_power_of_two() / 2 + Budget::metadata_bytes()
}
const _: () = assert!(render::DOCUMENT_BYTES >= read_peak(td_pdf::MAX_INPUT));
const _: () = assert!(render::HANDED_BYTES >= read_peak(render::HANDED));

/// Reads a document the portal handed td-pdf-view: its copy in the handoff
/// directory and nowhere else. The subdirectory is opened as a directory
/// without following a link, and the copy through that held descriptor,
/// so a link swapped in for either between the checks and the read is
/// never followed; the copy is opened read-only, never blocking on a FIFO,
/// and must be a regular file. The window reads it through this, so of
/// td-pdf-view's own sources only this file names the filesystem.
fn handed(document: &intake::Handed, budget: &Budget) -> Result<BudgetVec<u8>, String> {
    handed_in(OPENED, document, budget)
}

/// `handed` under the handoff directory `root`.
fn handed_in(
    root: &str,
    document: &intake::Handed,
    budget: &Budget,
) -> Result<BudgetVec<u8>, String> {
    use std::os::fd::AsRawFd;
    let text = |error: &dyn std::fmt::Display| {
        td_alloc::format_in(budget, format_args!("{error}")).unwrap_or_default()
    };
    let shaped = intake::directory_name(&document.directory) && intake::file_name(&document.name);
    if !shaped {
        return Err(text(&"not a copy the portal made"));
    }
    let directory = td_alloc::format_in(budget, format_args!("{root}/{}", document.directory))
        .map_err(|e| text(&e))?;
    let held = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW)
        .open(directory.as_str())
        .map_err(|e| text(&e))?;
    let path = td_alloc::format_in(
        budget,
        format_args!("/proc/self/fd/{}/{}", held.as_raw_fd(), document.name),
    )
    .map_err(|e| text(&e))?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_NOCTTY)
        .open(path.as_str())
        .map_err(|e| text(&e))?;
    if !file.metadata().map_err(|e| text(&e))?.is_file() {
        return Err(text(&"the copy is not a regular file"));
    }
    read(&mut file, budget, render::HANDED, HANDED_OVER)
}

/// Why the program stopped: refusing the document before any window,
/// which ends with td-ui's `viewer::REFUSED` so a program that started it
/// can open the file another way; or failing after.
enum Stop {
    Refused(String),
    Failed(String),
}

impl From<String> for Stop {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

/// Shows the document at `path`, or with none waits for the portal's; the
/// document intake runs whenever `setting` turns it on.
fn run(path: Option<&OsStr>, named: &str, setting: Option<&OsStr>) -> Result<(), Stop> {
    // The window's budget first: what the program says of a refusal is
    // written under it.
    let window = Budget::new(WINDOW_BYTES).map_err(|_| String::new())?;
    let text = |error: &dyn std::fmt::Display| {
        td_alloc::format_in(&window, format_args!("{error}")).unwrap_or_default()
    };
    let shown = match path {
        Some(path) => {
            let document = render::document_budget().map_err(|e| text(&e))?;
            let bytes = if path == "-" {
                read(&mut std::io::stdin().lock(), &document, largest(), HERE)
                    .map_err(Stop::Refused)?
            } else {
                let mut file = std::fs::File::open(path).map_err(|e| Stop::Refused(text(&e)))?;
                read(&mut file, &document, largest(), HERE).map_err(Stop::Refused)?
            };
            let cache = Budget::new(window::CACHE_BYTES).map_err(|e| text(&e))?;
            let (renderer, layout) =
                render::start(bytes, document, &window, cache).map_err(|e| match e {
                    // The document itself does not open: no window is made.
                    render::Refused::Pdf(_) => Stop::Refused(text(&e)),
                    _ => Stop::Failed(text(&e)),
                })?;
            window::Shown::Document(renderer, layout)
        }
        None => window::Shown::Waiting,
    };
    let documents = intake::start(
        td_alloc::Alloc::UNLIMITED,
        setting,
        std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().as_deref(),
    );
    // A window waiting for a document no intake can bring would wait
    // forever: none is made.
    if documents.is_none() && matches!(shown, window::Shown::Waiting) {
        return Err(Stop::Failed(text(
            &"no document, and no intake to take one",
        )));
    }
    let name = BudgetString::copy(&window, named).map_err(|e| text(&e))?;
    // The size td-ui's window starts at, until the compositor says.
    let (width, height) = (td_ui::window::DEFAULT_WIDTH, td_ui::window::DEFAULT_HEIGHT);
    let surface = Surface::new(width, height, Scale::default()).map_err(|e| text(&e))?;
    let intake = window::Intake {
        documents,
        read: handed,
    };
    let mut viewer =
        window::Viewer::new(name, shown, intake, surface, &window).map_err(|e| text(&e))?;
    let endpoint = td_ui::wayland::endpoint(
        std::env::var_os("WAYLAND_SOCKET"),
        std::env::var_os("WAYLAND_DISPLAY"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    )?;
    let stream = td_ui::wayland::connect(endpoint)?;
    let typeface = td_ui::pinned_face::load_or_note(
        "td-pdf-view",
        std::env::var_os(td_ui::pinned_face::SETTING).as_deref(),
    );
    td_ui::window::run(&mut viewer, stream, std::env::temp_dir(), typeface)?;
    // A window that quit for an intake gone with nothing shown failed, as
    // one never made for want of an intake does.
    if let Some(why) = viewer.opening_failure() {
        return Err(Stop::Failed(text(why)));
    }
    if viewer.abandoned() {
        return Err(Stop::Failed(text(&"the document intake has gone")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_document_is_read_within_its_limit_and_no_room_past_it() {
        let budget = Budget::new(1 << 20).unwrap();
        let data = [7u8; 200_000];
        let read_with = |limit| read(&mut &data[..], &budget, limit, HERE);
        let bytes = read_with(200_000).unwrap();
        assert_eq!(bytes.as_slice(), &data[..]);
        assert!(bytes.capacity() <= 200_000);
        // Refusals with room to say why say it.
        assert!(read_with(199_999).is_err_and(|why| why.contains("larger")));
        // A budget too small for it is refused, not exceeded.
        let small = Budget::new(64 << 10).unwrap();
        assert!(
            read(&mut &data[..], &small, 200_000, HERE).is_err_and(|why| why.contains("memory"))
        );
    }

    /// A source whose first read gives `first` bytes, as a pipe may, and the
    /// later ones up to `later`.
    struct Short<'a> {
        data: &'a [u8],
        first: usize,
        later: usize,
    }

    impl Read for Short<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let most = std::mem::replace(&mut self.first, self.later).min(buffer.len());
            self.data.read(&mut buffer[..most])
        }
    }

    #[test]
    fn a_document_as_large_as_the_limit_is_read_however_short_the_reads() {
        let limit = 1 << 20;
        let data = vec![7u8; limit];
        for (first, later) in [
            (1, usize::MAX),
            (33_000, usize::MAX),
            (48 << 10, usize::MAX),
            (33_000, 33_000),
            (48 << 10, 48 << 10),
            (4096, 4096),
            (usize::MAX, usize::MAX),
        ] {
            let budget = Budget::new(read_peak(limit)).unwrap();
            let mut source = Short {
                data: &data,
                first,
                later,
            };
            let bytes = read(&mut source, &budget, limit, HERE);
            assert!(bytes.is_ok_and(|bytes| bytes.len() == limit), "{first}");
        }
    }

    #[test]
    fn the_documents_budget_holds_every_step_to_the_largest_document() {
        // The charges of the rooms alone: a test's memory is capped below them.
        for limit in [td_pdf::MAX_INPUT, td_pdf::MAX_INPUT - 1, (512 << 20) + 1] {
            let budget = render::document_budget().unwrap();
            let (mut held, mut _charge) = (0, None);
            while held < limit {
                let next = room(held + 1, limit);
                assert!(next > held);
                let grown = budget.charge(next);
                assert!(grown.is_ok(), "{next} beside {held}");
                (held, _charge) = (next, grown.ok());
            }
            assert_eq!(held, limit);
            // And then its store.
            assert!(budget.charge(512 << 20).is_ok());
        }
    }

    #[test]
    #[ignore = "touches 1.5 GiB: run with TD_RUN_CAPPED_MIB=2048"]
    fn the_largest_document_is_read_whole() {
        let mut source = std::io::repeat(7).take(td_pdf::MAX_INPUT as u64);
        let budget = render::document_budget().unwrap();
        let bytes = read(&mut source, &budget, td_pdf::MAX_INPUT, HERE).unwrap();
        assert_eq!(bytes.len(), td_pdf::MAX_INPUT);
        drop(bytes);
        let mut source = std::io::repeat(7).take(td_pdf::MAX_INPUT as u64 + 1);
        let refused = read(&mut source, &budget, td_pdf::MAX_INPUT, HERE).err();
        assert!(refused.unwrap().contains("the 1024 MiB"));
    }

    #[test]
    fn a_document_may_be_an_eighth_of_the_memory() {
        let said = b"MemTotal:       16315372 kB\nMemFree:         1 kB\n";
        assert_eq!(memory(said), Some(16_315_372 << 10));
        for odd in [&b""[..], b"MemTotal: x kB\n", b"MemFree: 1 kB\n", b"\xff"] {
            assert_eq!(memory(odd), None);
        }
        assert!((256 << 20..=td_pdf::MAX_INPUT).contains(&largest()));
        let budget = Budget::new(1 << 20).unwrap();
        let why = read(&mut &[7u8; 3][..], &budget, 2, HERE).unwrap_err();
        assert_eq!(
            why,
            "larger than the 0 MiB td-pdf-view reads with the memory there is"
        );
    }
    #[test]
    fn a_read_refused_its_reservations_is_refused_and_says_so_if_it_can() {
        let data = [7u8; 200_000];
        let mut silent = false;
        for attempts in 0.. {
            let budget = Budget::with_reservation_limit(1 << 20, attempts).unwrap();
            match read(&mut &data[..], &budget, 200_000, HERE) {
                Ok(bytes) => {
                    assert_eq!(bytes.as_slice(), &data[..]);
                    break;
                }
                // With no attempt left to write its text, the refusal is
                // empty: what `main` says as memory's.
                Err(why) => silent |= why.is_empty(),
            }
            assert!(attempts < 64);
        }
        assert!(silent);
    }

    /// A source that fails as a disk or a pipe can.
    struct Broken;

    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("the disk went away"))
        }
    }

    #[test]
    fn a_source_that_fails_is_refused_with_its_own_words() {
        let budget = Budget::new(1 << 20).unwrap();
        let refused = read(&mut Broken, &budget, 1 << 10, HERE);
        assert!(refused.is_err_and(|why| why.contains("the disk went away")));
    }

    fn handed_document(directory: &str, name: &str) -> intake::Handed {
        intake::Handed {
            directory: directory.into(),
            name: name.into(),
        }
    }

    /// A handed copy is read from its subdirectory in the handoff
    /// directory; a link, a directory or a name the portal never makes is
    /// refused, whatever is on disk.
    #[test]
    fn a_handed_copy_is_read_there_and_nowhere_else() {
        use std::os::unix::fs::symlink;
        let dir = temp_dir::TempDir::new("td-pdf-view-handed").unwrap();
        let root = dir.path().join("Opened");
        std::fs::create_dir_all(root.join("18c-1")).unwrap();
        std::fs::write(root.join("18c-1/a.pdf"), b"%PDF-1.7").unwrap();
        std::fs::write(dir.path().join("secret.pdf"), b"secret").unwrap();
        symlink(dir.path().join("secret.pdf"), root.join("18c-1/link.pdf")).unwrap();
        symlink(root.join("18c-1"), root.join("18c-2")).unwrap();
        std::fs::create_dir(root.join("18c-1/sub.pdf")).unwrap();
        let root = root.to_str().unwrap();
        let budget = Budget::new(1 << 20).unwrap();
        let read = |directory, name| handed_in(root, &handed_document(directory, name), &budget);
        assert_eq!(read("18c-1", "a.pdf").unwrap().as_slice(), b"%PDF-1.7");
        for (directory, name) in [
            ("18c-1", "link.pdf"),
            ("18c-2", "a.pdf"),
            ("18c-1", "sub.pdf"),
            ("18c-1", "missing.pdf"),
            ("..", "secret.pdf"),
            ("18c-1", "../../secret.pdf"),
        ] {
            assert!(read(directory, name).is_err(), "{directory}/{name}");
        }
    }
}
