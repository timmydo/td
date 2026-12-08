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
    match run(&path, named) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("td-pdf-view: {shown}: {why}");
            ExitCode::FAILURE
        }
    }
}

/// Reads `source` whole, at most `limit` bytes, into storage charged to
/// `budget`. Its room is doubled as it fills, but never past `limit`, so
/// the bytes held stay charged at no more than the most it reads.
fn read(source: &mut dyn Read, budget: &Budget, limit: usize) -> Result<BudgetVec<u8>, String> {
    let refused =
        |what: &str| -> String { td_alloc::format(format_args!("{what}")).unwrap_or_default() };
    let memory = || refused("not enough memory for the document");
    let mut bytes = BudgetVec::new(budget).map_err(|_| memory())?;
    let mut chunk = [0u8; 64 << 10];
    loop {
        let read = match source.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(td_alloc::format(format_args!("{error}")).unwrap_or_default()),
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

fn run(path: &std::ffi::OsStr, named: &str) -> Result<(), String> {
    let text = |error: &dyn std::fmt::Display| {
        td_alloc::format(format_args!("{error}")).unwrap_or_default()
    };
    let document = Budget::new(render::DOCUMENT_BYTES).map_err(|e| text(&e))?;
    let bytes = if path == "-" {
        read(&mut std::io::stdin().lock(), &document, td_pdf::MAX_INPUT)?
    } else {
        let mut file = std::fs::File::open(path).map_err(|e| text(&e))?;
        read(&mut file, &document, td_pdf::MAX_INPUT)?
    };
    let window = Budget::new(WINDOW_BYTES).map_err(|e| text(&e))?;
    let cache = Budget::new(window::CACHE_BYTES).map_err(|e| text(&e))?;
    let (renderer, layout) =
        render::start(bytes, document, &window, cache).map_err(|e| text(&e))?;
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
    td_ui::window::run(&mut viewer, stream, std::env::temp_dir(), typeface)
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
        assert!(read_with(199_999).is_err());
        // A budget too small for it is refused, not exceeded.
        let small = Budget::new(64 << 10).unwrap();
        assert!(read(&mut &data[..], &small, 200_000).is_err());
    }
}
