//! `td-pdf-view FILE`, or `-` for standard input: the document read whole
//! into its budget, opened by the render thread, and shown in a window
//! on the compositor the environment names (DESIGN.md, "The program").

#![forbid(unsafe_code)]

mod render;
mod window;

use std::io::Read;
use std::process::ExitCode;

use td_alloc::{Budget, BudgetString, BudgetVec};
use td_ui::raster::{Scale, Surface};

/// The window's own storage: its layout of the pages, its title and
/// the mailbox.
const WINDOW_BYTES: usize = 64 << 20;

const USAGE: &str =
    "usage: td-pdf-view FILE\n       td-pdf-view -    (the document on standard input)";

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(path), None) = (args.next(), args.next()) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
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
    let (why, code) = match run(&path, named) {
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

/// Reads `source` whole, at most `limit` bytes, into storage charged to
/// `budget`. Its room is doubled as it fills, but never past `limit`, so
/// the bytes held stay charged at no more than the most it reads.
fn read(source: &mut dyn Read, budget: &Budget, limit: usize) -> Result<BudgetVec<u8>, String> {
    let refused = |what: &str| -> String {
        td_alloc::format_in(budget, format_args!("{what}")).unwrap_or_default()
    };
    let memory = || refused("not enough memory for the document");
    let mut bytes = BudgetVec::new(budget).map_err(|_| memory())?;
    let mut chunk = [0u8; 64 << 10];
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
            return Err(refused("larger than td-pdf-view reads (256 MiB)"));
        }
        if need > bytes.capacity() {
            // Moved into room of its own choosing, held to the limit.
            let room = bytes.capacity().saturating_mul(2).max(need).min(limit);
            let mut grown =
                td_alloc::BudgetVec::with_capacity(budget, room).map_err(|_| memory())?;
            grown.try_extend_from_slice(&bytes).map_err(|_| memory())?;
            bytes = grown;
        }
        let part = chunk.get(..read).unwrap_or_default();
        bytes.try_extend_from_slice(part).map_err(|_| memory())?;
    }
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

fn run(path: &std::ffi::OsStr, named: &str) -> Result<(), Stop> {
    // The window's budget first: what the program says of a refusal is
    // written under it.
    let window = Budget::new(WINDOW_BYTES).map_err(|_| String::new())?;
    let text = |error: &dyn std::fmt::Display| {
        td_alloc::format_in(&window, format_args!("{error}")).unwrap_or_default()
    };
    let document = Budget::new(render::DOCUMENT_BYTES).map_err(|e| text(&e))?;
    let bytes = if path == "-" {
        read(&mut std::io::stdin().lock(), &document, td_pdf::MAX_INPUT).map_err(Stop::Refused)?
    } else {
        let mut file = std::fs::File::open(path).map_err(|e| Stop::Refused(text(&e)))?;
        read(&mut file, &document, td_pdf::MAX_INPUT).map_err(Stop::Refused)?
    };
    let cache = Budget::new(window::CACHE_BYTES).map_err(|e| text(&e))?;
    let (renderer, layout) =
        render::start(bytes, document, &window, cache).map_err(|e| match e {
            // The document itself does not open: no window is made.
            render::Refused::Pdf(_) => Stop::Refused(text(&e)),
            _ => Stop::Failed(text(&e)),
        })?;
    let name = BudgetString::copy(&window, named).map_err(|e| text(&e))?;
    // The size td-ui's window starts at, until the compositor says.
    let (width, height) = (td_ui::window::DEFAULT_WIDTH, td_ui::window::DEFAULT_HEIGHT);
    let surface = Surface::new(width, height, Scale::default()).map_err(|e| text(&e))?;
    let mut viewer =
        window::Viewer::new(name, layout, renderer, surface, &window).map_err(|e| text(&e))?;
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
    Ok(td_ui::window::run(
        &mut viewer,
        stream,
        std::env::temp_dir(),
        typeface,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_document_is_read_within_its_limit_and_no_room_past_it() {
        let budget = Budget::new(1 << 20).unwrap();
        let data = [7u8; 200_000];
        let read_with = |limit| read(&mut &data[..], &budget, limit);
        let bytes = read_with(200_000).unwrap();
        assert_eq!(bytes.as_slice(), &data[..]);
        assert!(bytes.capacity() <= 200_000);
        // Refusals with room to say why say it.
        assert!(read_with(199_999).is_err_and(|why| why.contains("larger")));
        // A budget too small for it is refused, not exceeded.
        let small = Budget::new(64 << 10).unwrap();
        assert!(read(&mut &data[..], &small, 200_000).is_err_and(|why| why.contains("memory")));
    }

    #[test]
    fn a_read_refused_its_reservations_is_refused_and_says_so_if_it_can() {
        let data = [7u8; 200_000];
        let mut silent = false;
        for attempts in 0.. {
            let budget = Budget::with_reservation_limit(1 << 20, attempts).unwrap();
            match read(&mut &data[..], &budget, 200_000) {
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
        let refused = read(&mut Broken, &budget, 1 << 10);
        assert!(refused.is_err_and(|why| why.contains("the disk went away")));
    }
}
