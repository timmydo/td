#![forbid(unsafe_code)]

//! The command line: `probe` prints what a file's container says and
//! optionally decodes its raw strip; `develop` renders it to a PPM;
//! `import`, `list`, `flag` and `edit` are the library's headless verbs;
//! `--replay` is the window without a display, the cull controller behind
//! td-ui's driven seam, and `open` the window itself (`window`), the same
//! controller on the display. This is the one place in the crate that
//! opens files, reads the clock or asks for the thread count; the library
//! modules take bytes and buffers, and the window takes its thumbnails
//! from here.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;
use td_photo::image::IMAGE_RESERVATIONS;

use td_ui::driven::{self, Binding, Input, Outcome};
use td_ui::finder;
use td_ui::raster::{Composition, Scale, Surface};
use td_ui::xdg::{self, Base};

use td_photo::auto::{self, Auto};
use td_photo::color::{camera_color, CameraColor, Transfer};
use td_photo::develop::{self, Params, MAX_THREADS};
use td_photo::image::{self, read_ppm, write_ppm, Rgb8};
use td_photo::library::{self, Filter, Flag, Key, Sidecar, Step, StepKey};
use td_photo::look::{self, Look};
use td_photo::nef::{self, Nef};
use td_photo::settings::{self, Format, Settings};
use td_photo::ui::{self, Effect, Photo};
use td_photo::{av1, avif, camera, exif, jpeg, matching, tiff};

mod window;

const HELP: &str = concat!(
    "td-photo probe FILE [--decode]\n",
    "  Prints what the container says: body, raw geometry, codec, crop,\n",
    "  black level, white balance, exposure facts and embedded previews\n",
    "  with their geometry. --decode also decodes the raw strip and every\n",
    "  preview and prints their statistics and hashes.\n",
    "td-photo develop FILE OUT.ppm [--long-edge N] [--exposure STOPS]\n",
    "                 [--contrast C] [--highlights A] [--shadows A]\n",
    "                 [--whites A] [--blacks A] [--clarity A]\n",
    "                 [--lighting A] [--look STEM] [--look-intensity I]\n",
    "                 [--crop \"X Y W H\"]\n",
    "  Develops the raw to 8-bit sRGB at most N pixels on the long side\n",
    "  (default 1600) with an exposure offset in stops (default 0), the\n",
    "  contrast C (-1.00 to 1.00, the tone's steepness about grey 2^C;\n",
    "  default 0), the tonal regions' amounts A (-1.00 to 1.00 each,\n",
    "  default 0: the highlights and shadows lowered or raised, the white\n",
    "  and black ends moved), the clarity A (-1.00 to 1.00, local contrast\n",
    "  raised or smoothed; default 0), the lighting A (-1.00 to 1.00, dark\n",
    "  neighbourhoods lifted and, past exposure 0, bright ones held under\n",
    "  white, or the reverse; default 0), the look STEM (see looks;\n",
    "  default none) at the intensity I (0.00 to 2.00, the share of the\n",
    "  look; default 1.00) and the crop \"X Y W H\", four fractions of the\n",
    "  oriented frame as the sidecar spells it (default the whole frame),\n",
    "  written through a fresh\n",
    "  OUT.ppm.tmp and linked into place. OUT.ppm must not exist: td-photo\n",
    "  never overwrites a file.\n",
    "td-photo export FILE [--format jpeg|avif] [--quality N]\n",
    "                 [--long-edge N|full]\n",
    "  Renders FILE's raw at full resolution (a bilinear demosaic, in row\n",
    "  bands) with its sidecar's exposure, contrast, tonal regions,\n",
    "  clarity, lighting, crop, look and look intensity, shrinks it to N\n",
    "  pixels on the long side when --long-edge asks (default full, never\n",
    "  enlarged), and writes it as a JPEG (4:4:4; the default) or an\n",
    "  AVIF (8-bit 4:2:0) at --quality 1 to 100 (default 92) into exported/\n",
    "  beside FILE: STEM.jpg, or STEM-2.jpg, STEM-3.jpg ... when that name\n",
    "  is taken (STEM.avif likewise), through a fresh STEM.jpg.tmp or\n",
    "  STEM.avif.tmp linked into place. Either carries the raw's camera,\n",
    "  lens, exposure and date as Exif (no GPS, no serial numbers). Never\n",
    "  overwrites, and a sidecar the reader refuses refuses the export\n",
    "  rather than dropping its edits.\n",
    "td-photo export-picks ROLL [--format jpeg|avif] [--quality N]\n",
    "                 [--long-edge N|full]\n",
    "  Exports every pick in ROLL (flag pick in its sidecar) as export\n",
    "  does, in name order, one line each: exported NAME -> OUT, or failed\n",
    "  NAME: why; the run fails after the rest when any failed. The window's\n",
    "  Export view does the same with the settings it keeps in\n",
    "  $XDG_CONFIG_HOME/td-photo/export (~/.config/td-photo/export when\n",
    "  that is not absolute); the verbs take theirs on the command line.\n",
    "td-photo auto-picks ROLL\n",
    "  Gives every pick in ROLL whose sidecar sets neither exposure nor\n",
    "  contrast the step edit FILE auto writes, in name order, one line\n",
    "  each: auto NAME: E C, kept NAME: exposure or contrast set, or\n",
    "  failed NAME: why, then a count; the run fails after the rest when\n",
    "  any failed. The window's A does the same in the background.\n",
    "td-photo thumb FILE OUT.ppm [--long-edge N] [--cache]\n",
    "  Writes the thumbnail: the smallest embedded preview that covers N\n",
    "  pixels on the long side (default 400), decoded at the coarsest\n",
    "  scale that still covers N, resampled to exactly N and turned the\n",
    "  way the camera was held. OUT.ppm must not exist. --cache answers\n",
    "  from and fills the thumbnail cache; a cache that cannot be used is\n",
    "  reported on stderr and the thumbnail is written all the same.\n",
    "td-photo cache path | clear\n",
    "  Prints the cache directory ($XDG_CACHE_HOME/td-photo when that is\n",
    "  absolute, else ~/.cache/td-photo), or removes every thumbnail.\n",
    "td-photo looks [STEM]\n",
    "  Lists the looks, one per line: stem, user or built-in, and its name\n",
    "  or why the file is refused, tab-separated. User looks are\n",
    "  $XDG_CONFIG_HOME/td-photo/looks/STEM.look (~/.config/td-photo/looks/\n",
    "  when that is not absolute) and shadow built-in ones of the same\n",
    "  stem. With STEM, prints that look's text.\n",
    "td-photo default-look [STEM | -]\n",
    "  Prints the default look's stem (- without one), or makes STEM the\n",
    "  default (a look that must resolve), or with - clears it; kept in\n",
    "  $XDG_CONFIG_HOME/td-photo/default-look. A photo whose sidecar sets\n",
    "  no look develops with the default in the window, --preview and\n",
    "  export (the develop verb takes only --look); a sidecar's `look\n",
    "  none` is no look over it. The window reads it when it opens and\n",
    "  exports with what it holds; its D (default-look) makes the\n",
    "  developed photo's look the default, or with that look cleared\n",
    "  (look none) clears it. A default naming no look is none.\n",
    "td-photo match-look ROLL [--name STEM]\n",
    "  Fits a look to the camera's own rendering: up to 16 of ROLL's\n",
    "  photos, spread over it, each developed plain (0 EV, nothing set)\n",
    "  and set beside its embedded preview, give a tone curve on each\n",
    "  channel through their pooled luminance quantiles and a saturation\n",
    "  from their chroma after it. Writes it as the user look STEM\n",
    "  (default camera-match), never over one already there; a photo\n",
    "  whose preview or raw cannot be made is skipped with a note. Each\n",
    "  chosen raw is developed whole (seconds each for a large one). The\n",
    "  look carries the camera's brightness: at an exposure moved from 0\n",
    "  it adds to it. The window's M fits the open roll the same way into\n",
    "  the first free camera-match, camera-match-2, ... in the background.\n",
    "td-photo import SRC DEST\n",
    "  Copies every NEF under SRC (eight folders deep, links under SRC\n",
    "  not followed) into DEST/YYYY/YYYY-MM-DD/ by its capture time, or\n",
    "  into DEST/undated/, through NAME.part linked into place. A copy\n",
    "  already there with the same bytes is skipped; one that differs, or\n",
    "  anything else at that name, is a conflict, and a source that\n",
    "  cannot be read is unread: each is reported with why and left\n",
    "  alone, and the run fails after the rest. SRC is never written.\n",
    "td-photo list ROLL [--picks | --rejects | --unflagged]\n",
    "  One line per original in ROLL: name, flag, exposure, contrast,\n",
    "  crop, look, look intensity, highlights, shadows, whites, blacks,\n",
    "  clarity, lighting and the sidecar's state (none, ok, or error and\n",
    "  why), tab-separated.\n",
    "td-photo flag FILE pick | reject | clear\n",
    "  Sets or clears the cull flag in FILE's sidecar.\n",
    "td-photo delete-rejected ROLL\n",
    "  Moves ROLL's rejects (flag reject in the sidecar) with their sidecars\n",
    "  into ROLL/rejected/, each reported as moved, kept with why when a\n",
    "  name there is taken or the move fails, or moved without its sidecar\n",
    "  when only the sidecar's move failed; the run fails after the rest\n",
    "  when any was kept or split. Each file is linked into rejected/ before\n",
    "  its old name is dropped, so no name is replaced and no file is lost.\n",
    "td-photo edit FILE [KEY VALUE ... | auto | spot X Y | reset | undo]\n",
    "  Prints FILE's sidecar, or sets exposure STOPS (-5.00 to 5.00),\n",
    "  contrast C (-1.00 to 1.00), crop X Y W H (fractions to four\n",
    "  decimals), look STEM, look-intensity I (0.00 to 2.00), highlights,\n",
    "  shadows, whites, blacks, clarity or lighting A (-1.00 to 1.00) or\n",
    "  flag pick|reject;\n",
    "  a VALUE of - clears the key. A develop key set is a step of the\n",
    "  sidecar's history (step-N lines, the keys their summary); auto\n",
    "  chooses exposure and contrast from the photo's tones over its crop\n",
    "  as one step, spot X Y does so metered on the spot at the fractions\n",
    "  X Y of the photo as shown (D.DDDD), its exposure putting that spot\n",
    "  a little over middle grey as a face wants, undo takes the last step\n",
    "  back and reset clears all but the flag. The sidecar\n",
    "  is written through NAME.edit.tmp and renamed into place, the one\n",
    "  file td-photo replaces, since it is its own.\n",
    "td-photo [open [ROLL] [--control-socket PATH]]\n",
    "  Opens the window on the Wayland display, on ROLL if given, a\n",
    "  folder of originals: the roll as a grid of thumbnails from the\n",
    "  camera's embedded previews, culled with the keys --help actions\n",
    "  lists; `o` in the window chooses a roll through a folder finder.\n",
    "  td-photo alone is `open` with no roll. --control-socket\n",
    "  serves the --replay vocabulary on a private socket at PATH\n",
    "  (absolute, at most 107 bytes) for an agent driving the live window.\n",
    "td-photo --replay [--size WxH] [ROLL]\n",
    "  The window without a display: requests on stdin, answers on\n",
    "  stdout in td-ui's driving envelope, over the cull actions; ROLL is\n",
    "  opened at the start. See DESIGN.md, Driving.\n",
    "td-photo --preview WxH [ROLL] [--develop [POSITION] [--zoom]\n",
    "                                [--compare] | --single [POSITION]]\n",
    "  Writes what the window would show for ROLL at WxH once every\n",
    "  thumbnail it wants is in, as a PPM on stdout; --develop the\n",
    "  develop view of the photo at POSITION (the first), --zoom its\n",
    "  box at 100%, --compare the camera's own JPEG in the box; --single\n",
    "  [POSITION] the single view instead.\n",
    "td-photo --help actions\n",
    "  Prints the action table: name, key, arguments and what it does.\n",
    "Other: --help\n",
    "Supported: Nikon Z 8 14-bit lossless-compressed NEF (see DESIGN.md).\n",
);

const DEFAULT_LONG_EDGE: usize = 1600;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        // The window is what td-photo is; the verbs are its batch face.
        [] => window::open(&[]),
        [flag, sub] if flag == "--help" && sub == "actions" => help_actions(),
        [flag] if flag == "--help" => help(),
        [_, flag, ..] if flag == "--help" => help(),
        [flag, rest @ ..] if flag == "--replay" => replay(rest),
        [flag, rest @ ..] if flag == "--preview" => window::preview(rest),
        [verb, rest @ ..] if verb == "open" => window::open(rest),
        [verb, file, rest @ ..] if verb == "probe" => probe(Path::new(file), rest),
        [verb] if verb == "probe" => Err("probe needs FILE; see --help".to_string()),
        [verb, file, out, rest @ ..] if verb == "develop" => {
            develop_file(Path::new(file), Path::new(out), rest)
        }
        [verb, ..] if verb == "develop" => {
            Err("develop needs FILE and OUT.ppm; see --help".to_string())
        }
        [verb, file, rest @ ..] if verb == "export" => export(Path::new(file), rest),
        [verb] if verb == "export" => Err("export needs FILE; see --help".to_string()),
        [verb, roll, rest @ ..] if verb == "export-picks" => export_picks(Path::new(roll), rest),
        [verb] if verb == "export-picks" => Err("export-picks needs ROLL; see --help".to_string()),
        [verb, roll, rest @ ..] if verb == "auto-picks" => auto_picks(Path::new(roll), rest),
        [verb] if verb == "auto-picks" => Err("auto-picks needs ROLL; see --help".to_string()),
        [verb, file, out, rest @ ..] if verb == "thumb" => {
            thumb_file(Path::new(file), Path::new(out), rest)
        }
        [verb, ..] if verb == "thumb" => {
            Err("thumb needs FILE and OUT.ppm; see --help".to_string())
        }
        [verb, sub] if verb == "cache" && sub == "path" => cache_path(),
        [verb, sub] if verb == "cache" && sub == "clear" => cache_clear(),
        [verb, ..] if verb == "cache" => Err("cache needs path or clear; see --help".to_string()),
        [verb, roll, rest @ ..] if verb == "match-look" => match_look(Path::new(roll), rest),
        [verb] if verb == "match-look" => Err("match-look needs ROLL; see --help".to_string()),
        [verb] if verb == "default-look" => default_look(None),
        [verb, stem] if verb == "default-look" => default_look(Some(stem)),
        [verb, ..] if verb == "default-look" => {
            Err("default-look takes at most STEM or -; see --help".to_string())
        }
        [verb] if verb == "looks" => looks(None),
        [verb, stem] if verb == "looks" => looks(Some(stem)),
        [verb, ..] if verb == "looks" => Err("looks takes at most STEM; see --help".to_string()),
        [verb, src, dest] if verb == "import" => import(Path::new(src), Path::new(dest)),
        [verb, ..] if verb == "import" => Err("import needs SRC and DEST; see --help".to_string()),
        [verb, roll, rest @ ..] if verb == "list" => list(Path::new(roll), rest),
        [verb] if verb == "list" => Err("list needs ROLL; see --help".to_string()),
        [verb, file, word] if verb == "flag" => flag(Path::new(file), word),
        [verb, ..] if verb == "flag" => {
            Err("flag needs FILE and pick, reject or clear; see --help".to_string())
        }
        [verb, roll] if verb == "delete-rejected" => delete_rejected(Path::new(roll)),
        [verb, ..] if verb == "delete-rejected" => {
            Err("delete-rejected needs ROLL; see --help".to_string())
        }
        [verb, file, rest @ ..] if verb == "edit" => edit(Path::new(file), rest),
        [verb] if verb == "edit" => Err("edit needs FILE; see --help".to_string()),
        _ => Err("unrecognized arguments; see --help".to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            // A failed write to stderr has nowhere to be reported.
            let _ = writeln!(io::stderr().lock(), "td-photo: {message}");
            ExitCode::FAILURE
        }
    }
}

fn help() -> Result<(), String> {
    io::stdout()
        .lock()
        .write_all(HELP.as_bytes())
        .map_err(|e| e.to_string())
}

/// The value after `name` among `rest`, if present.
fn option(rest: &[OsString], name: &str) -> Result<Option<String>, String> {
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        if arg == name {
            let value = iter.next().ok_or_else(|| format!("{name} needs a value"))?;
            return value
                .to_str()
                .map(|s| Some(s.to_string()))
                .ok_or_else(|| format!("{name} value is not UTF-8"));
        }
    }
    Ok(None)
}

fn check_flags(
    rest: &[OsString],
    allowed_options: &[&str],
    allowed_switches: &[&str],
) -> Result<(), String> {
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        let text = arg.to_str().unwrap_or("");
        if allowed_options.contains(&text) {
            iter.next();
        } else if !allowed_switches.contains(&text) {
            return Err(format!("unrecognized argument {text:?}; see --help"));
        }
    }
    Ok(())
}

fn threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(MAX_THREADS)
}

/// Reads a regular file of at most `MAX_FILE_BYTES`. The ceiling bounds
/// the read itself, not only the size the file claimed before it: a file
/// that grows, or a device whose length says nothing, is refused too.
fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    read_file_stamped(path).map(|(data, _)| data)
}

/// What a cache key says about an original: where the name resolved, how
/// long the file was and when it last changed.
#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    resolved: PathBuf,
    len: u64,
    secs: u64,
    nanos: u32,
}

fn stamp(resolved: PathBuf, meta: &fs::Metadata) -> Stamp {
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .unwrap_or_default();
    Stamp {
        resolved,
        len: meta.len(),
        secs: modified.as_secs(),
        nanos: modified.subsec_nanos(),
    }
}

/// The stamp of `path` as it stands, without reading it.
fn stamp_of(path: &Path) -> Result<Stamp, String> {
    let named = |e: io::Error| format!("{}: {e}", path.display());
    let resolved = fs::canonicalize(path).map_err(named)?;
    let meta = fs::metadata(&resolved).map_err(named)?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    Ok(stamp(resolved, &meta))
}

/// `read_file`, with the stamp of what was read: the metadata is taken
/// from the open file after the last byte, and the name resolved again,
/// so a caller can tell whether the bytes are the file a stamp described;
/// a stamp that cannot be taken is `None`, and nothing is cached.
fn read_file_stamped(path: &Path) -> Result<(Vec<u8>, Option<Stamp>), String> {
    let named = |e: io::Error| format!("{}: {e}", path.display());
    let file = fs::File::open(path).map_err(named)?;
    let meta = file.metadata().map_err(named)?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let ceiling = tiff::MAX_FILE_BYTES as u64;
    if meta.len() > ceiling {
        return Err(format!(
            "{}: {} bytes exceeds the {} byte ceiling",
            path.display(),
            meta.len(),
            ceiling
        ));
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    (&file)
        .take(ceiling + 1)
        .read_to_end(&mut data)
        .map_err(named)?;
    if data.len() as u64 > ceiling {
        return Err(format!(
            "{}: grew past the {ceiling} byte ceiling while being read",
            path.display()
        ));
    }
    // The stamp serves the cache alone: a name renamed away meanwhile
    // leaves the bytes good and the stamp `None`.
    let after = file
        .metadata()
        .ok()
        .and_then(|meta| fs::canonicalize(path).ok().map(|r| stamp(r, &meta)));
    Ok((data, after))
}

fn describe(nef: &Nef, data: &[u8], out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "size: {}", data.len())?;
    writeln!(out, "make: {}", nef.make)?;
    writeln!(out, "model: {}", nef.model)?;
    match camera::find(&nef.make, &nef.model) {
        Some(c) => writeln!(out, "camera: known (black {}, white {})", c.black, c.white)?,
        None => writeln!(out, "camera: unknown (not in the table)")?,
    }
    let raw = &nef.raw;
    writeln!(
        out,
        "raw: {}x{} {}-bit compression {} cfa {} strip {}+{}",
        raw.width,
        raw.height,
        raw.bits,
        raw.compression,
        raw.cfa.name(),
        raw.strip.0,
        raw.strip.1
    )?;
    let crop = nef.crop();
    writeln!(
        out,
        "crop: {},{} {}x{}{}",
        crop.left,
        crop.top,
        crop.width,
        crop.height,
        if nef.maker.crop.is_some() {
            ""
        } else {
            " (full frame)"
        }
    )?;
    match nef.maker.black {
        Some(b) => writeln!(out, "black: {b}")?,
        None => writeln!(out, "black: (camera table)")?,
    }
    match nef.maker.wb {
        Some((r, b)) => writeln!(out, "white balance: r {r:.4} b {b:.4}")?,
        None => writeln!(out, "white balance: (daylight)")?,
    }
    if matches!(nef.orientation, 1 | 3 | 6 | 8) {
        writeln!(out, "orientation: {}", nef.orientation)?;
    } else {
        writeln!(out, "orientation: {} (treated as 1)", nef.orientation)?;
    }
    let e = &nef.exposure;
    let mut facts = Vec::new();
    if let Some((n, d)) = e.time {
        if n < d && n != 0 {
            facts.push(format!("1/{} s", d / n));
        } else if d != 0 {
            facts.push(format!("{:.1} s", n as f32 / d as f32));
        }
    }
    if let Some((n, d)) = e.aperture {
        if d != 0 {
            facts.push(format!("f/{:.1}", n as f32 / d as f32));
        }
    }
    if let Some(iso) = e.iso {
        facts.push(format!("ISO {iso}"));
    }
    if let Some((n, d)) = e.focal_length {
        if d != 0 {
            facts.push(format!("{:.0} mm", n as f32 / d as f32));
        }
    }
    writeln!(out, "exposure: {}", facts.join(" "))?;
    if let Some(taken) = &e.taken {
        writeln!(out, "taken: {taken}")?;
    }
    if let Some(lens) = &e.lens {
        writeln!(out, "lens: {lens}")?;
    }
    for p in &nef.previews {
        match data.get(p.offset..p.offset.saturating_add(p.len)) {
            Some(bytes) => match td_jpeg::header(&IMAGE_RESERVATIONS, bytes) {
                Ok(h) => writeln!(
                    out,
                    "preview: {}+{} {}x{} {} component(s) sampling {}x{}",
                    p.offset, p.len, h.width, h.height, h.components, h.sampling.0, h.sampling.1
                )?,
                Err(e) => writeln!(out, "preview: {}+{} ({e})", p.offset, p.len)?,
            },
            None => writeln!(out, "preview: {}+{} (outside the file)", p.offset, p.len)?,
        }
    }
    match nef.maker.linearization {
        Some((offset, len)) => writeln!(out, "linearization: {offset}+{len}")?,
        None => writeln!(out, "linearization: none")?,
    }
    Ok(())
}

fn probe(path: &Path, rest: &[OsString]) -> Result<(), String> {
    check_flags(rest, &[], &["--decode"])?;
    let decode = rest.iter().any(|a| a == "--decode");
    let data = read_file(path)?;
    let nef = nef::parse(&data).map_err(|e| format!("{}: {e}", path.display()))?;
    let stdout = io::stdout();
    let mut out = stdout.lock();
    writeln!(out, "file: {}", path.display()).map_err(|e| e.to_string())?;
    describe(&nef, &data, &mut out).map_err(|e| e.to_string())?;
    if let (Some((offset, len)), nef::COMPRESSION_NIKON) =
        (nef.maker.linearization, nef.raw.compression)
    {
        if let Some(table) = data.get(offset..offset.saturating_add(len)) {
            match nef::HuffmanParams::parse(table, nef.raw.bits, nef.maker.endian) {
                Ok(p) => writeln!(
                    out,
                    "huffman: tree {} vpred {:?} max {} split {} curve {}",
                    p.tree,
                    p.vpred,
                    p.max,
                    p.split,
                    p.curve.as_ref().map_or(0, Vec::len)
                )
                .map_err(|e| e.to_string())?,
                Err(e) => writeln!(out, "huffman: {e}").map_err(|e| e.to_string())?,
            }
        }
    }
    if decode {
        let started = Instant::now();
        let decoded = nef::decode(&nef, &data).map_err(|e| format!("{}: {e}", path.display()))?;
        let elapsed = started.elapsed().as_millis();
        let (mut min, mut max, mut sum) = (u16::MAX, 0u16, 0u64);
        // FNV-1a over the samples as little-endian bytes, the oracle
        // tests/fixtures/README.md records for the reference frame.
        let mut digest = driven::Fnv1a64::default();
        for s in &decoded.samples {
            min = min.min(*s);
            max = max.max(*s);
            sum += u64::from(*s);
            digest.update(&s.to_le_bytes());
        }
        let hash = digest.finish();
        let mean = sum as f64 / decoded.samples.len().max(1) as f64;
        writeln!(
            out,
            "decode: {} samples, {} corrupt, min {min} max {max} mean {mean:.1}, {elapsed} ms",
            decoded.samples.len(),
            decoded.corrupt
        )
        .map_err(|e| e.to_string())?;
        writeln!(out, "fnv1a64: {hash:#018x}").map_err(|e| e.to_string())?;
        // Every preview at full scale, hashed the way jpeg_ref.py hashes
        // its RGB bytes, so a new body's previews can be checked against
        // the oracle without committing them.
        for (index, p) in nef.previews.iter().enumerate() {
            let Some(bytes) = data.get(p.offset..p.offset.saturating_add(p.len)) else {
                continue;
            };
            let started = Instant::now();
            match td_jpeg::decode(&IMAGE_RESERVATIONS, bytes, td_jpeg::Scale::Full) {
                Ok(image) => writeln!(
                    out,
                    "preview-decode: {index} {}x{} fnv1a64 {:#018x}, {} ms",
                    image.width,
                    image.height,
                    driven::fnv1a64(&image.data),
                    started.elapsed().as_millis()
                ),
                Err(e) => writeln!(out, "preview-decode: {index} {e}"),
            }
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// The look's intensity, hundredths, as the share the pipeline takes.
// The sidecar's most, read as a share, is the most the pipeline applies.
const _: () = assert!(
    develop::MAX_LOOK_SHARE
        == (library::MAX_LOOK_INTENSITY / library::DEFAULT_LOOK_INTENSITY) as f32
);

pub(crate) fn intensity_share(hundredths: i32) -> f32 {
    hundredths.clamp(0, library::MAX_LOOK_INTENSITY) as f32 / library::DEFAULT_LOOK_INTENSITY as f32
}

fn develop_file(path: &Path, out: &Path, rest: &[OsString]) -> Result<(), String> {
    check_flags(
        rest,
        &[
            "--long-edge",
            "--exposure",
            "--contrast",
            "--highlights",
            "--shadows",
            "--whites",
            "--blacks",
            "--clarity",
            "--lighting",
            "--look",
            "--look-intensity",
            "--crop",
        ],
        &[],
    )?;
    let long_edge = match option(rest, "--long-edge")? {
        Some(text) => text
            .parse::<usize>()
            .ok()
            .filter(|n| (16..=nef::MAX_AXIS).contains(n))
            .ok_or_else(|| format!("--long-edge {text:?} is not 16..=16384"))?,
        None => DEFAULT_LONG_EDGE,
    };
    let exposure = match option(rest, "--exposure")? {
        Some(text) => text
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && (-5.0..=5.0).contains(v))
            .ok_or_else(|| format!("--exposure {text:?} is not -5..=5 stops"))?,
        None => 0.0,
    };
    let contrast = match option(rest, "--contrast")? {
        Some(text) => library::contrast(&text)
            .map_err(|_| format!("--contrast {text:?} is not D.DD in -1.00..=1.00"))?,
        None => 0,
    };
    let tone_flag = |flag: &str, key: Key| -> Result<i32, String> {
        match option(rest, flag)? {
            Some(text) => library::tone(key, &text)
                .map_err(|_| format!("{flag} {text:?} is not D.DD in -1.00..=1.00")),
            None => Ok(0),
        }
    };
    let tone = look::Tone {
        highlights: tone_flag("--highlights", Key::Highlights)?,
        shadows: tone_flag("--shadows", Key::Shadows)?,
        whites: tone_flag("--whites", Key::Whites)?,
        blacks: tone_flag("--blacks", Key::Blacks)?,
    };
    let clarity = match option(rest, "--clarity")? {
        Some(text) => library::clarity(&text)
            .map_err(|_| format!("--clarity {text:?} is not D.DD in -1.00..=1.00"))?,
        None => 0,
    };
    let lighting = match option(rest, "--lighting")? {
        Some(text) => library::lighting(&text)
            .map_err(|_| format!("--lighting {text:?} is not D.DD in -1.00..=1.00"))?,
        None => 0,
    };
    let look_intensity = match option(rest, "--look-intensity")? {
        Some(text) => library::look_intensity(&text)
            .map_err(|_| format!("--look-intensity {text:?} is not D.DD in 0.00..=2.00"))?,
        None => library::DEFAULT_LOOK_INTENSITY,
    };
    // The look, like a bad option, is refused before the camera file is
    // read; a user look that does not parse is an error, not the built-in.
    // The verb develops with what its flags say: no default look, and
    // `none` no look, as a sidecar's is.
    let look = match option(rest, "--look")? {
        Some(stem) if stem == library::NO_LOOK => None,
        Some(stem) => Some(find_look(&stem)?),
        None => None,
    };
    // The crop, `X Y W H` fractions as the sidecar spells them, refused by the
    // same grammar before the decode.
    let crop = match option(rest, "--crop")? {
        Some(text) => Some(crop_fractions(
            library::Crop::parse(&text).map_err(|_| format!("--crop {text:?} is not X Y W H"))?,
        )),
        None => None,
    };
    // Refused before the decode, not only before the write.
    refuse_existing(out)?;
    let threads = threads();
    let started = Instant::now();
    let contrast = Look::adjust(contrast, tone);
    let params = Params {
        exposure,
        contrast: contrast.as_ref(),
        threads,
        look: look.as_ref(),
        look_intensity: intensity_share(look_intensity),
        clarity: clarity as f32 / 100.0,
        clarity_base: None,
        lighting: lighting as f32 / 100.0,
        lighting_base: None,
    };
    let (image, info) = develop_raw(path, crop, long_edge, &params)?;
    write_atomically(out, &image)?;
    writeln!(
        io::stdout().lock(),
        "developed {}x{} -> {}x{} into {} ({} corrupt samples; decode {} ms, total {} ms)",
        info.raw_width,
        info.raw_height,
        image.width,
        image.height,
        out.display(),
        info.corrupt,
        info.decode_ms,
        started.elapsed().as_millis()
    )
    .map_err(|e| e.to_string())
}

/// What `decode_raw` reports beside the level-0 frame: the raw sub-image's
/// size, the corrupt-sample count the decoder tolerated, and the decode
/// time (which the read and parse before it are folded into, as the verb
/// has always reported it).
#[derive(Clone, Copy, Debug)]
pub(crate) struct DevelopInfo {
    raw_width: usize,
    raw_height: usize,
    corrupt: usize,
    decode_ms: u128,
}

impl DevelopInfo {
    /// The facts of a frame the caller already held: no decode ran.
    fn cached(frame: &RawFrame) -> DevelopInfo {
        DevelopInfo {
            raw_width: frame.decoded.width,
            raw_height: frame.decoded.height,
            corrupt: frame.decoded.corrupt,
            decode_ms: 0,
        }
    }
}

/// The per-photo development metadata the levels above 0 are made with: the
/// orientation level 2 turns by, and the white balance and camera colour
/// level 3 applies. Small and `Copy`, so the window holds it beside the
/// cached levels without keeping the whole raw frame alive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Meta {
    orientation: u16,
    wb: [f32; 3],
    color: CameraColor,
}

/// Level 0: a decoded CFA frame and everything the pipeline needs to make
/// the levels above it without reading the file again. The window caches it
/// under `develop::RAW_CACHE_BYTES` so returning to a photo reruns level 1
/// rather than the codec.
pub(crate) struct RawFrame {
    decoded: nef::Decoded,
    cfa: nef::Cfa,
    crop: nef::Crop,
    black: u16,
    white: u16,
    meta: Meta,
    /// The camera, lens and exposure an export carries (`exif`).
    facts: nef::Facts,
}

impl RawFrame {
    /// The development metadata, `Copy`, for the levels above 0.
    pub(crate) fn meta(&self) -> Meta {
        self.meta
    }

    /// The frame as the demosaics read it.
    fn source(&self) -> develop::Source<'_> {
        develop::Source {
            decoded: &self.decoded,
            cfa: self.cfa,
            crop: self.crop,
            black: self.black,
            white: self.white,
        }
    }

    /// What the frame costs the raw cache, the CFA samples dominating: two
    /// bytes a sample, so the cache's byte budget bounds how many frames it
    /// holds.
    pub(crate) fn bytes(&self) -> usize {
        self.decoded.samples.len().saturating_mul(2)
    }

    /// A minimal frame of `samples` CFA samples, for the window's raw-cache
    /// tests: only `bytes` (the sample count) is load-bearing there.
    #[cfg(test)]
    pub(crate) fn synth(samples: usize) -> RawFrame {
        RawFrame {
            decoded: nef::Decoded {
                width: 2,
                height: 2,
                samples: vec![0u16; samples],
                corrupt: 0,
            },
            cfa: nef::Cfa::RGGB,
            crop: nef::Crop {
                left: 0,
                top: 0,
                width: 2,
                height: 2,
            },
            black: 0,
            white: 1,
            facts: nef::Facts::default(),
            meta: Meta {
                orientation: 1,
                wb: [1.0, 1.0, 1.0],
                color: CameraColor {
                    rgb_cam: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                    daylight: [1.0, 1.0, 1.0],
                },
            },
        }
    }
}

/// Level 0: read, parse and decode `path` and gather its development
/// metadata, the codec's single sequential pass. No frame is developed
/// here; the caller runs the levels above it.
pub(crate) fn decode_raw(path: &Path) -> Result<(RawFrame, DevelopInfo), String> {
    let started = Instant::now();
    let data = read_file(path)?;
    let nef = nef::parse(&data).map_err(|e| format!("{}: {e}", path.display()))?;
    let camera = camera::find(&nef.make, &nef.model).ok_or_else(|| {
        format!(
            "{}: unsupported camera {:?} {:?}",
            path.display(),
            nef.make,
            nef.model
        )
    })?;
    let color = camera_color(&camera.xyz_to_cam).map_err(|e| e.to_string())?;
    let decoded = nef::decode(&nef, &data).map_err(|e| format!("{}: {e}", path.display()))?;
    let decode_ms = started.elapsed().as_millis();
    let black = nef.maker.black.unwrap_or(camera.black);
    let wb = match nef.maker.wb {
        Some((r, b)) => [r, 1.0, b],
        None => color.daylight,
    };
    let info = DevelopInfo {
        raw_width: nef.raw.width,
        raw_height: nef.raw.height,
        corrupt: decoded.corrupt,
        decode_ms,
    };
    let raw = RawFrame {
        decoded,
        cfa: nef.raw.cfa,
        crop: nef.crop(),
        black,
        white: camera.white,
        facts: nef.facts(),
        meta: Meta {
            orientation: nef.orientation,
            wb,
            color,
        },
    };
    Ok((raw, info))
}

/// Level 0 to level 1: the superpixel demosaic, one RGB pixel per CFA quad
/// of the crop, black-subtracted and scaled. Cheap beside the codec, so a
/// return to a cached photo reruns it rather than decoding.
pub(crate) fn raw_level1(raw: &RawFrame, threads: usize) -> Result<develop::Level1, String> {
    develop::superpixel(
        &raw.decoded,
        raw.cfa,
        raw.crop,
        raw.black,
        raw.white,
        threads,
    )
    .map_err(|e| e.to_string())
}

/// A user crop, ten-thousandths of the oriented image, to the `0..=1`
/// fractions the develop pipeline maps back to level 1.
pub(crate) fn crop_fractions(crop: library::Crop) -> [f32; 4] {
    let unit = library::CROP_UNIT as f32;
    [
        crop.x as f32 / unit,
        crop.y as f32 / unit,
        crop.width as f32 / unit,
        crop.height as f32 / unit,
    ]
}

/// Level 1 to level 2: the `crop`'s region (the whole frame when there is
/// none) resampled to the canvas that fits `long_edge` and oriented. Rerun on
/// a crop or resize; reused across exposure, contrast and look edits.
pub(crate) fn level1_level2(
    level1: &develop::Level1,
    meta: &Meta,
    crop: Option<[f32; 4]>,
    long_edge: usize,
    threads: usize,
) -> Result<develop::Level2, String> {
    develop::level2(level1, crop, long_edge, meta.orientation, threads).map_err(|e| e.to_string())
}

/// Level 1 to a zoomed level 2: the box's window of the crop at the zoom
/// (`develop::viewport`), from level 1 through `HALF_ZOOM` and from level
/// 0 past it, where level 1 has fewer pixels than the box shows; a zoom
/// past half needs the frame. Rerun on a zoom, pan, crop or resize, reused
/// across exposure, contrast and look edits as the fit level 2 is.
pub(crate) fn zoom_level2(
    level1: &develop::Level1,
    raw: Option<&RawFrame>,
    meta: &Meta,
    crop: Option<[f32; 4]>,
    zoom: develop::Zoom,
    threads: usize,
) -> Result<(develop::Level2, [f32; 4]), String> {
    let (view, frame) =
        develop::viewport_framed(level1.width, level1.height, crop, meta.orientation, zoom)
            .map_err(|e| e.to_string())?;
    if zoom.percent <= develop::HALF_ZOOM {
        return develop::zoom_level2(level1, view, meta.orientation, threads)
            .map(|level2| (level2, frame))
            .map_err(|e| e.to_string());
    }
    let raw = raw.ok_or_else(|| "a zoom past half needs the frame".to_string())?;
    develop::zoom_level2_full(&raw.source(), view, meta.orientation, threads)
        .map(|level2| (level2, frame))
        .map_err(|e| e.to_string())
}

/// A zoomed frame: the zoomed level 2 (`zoom_level2`) to the frame at
/// `params`, its clarity and lighting, when it has them, reading the whole
/// frame's maps (`develop::frame_base`, from level 1) at the window's
/// place, so a zoom shows what the fit does. What the window and
/// `--preview` both run for a zoomed box.
// The zoomed develop's inputs, as the window's preview key names them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn zoom_frame(
    level1: &develop::Level1,
    raw: Option<&RawFrame>,
    meta: &Meta,
    crop: Option<[f32; 4]>,
    zoom: develop::Zoom,
    box_w: usize,
    box_h: usize,
    params: &Params<'_>,
) -> Result<Rgb8, String> {
    let (level2, frame) = zoom_level2(level1, raw, meta, crop, zoom, params.threads)?;
    let maps = develop::frame_base(level1, crop, meta.orientation, meta.wb, &meta.color, params)
        .map_err(|e| e.to_string())?;
    let params = Params {
        clarity_base: maps
            .clarity
            .as_ref()
            .map(|map| develop::ClarityBase { map, frame }),
        lighting_base: maps
            .lighting
            .as_ref()
            .map(|map| develop::LightingBase { map, frame }),
        ..*params
    };
    level2_frame(&level2, meta, box_w, box_h, &params)
}

/// The oriented, cropped image's extent at full resolution for a level 1:
/// what the window reports to the model as the zoom's measure.
pub(crate) fn level1_extent(
    level1: &develop::Level1,
    meta: &Meta,
    crop: Option<[f32; 4]>,
) -> Option<(usize, usize)> {
    develop::extent(level1.width, level1.height, crop, meta.orientation)
}

/// Level 2 to the frame: the per-pixel pipeline at `params`, then the
/// shrink to the box for a shape taller than it, the thumbnail rule.
/// What an exposure, contrast or look edit reruns; level 2 is untouched.
pub(crate) fn level2_frame(
    level2: &develop::Level2,
    meta: &Meta,
    box_w: usize,
    box_h: usize,
    params: &Params<'_>,
) -> Result<Rgb8, String> {
    let image = develop::level3(level2, meta.wb, &meta.color, &Transfer::srgb(), params)
        .map_err(|e| e.to_string())?;
    develop::shrink(image, box_w, box_h, params.threads).map_err(|e| e.to_string())
}

/// The raw develop the `develop` verb shares with the window's preview: a
/// file's raw sub-image parsed, decoded, demosaiced and rendered to an sRGB
/// `Rgb8` fitting `long_edge`, `crop`'s region when one is given, at
/// `params`, by way of the levels above. No file is written here; the
/// caller decides. The verb runs it whole on one thread; the window runs
/// the levels apart and caches them, and `--preview` runs the whole
/// preview through `develop_preview` below.
fn develop_raw(
    path: &Path,
    crop: Option<[f32; 4]>,
    long_edge: usize,
    params: &Params<'_>,
) -> Result<(Rgb8, DevelopInfo), String> {
    let (raw, info) = decode_raw(path)?;
    let level1 = raw_level1(&raw, params.threads)?;
    let image = develop::render(
        &level1,
        crop,
        long_edge,
        raw.meta.orientation,
        raw.meta.wb,
        &raw.meta.color,
        &Transfer::srgb(),
        params,
    )
    .map_err(|e| e.to_string())?;
    Ok((image, info))
}

/// The developed preview the window blits into its box and `--preview`
/// reproduces: the file at `roll/name` developed to fit `box_w` by `box_h`
/// at the sidecar's `exposure` (hundredths of a stop), `contrast`
/// (hundredths), `tone` and `look` stem at its intensity (hundredths), or
/// `None` (a note on stderr) when it cannot be made, so the box keeps its
/// placeholder as a grid box does for a thumbnail that cannot be made. The
/// look stem is resolved here, off the turn loop's thread. Mirrors the
/// thumbnail rule: developed at the box's long edge, then shrunk to the box
/// for a shape taller than it. The `crop`, when the sidecar sets one, is the
/// region of the frame developed.
// The window's preview key: it names every input the develop turns on.
#[allow(clippy::too_many_arguments)]
fn develop_preview(
    roll: &Path,
    name: &str,
    box_w: usize,
    box_h: usize,
    exposure: i32,
    contrast: i32,
    tone: look::Tone,
    clarity: i32,
    lighting: i32,
    look: Option<(&str, i32)>,
    crop: Option<library::Crop>,
    zoom: Option<(u32, (u32, u32))>,
    threads: usize,
) -> Option<Rgb8> {
    let path = roll.join(name);
    let (look, intensity) = match look {
        Some((stem, intensity)) => match find_look(stem) {
            Ok(look) => (Some(look), intensity),
            Err(why) => {
                note(&why);
                return None;
            }
        },
        None => (None, library::DEFAULT_LOOK_INTENSITY),
    };
    let long_edge = box_w.max(box_h);
    let contrast = Look::adjust(contrast, tone);
    let params = Params {
        exposure: exposure as f32 / 100.0,
        contrast: contrast.as_ref(),
        threads,
        look: look.as_ref(),
        look_intensity: intensity_share(intensity),
        clarity: clarity as f32 / 100.0,
        clarity_base: None,
        lighting: lighting as f32 / 100.0,
        lighting_base: None,
    };
    let crop = crop.map(crop_fractions);
    let made = match zoom {
        // The zoomed box: the levels apart, as the window runs them, on
        // this thread.
        Some((percent, centre)) => decode_raw(&path)
            .and_then(|(raw, _)| {
                let level1 = raw_level1(&raw, threads)?;
                let zoom = develop::Zoom {
                    percent,
                    centre,
                    box_w,
                    box_h,
                };
                zoom_frame(
                    &level1,
                    Some(&raw),
                    &raw.meta,
                    crop,
                    zoom,
                    box_w,
                    box_h,
                    &params,
                )
            })
            .map_err(|e| format!("{}: {e}", path.display())),
        None => develop_raw(&path, crop, long_edge, &params).and_then(|(image, _)| {
            develop::shrink(image, box_w, box_h, threads)
                .map_err(|e| format!("{}: {e}", path.display()))
        }),
    };
    match made {
        Ok(image) => Some(image),
        Err(why) => {
            note(&why);
            None
        }
    }
}

// ----------------------------------------------------------------- export

/// One export as asked for: the original and its sidecar's exposure, contrast,
/// tonal regions, clarity, lighting, crop and look with its intensity as the file held them when the export was asked for, and the
/// settings it is written with, so the verb, the replay and the window's pool
/// job develop the same thing. The look is a stem here and resolved where the
/// export runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExportRequest {
    pub(crate) path: PathBuf,
    pub(crate) exposure: i32,
    pub(crate) contrast: i32,
    pub(crate) tone: look::Tone,
    /// Hundredths of clarity.
    pub(crate) clarity: i32,
    /// Hundredths of lighting.
    pub(crate) lighting: i32,
    pub(crate) crop: Option<library::Crop>,
    pub(crate) look: Option<String>,
    /// Hundredths of the look applied.
    pub(crate) look_intensity: i32,
    pub(crate) settings: Settings,
    /// One of the picks' batch, counted in the batch's note as it lands,
    /// rather than an export of its own.
    pub(crate) batch: bool,
}

/// An auto measure: the photo, the crop its sidecar held when auto was
/// asked for (the region measured) and its history then. The step is
/// written on the file as it is when the measure lands, and only while
/// that history is the file's: a step written after an edit made
/// meanwhile would shadow the edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AutoRequest {
    pub(crate) path: PathBuf,
    pub(crate) crop: Option<library::Crop>,
    pub(crate) steps: Vec<library::Step>,
    /// One of the picks' batch, counted in the batch's note as it lands,
    /// rather than a measure of its own.
    pub(crate) batch: bool,
    /// The spot metered, `x y` in `library::CROP_UNIT`s of the oriented,
    /// cropped frame (`auto::choose_spot`); `None` meters the whole frame
    /// (`auto::choose`).
    pub(crate) spot: Option<(u32, u32)>,
}

/// The auto measure `path` asks for, from its sidecar as the file holds
/// it now; a sidecar the reader refuses refuses it, as it would the
/// write.
pub(crate) fn auto_request(path: &Path) -> Result<AutoRequest, String> {
    original(path)?;
    let sidecar = read_sidecar(path)?;
    Ok(AutoRequest {
        path: path.to_path_buf(),
        crop: sidecar.crop(),
        steps: sidecar.steps().to_vec(),
        batch: false,
        spot: None,
    })
}

/// The auto measure a pick asks for as one of the picks' batch, or `None`
/// when its sidecar sets exposure or contrast already: a pick given either
/// by hand, or by auto before, is kept as it is.
pub(crate) fn auto_pick_request(path: &Path) -> Result<Option<AutoRequest>, String> {
    original(path)?;
    let sidecar = read_sidecar(path)?;
    if sidecar.exposure().is_some() || sidecar.contrast().is_some() {
        return Ok(None);
    }
    Ok(Some(AutoRequest {
        path: path.to_path_buf(),
        crop: sidecar.crop(),
        steps: sidecar.steps().to_vec(),
        batch: true,
        spot: None,
    }))
}

/// Writes `chosen` as an auto step on `request`'s file as it is now, read
/// again, unless its history moved since the request was read, and says
/// what came of it; the write of the verbs and of a measure whose roll the
/// window no longer holds, where the open roll's is `Session::write_auto`.
fn write_auto_file(request: &AutoRequest, chosen: Auto) -> Result<Landing, String> {
    let path = &request.path;
    let mut sidecar = read_sidecar(path)?;
    if !unmoved(sidecar.steps(), request) {
        return Ok(moved(&sidecar, chosen));
    }
    sidecar
        .auto(chosen.exposure, chosen.contrast)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    write_sidecar(path, &sidecar)?;
    Ok(Landing::Written)
}

/// Whether `request`'s measure may still be written on the history
/// `now`: the history it read, or, for a spot, one an auto step written
/// since moved alone (one added after it, or its last auto step taken
/// up), which the spot, asked for later, takes up in turn. So the last of
/// several spots pointed at before the first landed is the one kept, as
/// the pool measures in the order asked; auto's own measures, the picks'
/// included, keep a history moved by any step.
fn unmoved(now: &[Step], request: &AutoRequest) -> bool {
    let asked = request.steps.as_slice();
    let auto = |step: Option<&Step>| step.is_some_and(|step| step.on && step.key == StepKey::Auto);
    if now == asked {
        return true;
    }
    if request.spot.is_none() {
        return false;
    }
    match (now.split_last(), asked.split_last()) {
        (Some((last, before)), _) if before == asked => auto(Some(last)),
        (Some((last, before)), Some((was, kept))) if before == kept => {
            auto(Some(last)) && auto(Some(was))
        }
        _ => false,
    }
}

/// What came of a measure whose photo's history moved since it was asked
/// for, so nothing is written: its values there already (`a` twice before
/// the first landed), or superseded by the edit made meanwhile.
fn moved(sidecar: &Sidecar, chosen: Auto) -> Landing {
    if (sidecar.exposure(), sidecar.contrast()) == (Some(chosen.exposure), Some(chosen.contrast)) {
        Landing::Present
    } else {
        Landing::Superseded
    }
}

/// The verbs' reading of a file's auto write: a measure superseded by an
/// edit made while it was measured is an error.
fn auto_written(request: &AutoRequest, landing: Landing) -> Result<(), String> {
    if landing == Landing::Superseded {
        return Err(format!(
            "{}: the history changed while auto measured; nothing written",
            request.path.display()
        ));
    }
    Ok(())
}

/// Measures `request`: the photo developed at 0 EV with no contrast or
/// look over its crop, `auto::EDGE` on the long side, from `raw` when the
/// caller holds the frame, and the exposure and contrast `auto::choose`
/// gives it, or `auto::choose_spot` for a metered spot, with the frame it
/// decoded when the caller held none (for the window's raw cache).
pub(crate) fn auto_measure(
    request: &AutoRequest,
    raw: Option<&RawFrame>,
    threads: usize,
) -> Result<(Auto, Option<RawFrame>), String> {
    let decoded = match raw {
        Some(_) => None,
        None => Some(decode_raw(&request.path)?.0),
    };
    let Some(raw) = raw.or(decoded.as_ref()) else {
        return Err(format!("{}: no frame to measure", request.path.display()));
    };
    let level1 = raw_level1(raw, threads)?;
    let params = Params {
        exposure: 0.0,
        contrast: None,
        threads,
        look: None,
        look_intensity: 1.0,
        clarity: 0.0,
        clarity_base: None,
        lighting: 0.0,
        lighting_base: None,
    };
    let image = develop::render(
        &level1,
        request.crop.map(crop_fractions),
        auto::EDGE,
        raw.meta.orientation,
        raw.meta.wb,
        &raw.meta.color,
        &Transfer::srgb(),
        &params,
    )
    .map_err(|e| format!("{}: {e}", request.path.display()))?;
    let chosen = match request.spot {
        Some((x, y)) => auto::choose_spot(&image, x, y, library::CROP_UNIT),
        None => auto::choose(&image),
    }
    .ok_or_else(|| format!("{}: nothing to measure", request.path.display()))?;
    Ok((chosen, decoded))
}

/// The picks' export or auto as it goes, for the status row's note: the
/// roll it is of, how many were asked for, how many have landed (the
/// refused and, for auto, the kept counted at once) and how many of those
/// failed or were kept. A batch of another roll is another batch: one
/// still landing when a roll opens is counted on stderr, not into the
/// next.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Batch {
    pub(crate) roll: PathBuf,
    pub(crate) kind: BatchKind,
    pub(crate) total: usize,
    pub(crate) done: usize,
    pub(crate) failed: usize,
    /// Picks auto kept as they were: edited already, or while measured.
    pub(crate) kept: usize,
}

/// What a batch does to each pick.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum BatchKind {
    #[default]
    Export,
    Auto,
}

impl Batch {
    /// The status row's note for the batch: which pick is being written or
    /// measured, or once all have landed how many were exported or given
    /// auto, how many were kept and how many failed.
    pub(crate) fn note(&self) -> String {
        let (going, gone) = match self.kind {
            BatchKind::Export => ("exporting pick", "exported"),
            BatchKind::Auto => ("measuring pick", "auto on"),
        };
        if self.done < self.total {
            return format!("{going} {} of {}", self.done + 1, self.total);
        }
        let mut note = format!(
            "{gone} {} of {} picks",
            self.total
                .saturating_sub(self.failed)
                .saturating_sub(self.kept),
            self.total
        );
        if self.kept > 0 {
            note.push_str(&format!(", {} kept", self.kept));
        }
        if self.failed > 0 {
            note.push_str(&format!(", {} failed", self.failed));
        }
        note
    }

    /// Counts a pick's landing: written as given auto, there already or
    /// superseded as kept, and the rest as failed.
    fn count(&mut self, landing: Landing) {
        match landing {
            Landing::Written => {}
            Landing::Present | Landing::Superseded => self.kept += 1,
            Landing::Refused | Landing::Failed | Landing::Dropped => self.failed += 1,
        }
    }

    /// Whether every pick asked for has landed.
    pub(crate) fn finished(&self) -> bool {
        self.done >= self.total
    }
}

/// What an export made: the file's path, the frame it decoded (for the
/// window's raw cache, absent when the caller supplied one), and the
/// decode's facts.
pub(crate) struct Exported {
    pub(crate) out: PathBuf,
    pub(crate) raw: Option<RawFrame>,
    pub(crate) info: DevelopInfo,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

/// The export `path` asks for, from its sidecar as the file holds it now,
/// written with `settings`, a sidecar without a look taking `default`
/// (the caller's, so the window exports what it shows). A sidecar the
/// reader refuses refuses the export: developing with camera defaults
/// would silently drop the edits the file holds.
pub(crate) fn export_request(
    path: &Path,
    settings: Settings,
    default: Option<&str>,
) -> Result<ExportRequest, String> {
    original(path)?;
    let sidecar = read_sidecar(path)?;
    Ok(ExportRequest {
        path: path.to_path_buf(),
        exposure: sidecar.exposure().unwrap_or(0),
        contrast: sidecar.contrast().unwrap_or(0),
        tone: sidecar.tone(),
        clarity: sidecar.clarity().unwrap_or(0),
        lighting: sidecar.lighting().unwrap_or(0),
        crop: sidecar.crop(),
        look: library::effective_look(sidecar.look(), default).map(str::to_string),
        look_intensity: sidecar.look_intensity(),
        settings,
        batch: false,
    })
}

/// The export settings `--format jpeg|avif`, `--quality N` and
/// `--long-edge N|full` spell, each at its default when absent.
fn export_settings(rest: &[OsString]) -> Result<Settings, String> {
    Settings::export_options(|| rest.iter().map(|arg| arg.as_bytes())).map_err(|e| e.to_string())
}

/// The export's encoder by the settings' format: fed the output rows in
/// bands, drained of what it has coded (the JPEG as it goes, the AVIF
/// nothing until the end, since its container names the stream's
/// length), and closed for the tail.
enum Output {
    Jpeg(Box<td_jpeg::Encoder>, jpeg::Bands),
    Avif(Box<av1::Encoder>),
}

impl Output {
    /// The encoder for `settings`' format; a JPEG carries `exif` as its
    /// APP1 from here, an AVIF takes it at `finish`.
    fn open(
        settings: Settings,
        width: usize,
        height: usize,
        threads: usize,
        exif: &[u8],
    ) -> Result<Output, String> {
        Ok(match settings.format {
            Format::Jpeg => Output::Jpeg(
                Box::new(
                    td_jpeg::Encoder::with_exif(width, height, settings.quality, exif)
                        .map_err(|e| e.to_string())?,
                ),
                jpeg::Bands(threads),
            ),
            Format::Avif => Output::Avif(Box::new(
                av1::Encoder::new(
                    &IMAGE_RESERVATIONS,
                    width,
                    height,
                    settings.quality,
                    threads,
                )
                .map_err(|e| e.to_string())?,
            )),
        })
    }

    fn encode_rows(&mut self, rows: &[u8]) -> Result<(), String> {
        match self {
            Output::Jpeg(encoder, bands) => {
                encoder.encode_rows(rows, bands).map_err(|e| e.to_string())
            }
            Output::Avif(encoder) => encoder
                .encode_rows(&IMAGE_RESERVATIONS, rows)
                .map_err(|e| e.to_string()),
        }
    }

    fn take(&mut self) -> Vec<u8> {
        match self {
            Output::Jpeg(encoder, _) => encoder.take(),
            Output::Avif(_) => Vec::new(),
        }
    }

    /// The stream's last bytes; an AVIF carries `exif` as its Exif item.
    fn finish(self, exif: &[u8]) -> Result<Vec<u8>, String> {
        match self {
            Output::Jpeg(encoder, bands) => encoder.finish(&bands).map_err(|e| e.to_string()),
            Output::Avif(encoder) => {
                let geometry = encoder.geometry().clone();
                let obus = encoder
                    .finish(&IMAGE_RESERVATIONS)
                    .map_err(|e| e.to_string())?;
                Ok(avif::file(&geometry, &obus, Some(exif)))
            }
        }
    }
}

/// Runs one export: the look resolved (a stem no look answers to refuses
/// it before anything is decoded or written), the raw decoded unless
/// `raw` supplies the frame, the frame developed a band of rows at a time
/// (`develop::export_band`) straight into the encoder -- through
/// `image::Shrink` when the settings' long edge is under the frame's,
/// each source band giving back the output rows it completes -- so no
/// whole-frame RGB buffer is held, and the stream written through a fresh
/// `exported/STEM.EXT.tmp` (`jpg` or `avif`, the settings' format),
/// synced, then linked to the first free name -- `STEM.EXT`, or
/// `STEM-2.EXT` on from 2 when that is taken -- so a name that appears
/// meanwhile is skipped rather than replaced. The folder is made once
/// there is something to put in it; anything else at its name, a link
/// included, is refused.
pub(crate) fn export_file(
    request: &ExportRequest,
    raw: Option<&RawFrame>,
    threads: usize,
) -> Result<Exported, String> {
    let path = request.path.as_path();
    let look = match &request.look {
        Some(stem) => Some(find_look(stem)?),
        None => None,
    };
    let stops = request.exposure as f32 / 100.0;
    let contrast = Look::adjust(request.contrast, request.tone);
    let crop = request.crop.map(crop_fractions);
    let stem = path
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{}: no stem to name the export by", path.display()))?
        .to_owned();
    let roll = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let decoded = match raw {
        Some(_) => None,
        None => Some(decode_raw(path)?),
    };
    let (frame, info) = match (&decoded, raw) {
        (Some((frame, info)), _) => (frame, *info),
        (None, Some(frame)) => (frame, DevelopInfo::cached(frame)),
        (None, None) => return Err(format!("{}: no frame to export", path.display())),
    };
    let source = frame.source();
    let meta = frame.meta();
    let geometry = develop::export_geometry(&source, crop, meta.orientation)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let (out_w, out_h) = request
        .settings
        .output_size(geometry.width, geometry.height);
    let mut shrink = if (out_w, out_h) != (geometry.width, geometry.height) {
        Some(
            image::Shrink::new(geometry.width, geometry.height, out_w, out_h)
                .ok_or("the export cannot be shrunk to that size")?,
        )
    } else {
        None
    };
    let transfer = Transfer::srgb();
    let params = Params {
        exposure: stops,
        contrast: contrast.as_ref(),
        threads,
        look: look.as_ref(),
        look_intensity: intensity_share(request.look_intensity),
        clarity: request.clarity as f32 / 100.0,
        clarity_base: None,
        lighting: request.lighting as f32 / 100.0,
        lighting_base: None,
    };
    // Each band reads the whole frame's clarity and lighting maps at its
    // rows (`develop::export_band`); the maps are made from level 1 first.
    let maps = if request.clarity != 0 || request.lighting != 0 {
        let level1 = raw_level1(frame, threads)?;
        develop::frame_base(
            &level1,
            crop,
            meta.orientation,
            meta.wb,
            &meta.color,
            &params,
        )
        .map_err(|e| format!("{}: {e}", path.display()))?
    } else {
        develop::FrameMaps::default()
    };
    let whole = [0.0, 0.0, 1.0, 1.0];
    let params = Params {
        clarity_base: maps
            .clarity
            .as_ref()
            .map(|map| develop::ClarityBase { map, frame: whole }),
        lighting_base: maps
            .lighting
            .as_ref()
            .map(|map| develop::LightingBase { map, frame: whole }),
        ..params
    };
    // The folder is made once there is something to put in it, so a raw
    // that cannot be developed or shrunk leaves the roll as it was.
    let dir = own_folder(&roll, library::EXPORTED)?;
    let ext = request.settings.format.extension();
    let temporary = dir.join(format!("{stem}.{ext}.tmp"));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|e| format!("{}: {e}", temporary.display()))?;
    // Both formats carry the raw's camera, lens and exposure.
    let exif = exif::tiff(&frame.facts, out_w, out_h);
    let mut write = |file: fs::File| -> Result<(), String> {
        let mut writer = BufWriter::new(file);
        let mut encoder = Output::open(request.settings, out_w, out_h, threads, &exif)?;
        for (first, rows) in geometry.bands() {
            let band = develop::export_band(
                &source,
                &geometry,
                first,
                rows,
                meta.wb,
                &meta.color,
                &transfer,
                &params,
            )
            .map_err(|e| e.to_string())?;
            let rows = match shrink.as_mut() {
                Some(shrink) => match shrink.push(&band) {
                    Some(Ok(rows)) => rows,
                    Some(Err(())) => return Err("the shrink refused a band".to_string()),
                    None => continue,
                },
                None => band,
            };
            encoder.encode_rows(&rows.data)?;
            writer
                .write_all(&encoder.take())
                .map_err(|e| e.to_string())?;
        }
        if shrink.as_ref().is_some_and(|shrink| shrink.done() != out_h) {
            return Err("the shrink gave back too few rows".to_string());
        }
        let tail = encoder.finish(&exif)?;
        writer.write_all(&tail).map_err(|e| e.to_string())?;
        writer
            .into_inner()
            .map_err(|e| e.into_error().to_string())?
            .sync_all()
            .map_err(|e| e.to_string())
    };
    // The temporary is ours to remove on any failure: created exclusively
    // above, so nothing that was there before is touched.
    if let Err(why) = write(file) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("{}: {why}", temporary.display()));
    }
    let out = publish_named(&temporary, &dir, &stem, ext)?;
    Ok(Exported {
        out,
        raw: decoded.map(|(frame, _)| frame),
        info,
        width: out_w,
        height: out_h,
    })
}

/// `td-photo export FILE`: the original developed at full resolution
/// through its sidecar and written as the settings' format into
/// `exported/` beside it
/// (`export_request` and `export_file`, which the window's pool runs too).
fn export(path: &Path, rest: &[OsString]) -> Result<(), String> {
    check_flags(rest, &["--format", "--quality", "--long-edge"], &[])?;
    let request = export_request(path, export_settings(rest)?, read_default_look().as_deref())?;
    let started = Instant::now();
    let exported = export_file(&request, None, threads())?;
    writeln!(
        io::stdout().lock(),
        "exported {}x{} -> {}x{} into {} ({} corrupt samples; decode {} ms, total {} ms)",
        exported.info.raw_width,
        exported.info.raw_height,
        exported.width,
        exported.height,
        exported.out.display(),
        exported.info.corrupt,
        exported.info.decode_ms,
        started.elapsed().as_millis()
    )
    .map_err(|e| e.to_string())
}

/// The roll's picks, as their sidecars flag them now, in the roll's order:
/// what `export-picks` and the window's Export view export.
fn read_picks(roll: &Path) -> Result<Vec<String>, String> {
    Ok(read_roll(roll)?
        .into_iter()
        .filter(|name| match load_sidecar(&roll.join(name)) {
            Loaded::Sidecar(sidecar) => sidecar.flag() == Some(Flag::Pick),
            Loaded::None | Loaded::Refused(_) => false,
        })
        .collect())
}

/// `td-photo export-picks ROLL`: every pick exported as `export` does, in
/// order, each reported on its own line, and the run failing after the
/// rest when any did: one that fails keeps the others coming, since each
/// is its own file.
fn export_picks(roll: &Path, rest: &[OsString]) -> Result<(), String> {
    check_flags(rest, &["--format", "--quality", "--long-edge"], &[])?;
    let settings = export_settings(rest)?;
    let picks = read_picks(roll)?;
    let default = read_default_look();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut failed = 0usize;
    for name in &picks {
        let line = match export_request(&roll.join(name), settings, default.as_deref())
            .and_then(|request| export_file(&request, None, threads()))
        {
            Ok(exported) => format!("exported {name} -> {}", exported.out.display()),
            Err(why) => {
                failed += 1;
                format!("failed {name}: {why}")
            }
        };
        writeln!(out, "{line}").map_err(|e| e.to_string())?;
    }
    writeln!(
        out,
        "{} of {} picks exported",
        picks.len().saturating_sub(failed),
        picks.len()
    )
    .map_err(|e| e.to_string())?;
    if failed > 0 {
        return Err(format!("{failed} of {} picks failed", picks.len()));
    }
    Ok(())
}

/// `td-photo auto-picks ROLL`: every pick that sets neither exposure nor
/// contrast given auto as `edit FILE auto` gives it, in order, each
/// reported on its own line, and the run failing after the rest when any
/// did.
fn auto_picks(roll: &Path, rest: &[OsString]) -> Result<(), String> {
    check_flags(rest, &[], &[])?;
    let picks = read_picks(roll)?;
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let (mut failed, mut kept) = (0usize, 0usize);
    for name in &picks {
        let measured = auto_pick_request(&roll.join(name)).and_then(|request| match request {
            None => Ok(None),
            Some(request) => {
                let (chosen, _) = auto_measure(&request, None, threads())?;
                let landing = write_auto_file(&request, chosen)?;
                auto_written(&request, landing).map(|()| Some(chosen))
            }
        });
        let line = match measured {
            Ok(Some(chosen)) => format!(
                "auto {name}: {}",
                library::auto_text(chosen.exposure, chosen.contrast)
            ),
            Ok(None) => {
                kept += 1;
                format!("kept {name}: exposure or contrast set")
            }
            Err(why) => {
                failed += 1;
                format!("failed {name}: {why}")
            }
        };
        writeln!(out, "{line}").map_err(|e| e.to_string())?;
    }
    let batch = Batch {
        roll: roll.to_path_buf(),
        kind: BatchKind::Auto,
        total: picks.len(),
        done: picks.len(),
        failed,
        kept,
    };
    writeln!(out, "{}", batch.note()).map_err(|e| e.to_string())?;
    if failed > 0 {
        return Err(format!("{failed} of {} picks failed", picks.len()));
    }
    Ok(())
}

/// The never-overwrite rule, checked by name: anything at `out` (a file, a
/// link, a directory, the input itself) is a refusal.
fn refuse_existing(out: &Path) -> Result<(), String> {
    if fs::symlink_metadata(out).is_ok() {
        return Err(format!(
            "{}: already exists; td-photo never overwrites, choose another name",
            out.display()
        ));
    }
    Ok(())
}

/// The roll's own folder `name` (`exported/`, `rejected/`), made when
/// absent and checked by name, not through a link: a link there would
/// carry the roll's files elsewhere. The roll itself under that name (a
/// bind mount) is refused too, since a move into it would drop a name
/// for nothing.
fn own_folder(roll: &Path, name: &str) -> Result<PathBuf, String> {
    let dir = roll.join(name);
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() && same_file(roll, &dir) => {
            Err(format!("{}: is the roll itself", dir.display()))
        }
        Ok(meta) if meta.is_dir() => Ok(dir),
        Ok(_) => Err(format!("{}: not a directory", dir.display())),
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

/// Publishes `temporary` in `dir` as `STEM.EXT`, or `STEM-2.EXT` and so on,
/// the first name free. Each taken name costs one refused link. On a
/// failure `temporary`, the caller's own, is removed.
fn publish_named(temporary: &Path, dir: &Path, stem: &str, ext: &str) -> Result<PathBuf, String> {
    let mut n = 1u64;
    loop {
        let out = dir.join(match n {
            1 => format!("{stem}.{ext}"),
            n => format!("{stem}-{n}.{ext}"),
        });
        match publish(temporary, &out) {
            Ok(()) => return Ok(out),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n = n.saturating_add(1),
            Err(e) => {
                let _ = fs::remove_file(temporary);
                return Err(format!("{}: {e}", out.display()));
            }
        }
    }
}

/// Gives the finished temporary the name `out` without replacing anything
/// that appeared there meanwhile: a hard link fails on an existing name
/// where a rename would replace it. A file system without links (FAT, some
/// network mounts) falls back to a second check and a rename, which keeps
/// the window the link closes.
fn publish(temporary: &Path, out: &Path) -> io::Result<()> {
    match fs::hard_link(temporary, out) {
        Ok(()) => {
            // Published once the link lands: a failed unlink of our own
            // temporary leaves a stray `OUT.tmp`, not a failed write.
            let _ = fs::remove_file(temporary);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "already exists; td-photo never overwrites",
        )),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
            ) =>
        {
            if fs::symlink_metadata(out).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "already exists; td-photo never overwrites",
                ));
            }
            fs::rename(temporary, out)
        }
        Err(e) => Err(e),
    }
}

/// Writes through a fresh `OUT.tmp` and publishes it as `out`. Nothing that
/// already exists at `out` is replaced, and the temporary is created
/// exclusively so a link planted there is not followed; both are checked
/// before a byte is written, and the publication itself cannot replace.
fn write_atomically(out: &Path, image: &Rgb8) -> Result<(), String> {
    let mut temporary = out.as_os_str().to_owned();
    temporary.push(".tmp");
    write_via(&PathBuf::from(temporary), out, image)
}

/// `write_atomically` through a temporary of the caller's naming.
fn write_via(temporary: &Path, out: &Path, image: &Rgb8) -> Result<(), String> {
    refuse_existing(out)?;
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)
        .map_err(|e| format!("{}: {e}", temporary.display()))?;
    let write = |file: fs::File| -> io::Result<()> {
        let mut writer = BufWriter::new(file);
        write_ppm(image, &mut writer)?;
        writer
            .into_inner()
            .map_err(|e| e.into_error())?
            .sync_all()?;
        publish(temporary, out)
    };
    write(file).map_err(|e| {
        // Ours to remove: created exclusively above, so nothing that was
        // there before is touched.
        let _ = fs::remove_file(temporary);
        format!("{}: {e}", out.display())
    })
}

// ------------------------------------------------------------- thumbnails

const DEFAULT_THUMB_EDGE: usize = 400;
/// The most bytes a cached thumbnail may be when read back.
const MAX_THUMB_FILE_BYTES: u64 = 64 << 20;

/// The preview the thumbnail rule picks: the smallest whose long edge
/// covers `long_edge`, else the largest; previews that are not baseline
/// JPEG are skipped.
fn choose_preview<'a>(
    nef: &Nef,
    data: &'a [u8],
    long_edge: usize,
) -> Option<(usize, &'a [u8], td_jpeg::Header)> {
    let mut best: Option<(usize, &'a [u8], td_jpeg::Header)> = None;
    for (index, p) in nef.previews.iter().enumerate() {
        let Some(bytes) = data.get(p.offset..p.offset.saturating_add(p.len)) else {
            continue;
        };
        let Ok(header) = td_jpeg::header(&IMAGE_RESERVATIONS, bytes) else {
            continue;
        };
        let long = header.width.max(header.height);
        let better = match &best {
            None => true,
            Some((_, _, b)) => {
                let best_long = b.width.max(b.height);
                if best_long >= long_edge {
                    long >= long_edge && long < best_long
                } else {
                    long > best_long
                }
            }
        };
        if better {
            best = Some((index, bytes, header));
        }
    }
    best
}

fn thumb_file(path: &Path, out: &Path, rest: &[OsString]) -> Result<(), String> {
    check_flags(rest, &["--long-edge"], &["--cache"])?;
    let long_edge = match option(rest, "--long-edge")? {
        Some(text) => text
            .parse::<usize>()
            .ok()
            .filter(|n| (16..=nef::MAX_AXIS).contains(n))
            .ok_or_else(|| format!("--long-edge {text:?} is not 16..=16384"))?,
        None => DEFAULT_THUMB_EDGE,
    };
    let cached = rest.iter().any(|a| a == "--cache");
    refuse_existing(out)?;
    let started = Instant::now();
    let made = make_thumbnail(path, long_edge, cached, threads())?;
    write_atomically(out, &made.image)?;
    let mut stdout = io::stdout().lock();
    match made.source {
        Source::Cached => writeln!(
            stdout,
            "thumbnail {}x{} into {} (cached; {} ms)",
            made.image.width,
            made.image.height,
            out.display(),
            started.elapsed().as_millis()
        ),
        Source::Preview {
            index,
            width,
            height,
        } => writeln!(
            stdout,
            "thumbnail {}x{} from preview {index} ({width}x{height}) into {} ({} ms)",
            made.image.width,
            made.image.height,
            out.display(),
            started.elapsed().as_millis()
        ),
    }
    .map_err(|e| e.to_string())
}

/// Where a thumbnail came from, for the verb's report.
enum Source {
    Cached,
    Preview {
        index: usize,
        width: usize,
        height: usize,
    },
}

struct Made {
    image: Rgb8,
    source: Source,
}

/// The thumbnail rule, with the cache when `cached`: the smallest embedded
/// preview covering `long_edge`, decoded at the coarsest scale that still
/// covers it, resampled to exactly `long_edge` and turned the way the
/// camera was held. The cache is an optimisation: whatever it cannot do is
/// a note on stderr and the thumbnail is made from the original regardless,
/// and an entry is stored only if the bytes read are the file the key
/// describes. The verb and the window share this one path, so the cache
/// holds one thing under one key.
fn make_thumbnail(
    path: &Path,
    long_edge: usize,
    cached: bool,
    threads: usize,
) -> Result<Made, String> {
    let mut cache = if cached {
        let before = stamp_of(path)?;
        Some((cache_key(&before, long_edge), before))
    } else {
        None
    };
    if let Some((key, _)) = &cache {
        match cache_lookup(key) {
            Ok(Some(image)) => {
                return Ok(Made {
                    image,
                    source: Source::Cached,
                })
            }
            Ok(None) => {}
            Err(note) => {
                cache_note(&note);
                cache = None;
            }
        }
    }
    let (data, after) = read_file_stamped(path)?;
    let nef = nef::parse(&data).map_err(|e| format!("{}: {e}", path.display()))?;
    let (index, bytes, header) = choose_preview(&nef, &data, long_edge)
        .ok_or_else(|| format!("{}: no baseline JPEG preview", path.display()))?;
    let image = jpeg::thumbnail(bytes, long_edge, threads)
        .map_err(|e| format!("{}: preview {index}: {e}", path.display()))?;
    let image = develop::orient(image, nef.orientation);
    // Stored only if the bytes are the file the key describes: an
    // original replaced between the stamp and the read keys itself anew.
    if let Some((key, before)) = &cache {
        if Some(before) == after.as_ref() {
            if let Err(note) = cache_store(key, &image) {
                cache_note(&note);
            }
        }
    }
    Ok(Made {
        image,
        source: Source::Preview {
            index,
            width: header.width,
            height: header.height,
        },
    })
}

// ------------------------------------------------------------------ cache

/// `$XDG_CACHE_HOME/td-photo`, or `$HOME/.cache/td-photo`.
fn cache_dir() -> Result<PathBuf, String> {
    let base = Base::Cache;
    Ok(xdg::from_env(base)
        .ok_or_else(|| base.missing())?
        .join("td-photo"))
}

/// Whether `path`, one of the cache's own directories, is present as a
/// real directory. `cache clear` unlinks inside these, so a symlink in
/// their place (which could lead into the library) is refused rather than
/// followed; the base directory above them is the user's and may be
/// anything.
fn own_dir(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(format!(
            "{}: not a directory of the cache's own (a symlink or a file)",
            path.display()
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The thumbnails directory when it exists as the cache's own.
fn thumbs_dir() -> Result<Option<PathBuf>, String> {
    let base = cache_dir()?;
    if !own_dir(&base)? {
        return Ok(None);
    }
    let thumbs = base.join("thumbs");
    if !own_dir(&thumbs)? {
        return Ok(None);
    }
    Ok(Some(thumbs))
}

fn cache_note(note: &str) {
    // A failed write to stderr has nowhere to be reported.
    let _ = writeln!(
        io::stderr().lock(),
        "td-photo: cache: {note}; the thumbnail is written without it"
    );
}

/// A cached thumbnail's key: FNV-1a-64 of the original's resolved path,
/// byte length and modification time, then the long edge, so an original
/// that was edited or replaced, as far as those tell, never answers from
/// a stale thumbnail.
struct CacheKey {
    digest: u64,
    long_edge: usize,
}

impl std::fmt::Display for CacheKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}-{}", self.digest, self.long_edge)
    }
}

fn cache_key(stamp: &Stamp, long_edge: usize) -> CacheKey {
    let mut digest = driven::Fnv1a64::default();
    digest.update(stamp.resolved.as_os_str().as_encoded_bytes());
    digest.update(&[0]);
    digest.update(&stamp.len.to_le_bytes());
    digest.update(&stamp.secs.to_le_bytes());
    digest.update(&stamp.nanos.to_le_bytes());
    CacheKey {
        digest: digest.finish(),
        long_edge,
    }
}

/// Whether a file name is one this crate's cache writes: an entry
/// `KEY-N.ppm`, or the temporary `KEY-N.ppm.PID.tmp` a fill goes through.
fn is_cache_name(name: &str) -> bool {
    let stem = match name.strip_suffix(".ppm") {
        Some(stem) => stem,
        None => {
            let Some(rest) = name.strip_suffix(".tmp") else {
                return false;
            };
            let Some((stem, pid)) = rest.rsplit_once('.') else {
                return false;
            };
            if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            let Some(stem) = stem.strip_suffix(".ppm") else {
                return false;
            };
            stem
        }
    };
    let Some((hash, edge)) = stem.split_once('-') else {
        return false;
    };
    hash.len() == 16
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && !edge.is_empty()
        && edge.bytes().all(|b| b.is_ascii_digit())
}

/// The cached thumbnail under `key`, or `None` for a miss. Only a regular
/// file of the exact shape `write_ppm` produces, under the ceiling and no
/// larger than the asked edge, is a hit; anything else in the entry's
/// place is a miss, and an entry of the right kind with the wrong content
/// is unlinked so the miss refills it.
fn cache_lookup(key: &CacheKey) -> Result<Option<Rgb8>, String> {
    let Some(dir) = thumbs_dir()? else {
        return Ok(None);
    };
    let path = dir.join(format!("{key}.ppm"));
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {}
        // A symlink, a directory or a device in the entry's place is not
        // ours: neither followed, opened nor removed.
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let mut bytes = Vec::new();
    let read = fs::File::open(&path).and_then(|file| {
        (&file)
            .take(MAX_THUMB_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
    });
    if read.is_err() || bytes.len() as u64 > MAX_THUMB_FILE_BYTES {
        return Ok(None);
    }
    // The one fact the key promises that the bytes can contradict is the
    // long edge, so an entry past it is malformed too.
    let image = read_ppm(&bytes).filter(|image| image.width.max(image.height) <= key.long_edge);
    if image.is_none() {
        // Ours by name and kind; a failed unlink leaves a miss, as before.
        let _ = fs::remove_file(&path);
    }
    Ok(image)
}

/// Fills the entry under `key` unless one is present. The temporary is
/// named for this process so two fillers never contend for a name, and a
/// temporary a killed process left behind blocks nothing (`cache clear`
/// removes it).
fn cache_store(key: &CacheKey, image: &Rgb8) -> Result<(), String> {
    let base = cache_dir()?;
    own_dir(&base)?;
    let dir = base.join("thumbs");
    own_dir(&dir)?;
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(format!("{key}.ppm"));
    // Present already (another process got there first): the key says it
    // is the same thumbnail.
    if fs::symlink_metadata(&path).is_ok() {
        return Ok(());
    }
    let temporary = dir.join(format!("{key}.ppm.{}.tmp", std::process::id()));
    match write_via(&temporary, &path, image) {
        Ok(()) => Ok(()),
        // Lost the race to publish it: fine for the same reason.
        Err(_) if fs::symlink_metadata(&path).is_ok() => Ok(()),
        Err(e) => Err(e),
    }
}

/// Prints the cache directory as the bytes it is, for a script to use.
fn cache_path() -> Result<(), String> {
    let dir = cache_dir()?;
    let mut out = io::stdout().lock();
    out.write_all(dir.as_os_str().as_encoded_bytes())
        .and_then(|()| out.write_all(b"\n"))
        .map_err(|e| e.to_string())
}

/// Removes the thumbnails, and only files named the way this crate names
/// them, so a stray file in the directory is left alone.
fn cache_clear() -> Result<(), String> {
    let Some(dir) = thumbs_dir()? else {
        return writeln!(
            io::stdout().lock(),
            "removed 0 thumbnails from {}",
            cache_dir()?.join("thumbs").display()
        )
        .map_err(|e| e.to_string());
    };
    let entries = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut removed = 0usize;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_cache_name(name) {
            continue;
        }
        let path = entry.path();
        let is_file = fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
        if !is_file {
            continue;
        }
        fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        removed += 1;
    }
    writeln!(
        io::stdout().lock(),
        "removed {removed} thumbnails from {}",
        dir.display()
    )
    .map_err(|e| e.to_string())
}

// ------------------------------------------------------------------ looks

/// `$XDG_CONFIG_HOME/td-photo`, or `$HOME/.config/td-photo`: the user's
/// looks and export settings.
fn config_dir() -> Result<PathBuf, String> {
    let base = Base::Config;
    Ok(xdg::from_env(base)
        .ok_or_else(|| base.missing())?
        .join("td-photo"))
}

/// `$XDG_CONFIG_HOME/td-photo/looks`, or `$HOME/.config/td-photo/looks`.
fn looks_dir() -> Result<PathBuf, String> {
    Ok(config_dir()?.join("looks"))
}

// -------------------------------------------------------------- settings

/// The user's export settings as the file holds them: the defaults when
/// there is no file or no user directory, and the defaults with the
/// reason on stderr when the file is there and refused (the next change
/// written replaces it). Anything but a regular file at its name (a
/// fifo, a folder, a link) is refused by name before the open, so a
/// session cannot block on it; the window between the check and the
/// open is the one the look reader has.
fn read_settings() -> Settings {
    let path = match config_dir() {
        Ok(dir) => dir.join(settings::FILE),
        Err(_) => return Settings::default(),
    };
    let refused = |why: &str| {
        note(&format!(
            "{}: {why}; export settings at their defaults",
            path.display()
        ));
        Settings::default()
    };
    // By name and without following a link: the file is td-photo's own,
    // written in place, so a link there would be replaced, not followed.
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return refused("not a regular file"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Settings::default(),
        Err(e) => return refused(&e.to_string()),
    }
    let mut file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(e) => return refused(&e.to_string()),
    };
    // A byte past the ceiling, so an oversize file is refused as such
    // without being read whole.
    let mut bytes = Vec::new();
    let read = (&mut file)
        .take(settings::MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes);
    if let Err(e) = read {
        return refused(&e.to_string());
    }
    match Settings::parse(&bytes) {
        Ok(settings) => settings,
        Err(e) => refused(&e.to_string()),
    }
}

/// `$XDG_CONFIG_HOME/td-photo/default-look`: the look a photo whose
/// sidecar sets none develops with in the window, `--preview` and
/// export.
fn default_look_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join("default-look"))
}

/// The user's default look stem, `None` without a file or a user
/// directory, and `None` with the reason on stderr when the file is
/// refused: not a regular file, past `settings::MAX_BYTES`, or not the
/// grammar (`library::parse_default_look`), or naming no look that
/// resolves: one stale default would otherwise refuse every look-less
/// photo's develop and export.
pub(crate) fn read_default_look() -> Option<String> {
    let path = default_look_path().ok()?;
    let refused = |why: &str| {
        note(&format!("{}: {why}; no default look", path.display()));
        None
    };
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() <= settings::MAX_BYTES as u64 => {}
        Ok(meta) if meta.is_file() => return refused("too long"),
        Ok(_) => return refused("not a regular file"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => return refused(&e.to_string()),
    }
    let mut bytes = Vec::new();
    let read = fs::File::open(&path).and_then(|file| {
        file.take(settings::MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
    });
    if let Err(e) = read {
        return refused(&e.to_string());
    }
    match library::parse_default_look(&bytes) {
        Ok(stem) => match find_look(&stem) {
            Ok(_) => Some(stem),
            Err(why) => refused(&why),
        },
        Err(why) => refused(why),
    }
}

/// `default-look`: with nothing, the default look's stem or `-`; with a
/// stem, that look (resolved now, so a stem no look answers to is
/// refused) made the default, the file replaced; with `-`, the file
/// removed. Never a link or a folder at the file's name.
fn default_look(arg: Option<&OsStr>) -> Result<(), String> {
    let path = default_look_path()?;
    let shown = match arg.map(|arg| arg.to_str().ok_or("default-look takes a stem or -")) {
        None => read_default_look().unwrap_or_else(|| "-".to_string()),
        Some(Err(why)) => return Err(why.to_string()),
        Some(Ok("-")) => {
            write_default_look(&path, None)?;
            "-".to_string()
        }
        Some(Ok(stem)) => {
            write_default_look(&path, Some(stem))?;
            stem.to_string()
        }
    };
    writeln!(io::stdout().lock(), "{shown}").map_err(|e| e.to_string())
}

/// Makes `stem` the default look at `path` (resolved first, so a stem no
/// look answers to is refused), the file replaced, or with `None`
/// removes the file; never a link or a folder at the name. The verb's
/// and the window's (`Effect::DefaultLook`).
fn write_default_look(path: &Path, stem: Option<&str>) -> Result<(), String> {
    let Some(stem) = stem else {
        return match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => {
                fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))
            }
            Ok(_) => Err(format!("{}: not a regular file", path.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        };
    };
    find_look(stem)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    if fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Err(format!("{}: not a regular file", path.display()));
    }
    replace_own(path, &library::default_look_text(stem))
}

/// Writes the export settings to `export` in the user's td-photo
/// directory (made as needed) as the sidecar is written (`replace_own`):
/// the file is td-photo's own, so the last write wins.
fn write_settings(settings: &Settings) -> Result<(), String> {
    let dir = config_dir()?;
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(settings::FILE);
    // Only a regular file, or nothing, is replaced: never a link or a
    // folder at the name (checked by name, as the read checks).
    if fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return Err(format!("{}: not a regular file", path.display()));
    }
    replace_own(&path, &settings.text())
}

/// Reads a look file, bounded a byte past its ceiling so an oversize one
/// is refused by the format, not truncated into a valid one. A link is
/// followed (the directory is the user's configuration, often linked from
/// elsewhere), but a link to nothing is the user's file and unreadable,
/// not a stem the user has no look for; a fifo or a folder at the name is
/// refused before it is opened. The window between that check and the
/// open is the one every read of a user directory here has (DESIGN.md,
/// Files): the directory is the user's own configuration.
fn read_look(path: &Path) -> io::Result<Vec<u8>> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound && fs::symlink_metadata(path).is_ok() => {
            return Err(io::Error::other("a link to nothing"));
        }
        Err(e) => return Err(e),
    };
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(look::MAX_LOOK_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The text of the look of `stem` and what to call it in an error: the
/// user's file when there is one, else the built-in. A user file that
/// cannot be read is an error, not a fall back to the built-in it shadows;
/// without a user directory (no absolute `XDG_CONFIG_HOME` or `HOME`) the
/// built-in set is all there is.
fn look_text(stem: &str) -> Result<(Vec<u8>, String), String> {
    if stem == library::NO_LOOK {
        return Err(format!(
            "look {stem} is no look, as a sidecar spells it; it names no file"
        ));
    }
    if !library::valid_look(stem) {
        return Err(format!(
            "look {stem:?} is not a look stem (1 to 64 of letters, digits, - _ and ., not starting with . and not - alone)"
        ));
    }
    let dir = looks_dir();
    if let Ok(dir) = &dir {
        let path = dir.join(format!("{stem}.look"));
        match read_look(&path) {
            Ok(bytes) => return Ok((bytes, path.display().to_string())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    match (look::builtin(stem), dir) {
        (Some(text), _) => Ok((text.as_bytes().to_vec(), format!("built-in look {stem}"))),
        (None, Ok(dir)) => Err(format!(
            "look {stem}: not built in and not at {}",
            dir.join(format!("{stem}.look")).display()
        )),
        (None, Err(why)) => Err(format!(
            "look {stem}: not built in, and no user looks directory ({why})"
        )),
    }
}

/// The look of `stem`, parsed; a refusal names the file and the line.
fn find_look(stem: &str) -> Result<Look, String> {
    let (bytes, what) = look_text(stem)?;
    Look::parse(&bytes).map_err(|e| format!("{what}: {e}"))
}

/// A camera match to fit (`match-look`, the verb's or the window's):
/// the roll, the photos chosen from it, and the user look the fit is
/// written to, settled before anything is developed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MatchRequest {
    pub(crate) roll: PathBuf,
    pub(crate) names: Vec<String>,
    pub(crate) stem: String,
    pub(crate) path: PathBuf,
}

/// A look fitted to the camera's previews: its text and what it was
/// fitted from.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Fitted {
    text: String,
    photos: usize,
    points: usize,
    saturation: f32,
}

/// The first of `camera-match`, `camera-match-2`, ... that names no file
/// in the user looks: the window's fit, which has no `--name`, never
/// writes over a look, a fit of its own included.
fn free_match_stem(dir: &Path) -> Result<String, String> {
    let mut n = 1u64;
    loop {
        let stem = match n {
            1 => "camera-match".to_string(),
            n => format!("camera-match-{n}"),
        };
        let path = dir.join(format!("{stem}.look"));
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(stem),
            Err(e) => return Err(format!("{}: {e}", path.display())),
            Ok(_) => n = n.saturating_add(1),
        }
    }
}

/// The camera match of `roll` into the user look `stem`: a stem the
/// sidecar grammar cannot hold, one already there, a look path that
/// cannot be examined or a directory that cannot be made is refused,
/// then up to `matching::MAX_PHOTOS` of the roll's photos are chosen,
/// spread over it. Nothing is developed.
fn match_request(roll: &Path, stem: String) -> Result<MatchRequest, String> {
    if stem == library::NO_LOOK {
        return Err(format!(
            "--name {stem:?} is reserved: a sidecar's `look none` is no look"
        ));
    }
    if !library::valid_look(&stem) {
        return Err(format!(
            "--name {stem:?} is not a look stem (1 to 64 of letters, digits, - _ and ., not starting with . and not - alone)"
        ));
    }
    let dir = looks_dir()?;
    let path = dir.join(format!("{stem}.look"));
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            return Err(format!(
                "{}: already there; choose another --name",
                path.display()
            ))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let names = read_roll(roll)?;
    // Spread over the roll: every photo when there are few enough.
    let names: Vec<String> = if names.len() <= matching::MAX_PHOTOS {
        names
    } else {
        (0..matching::MAX_PHOTOS)
            .filter_map(|i| names.get(i * names.len() / matching::MAX_PHOTOS))
            .cloned()
            .collect()
    };
    Ok(MatchRequest {
        roll: roll.to_path_buf(),
        names,
        stem,
        path,
    })
}

/// Fits the look `request` asks for (`matching::fit`): each chosen photo
/// developed plain and set beside its embedded preview, both at
/// `matching::EDGE`; a photo whose preview or raw cannot be made is
/// skipped with a note, and none left is refused. `stop` is asked before
/// each photo, so a closing window abandons the fit there. Writes
/// nothing.
pub(crate) fn match_fit(
    request: &MatchRequest,
    threads: usize,
    stop: &dyn Fn() -> bool,
) -> Result<Fitted, String> {
    let plain = Params {
        exposure: 0.0,
        contrast: None,
        threads,
        look: None,
        look_intensity: 1.0,
        clarity: 0.0,
        clarity_base: None,
        lighting: 0.0,
        lighting_base: None,
    };
    let mut pairs = Vec::new();
    for name in &request.names {
        if stop() {
            return Err(format!(
                "{}: camera match stopped: the window closed",
                request.roll.display()
            ));
        }
        let file = request.roll.join(name);
        let made = make_thumbnail(&file, matching::EDGE, false, threads).and_then(|preview| {
            let (developed, _) = develop_raw(&file, None, matching::EDGE, &plain)?;
            Ok((developed, preview.image))
        });
        match made {
            Ok(pair) => pairs.push(pair),
            // A failed write to stderr has nowhere to be reported.
            Err(why) => {
                let _ = writeln!(io::stderr().lock(), "td-photo: skipped {name}: {why}");
            }
        }
    }
    let refs: Vec<(&Rgb8, &Rgb8)> = pairs.iter().map(|(a, b)| (a, b)).collect();
    let fit = matching::fit(&refs).ok_or_else(|| {
        format!(
            "{}: no photo with both a preview and a raw to match",
            request.roll.display()
        )
    })?;
    match fit.wanted {
        None => note(
            "too few coloured midtones to measure a saturation on (a neutral, dark or clipped roll); left at 1.00",
        ),
        Some(wanted) if (wanted * 100.0).round() > 200.0 => note(&format!(
            "the camera's saturation {wanted:.2} is past the look's 2.00; held to it"
        )),
        Some(_) => {}
    }
    let text = fit.text(&matching::name(&request.stem));
    Look::parse(text.as_bytes()).map_err(|e| format!("the fitted look is refused: {e}"))?;
    Ok(Fitted {
        text,
        photos: pairs.len(),
        points: fit.points.len(),
        saturation: fit.saturation,
    })
}

/// Writes `fitted` to `request`'s look path through the process's own
/// `STEM.look.PID.tmp`, published as the develop is, so a name taken
/// meanwhile is refused and a write that fails leaves nothing at it.
fn write_fitted(request: &MatchRequest, fitted: &Fitted) -> Result<(), String> {
    let path = &request.path;
    // The process's own temporary, so another run's is never touched.
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = PathBuf::from(temporary);
    let named = |e: io::Error| format!("{}: {e}", temporary.display());
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(named)?;
    let written = file
        .write_all(fitted.text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(named)
        .and_then(|()| {
            // The develop's publication: a link that refuses a name
            // taken meanwhile, a checked rename where there are none.
            publish(&temporary, path).map_err(|e| match e.kind() {
                io::ErrorKind::AlreadyExists => format!("{}: already there", path.display()),
                _ => format!("{}: {e}", path.display()),
            })
        });
    // Ours, made above: removed when it was not published (`publish`
    // drops it once linked).
    if written.is_err() {
        if let Err(e) = fs::remove_file(&temporary) {
            if e.kind() != io::ErrorKind::NotFound {
                note(&format!("{}: {e}", temporary.display()));
            }
        }
    }
    written
}

/// `match-look`: the look fitted to the camera's previews of up to
/// `matching::MAX_PHOTOS` of `roll`'s photos (`matching::fit`), written
/// to the user looks as `--name`'s stem, `camera-match` by default,
/// through the process's own `STEM.look.PID.tmp` published into place,
/// so a name taken meanwhile is refused and a write that fails leaves
/// nothing at it. The stem, the
/// free name and the directory are settled before anything is developed;
/// a photo whose preview or raw cannot be made is skipped with a note.
fn match_look(roll: &Path, rest: &[OsString]) -> Result<(), String> {
    check_flags(rest, &["--name"], &[])?;
    let stem = option(rest, "--name")?.unwrap_or_else(|| "camera-match".to_string());
    let request = match_request(roll, stem)?;
    let fitted = match_fit(&request, threads(), &|| false)?;
    write_fitted(&request, &fitted)?;
    writeln!(
        io::stdout().lock(),
        "wrote {} from {} photos: {} curve points, saturation {:.2}",
        request.path.display(),
        fitted.photos,
        fitted.points,
        fitted.saturation
    )
    .map_err(|e| e.to_string())
}

/// `looks`: one line per look, by stem, or with a stem that look's text.
fn looks(stem: Option<&OsStr>) -> Result<(), String> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    if let Some(stem) = stem {
        let stem = stem.to_str().ok_or("STEM is not UTF-8")?;
        let (bytes, what) = look_text(stem)?;
        Look::parse(&bytes).map_err(|e| format!("{what}: {e}"))?;
        return out.write_all(&bytes).map_err(|e| e.to_string());
    }
    // Stem to source and note; a user look replaces the built-in's row.
    let mut rows: BTreeMap<String, (&str, String)> = BTreeMap::new();
    for (stem, text) in look::BUILTIN {
        let name = Look::parse(text.as_bytes())
            .map_err(|e| format!("built-in look {stem}: {e}"))?
            .name()
            .unwrap_or("-")
            .to_string();
        rows.insert(stem.to_string(), ("built-in", name));
    }
    match looks_dir().and_then(|dir| user_looks(&dir)) {
        Ok(user) => {
            for (stem, note) in user {
                rows.insert(stem, ("user", note));
            }
        }
        Err(why) => {
            // The built-in set is still worth listing; the user's is not
            // reachable (no directory to resolve, or one that cannot be
            // read) and that is said, as `thumb --cache` says of a cache
            // it cannot use.
            let _ = writeln!(
                io::stderr().lock(),
                "td-photo: user looks not listed: {why}"
            );
        }
    }
    for (stem, (source, note)) in rows {
        writeln!(out, "{stem}\t{source}\t{note}").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The look stems the palette lists: the built-in set and the user's
/// `*.look` files, merged, sorted and deduped (a user look shares its
/// built-in's stem). User looks that cannot be listed (no directory, or one
/// that cannot be read) are skipped, as the `looks` verb notes them, so the
/// palette always carries the built-ins.
fn look_stems() -> Vec<String> {
    let mut stems: BTreeSet<String> = look::BUILTIN
        .iter()
        .map(|(stem, _)| (*stem).to_string())
        .collect();
    if let Ok(user) = looks_dir().and_then(|dir| user_looks(&dir)) {
        for (stem, _) in user {
            if library::valid_look(&stem) && stem != library::NO_LOOK {
                stems.insert(stem);
            }
        }
    }
    stems.into_iter().collect()
}

/// Every `STEM.look` in `dir` with its name, or `error` and why it is
/// refused; a stem the sidecar grammar cannot hold is listed quoted and
/// escaped, so a name with a tab or a newline in it is still one record
/// of three columns; a directory that is not there is empty, and one of
/// more than `MAX_ENTRIES` entries is refused.
fn user_looks(dir: &Path) -> Result<Vec<(String, String)>, String> {
    let named = |e: io::Error| format!("{}: {e}", dir.display());
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(named(e)),
    };
    let mut looks = Vec::new();
    for (seen, entry) in entries.enumerate() {
        if seen >= MAX_ENTRIES {
            return Err(format!(
                "{}: more than {MAX_ENTRIES} entries",
                dir.display()
            ));
        }
        let entry = entry.map_err(named)?;
        let Some(stem) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_suffix(".look"))
            .map(str::to_string)
        else {
            continue;
        };
        if stem == library::NO_LOOK {
            looks.push((
                stem,
                "error reserved: a sidecar's `look none` is no look".to_string(),
            ));
            continue;
        }
        if !library::valid_look(&stem) {
            looks.push((
                format!("{stem:?}"),
                "error not a look stem (1 to 64 of letters, digits, - _ and ., not starting with . and not - alone)"
                    .to_string(),
            ));
            continue;
        }
        let note = match read_look(&entry.path()) {
            Ok(bytes) => match Look::parse(&bytes) {
                Ok(look) => look.name().unwrap_or("-").to_string(),
                Err(e) => format!("error {e}"),
            },
            Err(why) => format!("error {why}"),
        };
        looks.push((stem, note));
    }
    Ok(looks)
}

// ---------------------------------------------------------------- library

/// How deep under SRC an import looks (cards keep photos a few folders
/// down).
const IMPORT_DEPTH: usize = 8;
/// How many entries of one folder a roll or the looks read before giving
/// up: some 100 MB of names, and years of photos kept in a single folder.
const MAX_ENTRIES: usize = 1_000_000;

/// The sidecar beside an original.
fn sidecar_path(original: &Path) -> PathBuf {
    let mut name = original.as_os_str().to_owned();
    name.push(library::SIDECAR_SUFFIX);
    PathBuf::from(name)
}

/// A sidecar as found beside an original.
enum Loaded {
    /// No sidecar: the camera's defaults.
    None,
    Sidecar(Sidecar),
    /// A sidecar refused as a whole, and why: not a regular file, not
    /// readable, or outside the grammar.
    Refused(String),
}

/// Reads a sidecar, bounded a byte past its ceiling so an oversize one is
/// refused by the grammar, not truncated into a valid one. Only a regular
/// file is opened: a link, a fifo or a folder at the sidecar's name is
/// refused before anything follows it or blocks on it.
fn load_sidecar(original: &Path) -> Loaded {
    let path = sidecar_path(original);
    let read = || -> io::Result<Vec<u8>> {
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        let mut bytes = Vec::new();
        fs::File::open(&path)?
            .take(library::MAX_SIDECAR_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    match read() {
        Ok(bytes) => match Sidecar::parse(&bytes) {
            Ok(sidecar) => Loaded::Sidecar(sidecar),
            Err(error) => Loaded::Refused(error.to_string()),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Loaded::None,
        Err(e) => Loaded::Refused(e.to_string()),
    }
}

/// The sidecar a verb edits: absent is the defaults, refused is an error,
/// so half a sidecar's edits are never rewritten as the whole.
fn read_sidecar(original: &Path) -> Result<Sidecar, String> {
    match load_sidecar(original) {
        Loaded::None => Ok(Sidecar::default()),
        Loaded::Sidecar(sidecar) => Ok(sidecar),
        Loaded::Refused(why) => Err(format!("{}: {why}", sidecar_path(original).display())),
    }
}

/// Writes the sidecar through `NAME.edit.tmp`, synced, then renamed into
/// place (`replace_own`): a file td-photo replaces, since the sidecar is
/// its own. A sidecar the reader would refuse is not written, so what
/// td-photo writes it reads.
fn write_sidecar(original: &Path, sidecar: &Sidecar) -> Result<(), String> {
    let path = sidecar_path(original);
    let text = sidecar.text();
    // An edit is the one way a sidecar grows, so the reader's ceilings are
    // held here too.
    if let Err(e) = Sidecar::parse(text.as_bytes()) {
        return Err(format!(
            "{}: not written, the reader would refuse it: {e}",
            path.display()
        ));
    }
    replace_own(&path, &text)
}

/// Writes one of td-photo's own files -- the sidecar, the export settings
/// -- through `PATH.tmp`, synced, then renamed into place: the files
/// td-photo replaces, since they are its own; everything else is
/// published by a link that cannot replace. The temporary is created
/// exclusively, so a stale one is reported, not reused or removed.
fn replace_own(path: &Path, text: &str) -> Result<(), String> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|e| format!("{}: {e}", temporary.display()))?;
    let write = |mut file: fs::File| -> io::Result<()> {
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    };
    write(file).map_err(|e| {
        // Ours to remove: created exclusively above.
        let _ = fs::remove_file(&temporary);
        format!("{}: {e}", path.display())
    })
}

/// The original a sidecar verb acts on: a regular file a roll would list.
fn original(path: &Path) -> Result<(), String> {
    let listed = path
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(library::is_original);
    if !listed {
        return Err(format!("{}: not a NEF original", path.display()));
    }
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    Ok(())
}

fn flag(path: &Path, word: &OsStr) -> Result<(), String> {
    let word = word.to_str().ok_or("flag word is not UTF-8")?;
    let value = match word {
        "clear" => None,
        other => Some(
            Flag::parse(other)
                .ok_or_else(|| format!("{other:?} is not pick, reject or clear"))?
                .word(),
        ),
    };
    original(path)?;
    let mut sidecar = read_sidecar(path)?;
    sidecar
        .set(Key::Flag, value)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    write_sidecar(path, &sidecar)
}

/// What became of one reject: moved with its sidecar, moved without it
/// (the original in `rejected/`, the sidecar not, and why), or kept whole
/// in the roll and why.
enum Move {
    Whole,
    Split(String),
    Kept(String),
}

impl Move {
    /// The verb's line for the reject `name`, the note the adapter makes.
    fn line(&self, name: &str) -> String {
        match self {
            Move::Whole => format!("moved {name}"),
            Move::Split(why) => format!("moved {name} without its sidecar: {why}"),
            Move::Kept(why) => format!("kept {name}: {why}"),
        }
    }

    /// Whether the original is in `rejected/`, so the model lets it go.
    fn moved(&self) -> bool {
        !matches!(self, Move::Kept(_))
    }
}

struct Rejected {
    name: String,
    result: Move,
}

/// Moves the roll's rejects, as their sidecars flag them now, with those
/// sidecars into `rejected/`: the one move td-photo makes, culling's, each
/// file by `move_file` after both destinations are refused by name. A
/// sidecar the reader refuses cannot say the photo is a reject, so that
/// photo stays. The original moves first, then its sidecar; a photo whose
/// sidecar could not follow is reported as moved without it. The folder is
/// made when the first reject is found, so a roll without one is left as
/// it was.
fn move_rejects(roll: &Path) -> Result<Vec<Rejected>, String> {
    move_rejects_with(roll, &mut move_file)
}

/// `move_rejects` over `mover`, the one file move, so a test can make the
/// sidecar's move fail after the original's.
fn move_rejects_with(
    roll: &Path,
    mover: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
) -> Result<Vec<Rejected>, String> {
    let mut report = Vec::new();
    let mut dir = None;
    for name in read_roll(roll)? {
        let original = roll.join(&name);
        let reject = match load_sidecar(&original) {
            Loaded::Sidecar(sidecar) => sidecar.flag() == Some(Flag::Reject),
            Loaded::None | Loaded::Refused(_) => false,
        };
        if !reject {
            continue;
        }
        let dir = match &dir {
            Some(dir) => dir,
            None => dir.insert(own_folder(roll, library::REJECTED)?),
        };
        let sidecar = sidecar_path(&original);
        let sidecar_name = library::sidecar_name(&name);
        // Both names refused before either moves, so a taken name keeps
        // the photo whole, unless it is this file's own from a move that
        // was interrupted, which the mover finishes; a name that cannot be
        // looked up keeps it too, as does a stale sidecar temporary, the
        // sign of an interrupted write the user should look at.
        let mut temporary = sidecar.as_os_str().to_owned();
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        let kept = [(&original, &name), (&sidecar, &sidecar_name)]
            .into_iter()
            .find_map(|(from, name)| {
                let to = dir.join(name);
                match fs::symlink_metadata(&to) {
                    Ok(_) if same_file(from, &to) => None,
                    Ok(_) => Some(format!("{}: already exists", to.display())),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(e) => Some(format!("{}: {e}", to.display())),
                }
            })
            .or_else(|| {
                fs::symlink_metadata(&temporary)
                    .is_ok()
                    .then(|| format!("{}: stale temporary in the way", temporary.display()))
            });
        if let Some(why) = kept {
            report.push(Rejected {
                name,
                result: Move::Kept(why),
            });
            continue;
        }
        if let Err(e) = mover(&original, &dir.join(&name)) {
            report.push(Rejected {
                name: name.clone(),
                result: Move::Kept(format!("{}: {e}", original.display())),
            });
            continue;
        }
        // A sidecar that could not follow is reported with where its
        // original went, so the two can be reunited by hand.
        let result = match mover(&sidecar, &dir.join(&sidecar_name)) {
            Ok(()) => Move::Whole,
            Err(e) => Move::Split(format!(
                "{}: {e}; the original is at {}",
                sidecar.display(),
                dir.join(&name).display()
            )),
        };
        report.push(Rejected { name, result });
    }
    Ok(report)
}

/// Whether the two names are one file: the same inode on the same device,
/// neither followed through a link. What a move interrupted between the
/// link and the drop of the old name leaves behind.
fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Whether the file at `path` has at least two names, as one whose move
/// was interrupted after the link does.
fn linked_twice(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.nlink() >= 2)
}

/// Gives `from` the name `to` and drops the old one: culling's move, by
/// the publication rule, so a name that appeared at `to` meanwhile is
/// refused, not replaced (the link fails on an existing name) and the file
/// has a name throughout. A file system without links falls back to the
/// check and rename `publish` uses. A file linked whose old name could not
/// be dropped is reported and has both names: the roll still lists it,
/// and the next ask finds the name at `to` its own and finishes the move.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    let drop_old = || {
        fs::remove_file(from).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("linked to {} but the old name stays: {e}", to.display()),
            )
        })
    };
    match fs::hard_link(from, to) {
        Ok(()) => drop_old(),
        // The name is this file's own: a move interrupted after the link,
        // finished by dropping the old name, which replaces nothing. The
        // file must have both names for that: one entry seen twice (a
        // bind mount of the roll at `rejected/`) has one link and stays.
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists
                && same_file(from, to)
                && linked_twice(to) =>
        {
            drop_old()
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "already exists; td-photo never overwrites",
        )),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::Unsupported
            ) =>
        {
            match fs::symlink_metadata(to) {
                Ok(_) => Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "already exists; td-photo never overwrites",
                )),
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

/// `td-photo delete-rejected ROLL`: one line per reject, `moved NAME`,
/// `moved NAME without its sidecar: WHY` or `kept NAME: WHY`; the run fails
/// after the rest when any was kept or moved without its sidecar.
fn delete_rejected(roll: &Path) -> Result<(), String> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut failed = 0usize;
    for rejected in move_rejects(roll)? {
        if !matches!(rejected.result, Move::Whole) {
            failed += 1;
        }
        writeln!(out, "{}", rejected.result.line(&rejected.name)).map_err(|e| e.to_string())?;
    }
    if failed > 0 {
        return Err(format!("{failed} reject(s) not moved whole"));
    }
    Ok(())
}

fn edit(path: &Path, rest: &[OsString]) -> Result<(), String> {
    original(path)?;
    let mut sidecar = read_sidecar(path)?;
    if rest.is_empty() {
        return io::stdout()
            .lock()
            .write_all(sidecar.text().as_bytes())
            .map_err(|e| e.to_string());
    }
    let words = rest
        .iter()
        .map(|word| {
            word.to_str()
                .ok_or_else(|| "arguments must be UTF-8".to_string())
        })
        .collect::<Result<Vec<&str>, String>>()?;
    if words == ["reset"] {
        sidecar.reset();
        return write_sidecar(path, &sidecar);
    }
    if words == ["undo"] {
        sidecar.undo();
        return write_sidecar(path, &sidecar);
    }
    let spot = match words.as_slice() {
        [word] if *word == "auto" => Some(None),
        [word, x, y] if *word == "spot" => Some(Some(
            library::spot_fraction(x)
                .zip(library::spot_fraction(y))
                .ok_or_else(|| {
                    format!("spot {x} {y}: not two fractions D.DDDD in 0.0000..=1.0000")
                })?,
        )),
        [word, ..] if *word == "spot" => {
            return Err("spot takes X Y, two fractions D.DDDD".to_string());
        }
        _ => None,
    };
    if let Some(spot) = spot {
        let request = AutoRequest {
            path: path.to_path_buf(),
            crop: sidecar.crop(),
            steps: sidecar.steps().to_vec(),
            batch: false,
            spot,
        };
        let (chosen, _) = auto_measure(&request, None, threads())?;
        // Read again: the measure takes a decode, and the window may have
        // written the file meanwhile.
        let landing = write_auto_file(&request, chosen)?;
        return auto_written(&request, landing);
    }
    let mut words = words.as_slice();
    while let Some((name, tail)) = words.split_first() {
        let key = Key::parse(name).ok_or_else(|| {
            format!(
                "{name}: not a sidecar key (flag, exposure, contrast, crop, look, look-intensity, highlights, shadows, whites, blacks, clarity, lighting)"
            )
        })?;
        let take = match key {
            Key::Crop if tail.first() != Some(&"-") => 4,
            _ => 1,
        };
        let values = tail
            .get(..take)
            .ok_or_else(|| format!("{name} needs {take} value(s); see --help"))?;
        let value = if values == ["-"] {
            None
        } else {
            Some(values.join(" "))
        };
        sidecar
            .set(key, value.as_deref())
            .map_err(|e| format!("{}: {e}", path.display()))?;
        words = tail.get(take..).unwrap_or(&[]);
    }
    write_sidecar(path, &sidecar)
}

fn list(roll: &Path, rest: &[OsString]) -> Result<(), String> {
    check_flags(rest, &[], &["--picks", "--rejects", "--unflagged"])?;
    let switches: Vec<&str> = rest.iter().filter_map(|arg| arg.to_str()).collect();
    let filter = match switches.as_slice() {
        [] => Filter::All,
        [switch] => [Filter::Picks, Filter::Rejects, Filter::Unflagged]
            .into_iter()
            .find(|filter| switch.strip_prefix("--") == Some(filter.word()))
            .ok_or_else(|| format!("list does not take {switch}; see --help"))?,
        _ => return Err("list takes at most one of --picks, --rejects, --unflagged".to_string()),
    };
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for name in read_roll(roll)? {
        let (values, status) = match load_sidecar(&roll.join(&name)) {
            Loaded::None => (Sidecar::default(), "none".to_string()),
            Loaded::Sidecar(sidecar) => (sidecar, "ok".to_string()),
            Loaded::Refused(why) => (Sidecar::default(), format!("error {why}")),
        };
        if !filter.admits(values.flag()) {
            continue;
        }
        let column = |key: Key| values.value(key).unwrap_or("-").to_string();
        let tone: Vec<String> = Key::TONE.iter().map(|&key| column(key)).collect();
        writeln!(
            out,
            "{name}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{status}",
            column(Key::Flag),
            column(Key::Exposure),
            column(Key::Contrast),
            column(Key::Crop),
            column(Key::Look),
            column(Key::LookIntensity),
            tone.join("\t"),
            column(Key::Clarity),
            column(Key::Lighting)
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// A folder for the roll chooser: its subfolders and originals as a
/// finder listing, folders first, each sorted, at most `finder::ENTRIES`
/// entries and `finder::LISTING_BYTES` of their text before the listing
/// is cut short. A link is followed to learn whether it is a folder, as
/// `ls` does, and shown as one marked `link`; an original is shown for
/// what the folder is, not as a target (disabled); an entry gone or
/// unreadable between the read and its type, a name that is not text, or
/// one the finder cannot show, is left out.
fn list_folder(path: &Path) -> Result<finder::Listing, String> {
    let named = |e: io::Error| format!("{}: {e}", path.display());
    let mut folders: Vec<(String, &str)> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut truncated = false;
    for entry in fs::read_dir(path).map_err(named)? {
        let Ok(entry) = entry else {
            continue;
        };
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let listed = if kind.is_dir() {
            Some((finder::Kind::Folder, ""))
        } else if kind.is_symlink() && fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()) {
            Some((finder::Kind::Folder, "link"))
        } else if kind.is_file() && library::is_original(&name) {
            Some((finder::Kind::File, "original"))
        } else {
            None
        };
        let Some((listed, meta)) = listed else {
            continue;
        };
        // The bound counts what is listed, so a roll of many originals
        // and sidecars still shows every subfolder it has room for.
        if folders.len() + files.len() >= finder::ENTRIES {
            truncated = true;
            break;
        }
        match listed {
            finder::Kind::Folder => folders.push((name, meta)),
            finder::Kind::File => files.push(name),
        }
    }
    folders.sort();
    files.sort();
    let mut entries = Vec::with_capacity(folders.len() + files.len());
    let mut bytes = 0usize;
    // Folders first, then the originals, until the text bound is met.
    let candidates = folders
        .iter()
        .map(|(name, meta)| finder::Entry::new(name, meta, finder::Kind::Folder, true))
        .chain(
            files
                .iter()
                .map(|name| finder::Entry::new(name, "original", finder::Kind::File, false)),
        );
    for entry in candidates.flatten() {
        let next = bytes.saturating_add(entry.name().len() + entry.meta().len());
        if next > finder::LISTING_BYTES {
            truncated = true;
            break;
        }
        bytes = next;
        entries.push(entry);
    }
    finder::Listing::new(&path.to_string_lossy(), entries, truncated)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// A roll's originals by name, sorted; a folder of more than `MAX_ENTRIES`
/// entries is refused. Sidecars are read by the caller, one at a time or
/// under a budget, never all at once for a listing.
fn read_roll(roll: &Path) -> Result<Vec<String>, String> {
    let named = |e: io::Error| format!("{}: {e}", roll.display());
    let mut names: Vec<String> = Vec::new();
    for (seen, entry) in fs::read_dir(roll).map_err(named)?.enumerate() {
        if seen >= MAX_ENTRIES {
            return Err(format!(
                "{}: more than {MAX_ENTRIES} entries in one folder; move some to another",
                roll.display()
            ));
        }
        let entry = entry.map_err(named)?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // `file_type` does not follow a link, so a link is not an original.
        if library::is_original(&name) && entry.file_type().map_err(named)?.is_file() {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

fn import(src: &Path, dest: &Path) -> Result<(), String> {
    // SRC itself may be a link, as a mounted card often is; nothing under
    // it is followed.
    let meta = fs::metadata(src).map_err(|e| format!("{}: {e}", src.display()))?;
    if !meta.is_dir() {
        return Err(format!("{}: not a directory", src.display()));
    }
    let mut sources = Vec::new();
    collect_originals(src, 0, &mut sources)?;
    sources.sort();
    let (mut imported, mut skipped, mut conflicts, mut unread) = (0usize, 0usize, 0usize, 0usize);
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for source in sources {
        // A source that cannot be read is reported and the rest go on; the
        // run fails at the end for it as for a conflict.
        let data = match read_file(&source) {
            Ok(data) => data,
            Err(why) => {
                unread += 1;
                writeln!(out, "unread {why}").map_err(|e| e.to_string())?;
                continue;
            }
        };
        let folder = library::roll_folder(library::taken(&data).as_deref());
        let name = source
            .file_name()
            .ok_or_else(|| format!("{}: no file name", source.display()))?;
        let dir = dest.join(folder);
        let target = dir.join(name);
        let (word, why) = match fs::symlink_metadata(&target) {
            Ok(meta) => match conflict(&meta, &target, &data) {
                None => {
                    skipped += 1;
                    ("skipped", None)
                }
                Some(why) => {
                    conflicts += 1;
                    ("conflict", Some(why))
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                match copy_in(&data, &target)? {
                    None => {
                        imported += 1;
                        ("imported", None)
                    }
                    Some(why) => {
                        conflicts += 1;
                        ("conflict", Some(why))
                    }
                }
            }
            Err(e) => return Err(format!("{}: {e}", target.display())),
        };
        match why {
            None => writeln!(out, "{word} {}", target.display()),
            Some(why) => writeln!(
                out,
                "{word} {}: {why}; source {}",
                target.display(),
                source.display()
            ),
        }
        .map_err(|e| e.to_string())?;
    }
    writeln!(
        out,
        "imported {imported}, skipped {skipped}, conflicts {conflicts}, unread {unread}"
    )
    .map_err(|e| e.to_string())?;
    if conflicts > 0 || unread > 0 {
        return Err(format!(
            "{conflicts} conflict(s) left alone, {unread} source(s) unread; see the list above"
        ));
    }
    Ok(())
}

/// Why a `target` that exists is a conflict, or `None` when it is a regular
/// file holding exactly `data`: not a regular file, a different length or
/// different bytes, or unreadable, which is reported rather than assumed
/// either way.
fn conflict(meta: &fs::Metadata, target: &Path, data: &[u8]) -> Option<String> {
    if !meta.is_file() {
        return Some("not a regular file".to_string());
    }
    if meta.len() != data.len() as u64 {
        return Some("differs".to_string());
    }
    match holds(target, data) {
        Ok(true) => None,
        Ok(false) => Some("differs".to_string()),
        Err(e) => Some(format!("cannot be compared: {e}")),
    }
}

/// Whether `target` holds exactly `data`, compared a piece at a time so a
/// second copy of the file is never in memory and no more than `data` and
/// a piece is read.
fn holds(target: &Path, data: &[u8]) -> io::Result<bool> {
    let mut file = fs::File::open(target)?;
    let mut piece = vec![0u8; 1 << 16];
    let mut rest = data;
    loop {
        let read = match file.read(&mut piece) {
            Ok(read) => read,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if read == 0 {
            return Ok(rest.is_empty());
        }
        match rest.split_at_checked(read) {
            Some((head, tail)) if Some(head) == piece.get(..read) => rest = tail,
            _ => return Ok(false),
        }
    }
}

/// Copies through `NAME.part`, synced, linked into place and the temporary
/// unlinked: the publication every write but the sidecar's uses, which
/// cannot replace. A name in the way is a conflict, returned as its reason
/// rather than failing the run: a `NAME.part` already there is a previous
/// run's and is neither reused nor removed, and a `NAME` that appeared
/// since the check is left as it is. Any other failure is the run's.
fn copy_in(data: &[u8], target: &Path) -> Result<Option<String>, String> {
    let mut part = target.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return Ok(Some(format!("{} is in the way", part.display())));
        }
        Err(e) => return Err(format!("{}: {e}", part.display())),
    };
    let write = |mut file: fs::File| -> io::Result<()> {
        file.write_all(data)?;
        file.sync_all()?;
        publish(&part, target)
    };
    match write(file) {
        Ok(()) => Ok(None),
        Err(e) => {
            // Ours to remove: created exclusively above.
            let _ = fs::remove_file(&part);
            if e.kind() == io::ErrorKind::AlreadyExists {
                Ok(Some("appeared meanwhile".to_string()))
            } else {
                Err(format!("{}: {e}", target.display()))
            }
        }
    }
}

/// Every original under `dir`, to `IMPORT_DEPTH`, links not followed:
/// names alone, however many, since each file is then copied by itself.
fn collect_originals(dir: &Path, depth: usize, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let named = |e: io::Error| format!("{}: {e}", dir.display());
    for entry in fs::read_dir(dir).map_err(named)? {
        let entry = entry.map_err(named)?;
        let kind = entry.file_type().map_err(named)?;
        if kind.is_dir() {
            if depth < IMPORT_DEPTH {
                collect_originals(&entry.path(), depth + 1, files)?;
            }
        } else if kind.is_file() && entry.file_name().to_str().is_some_and(library::is_original) {
            files.push(entry.path());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- driving

/// The cull controller behind td-ui's driven seam, with the adapter that
/// opens rolls and writes sidecars for it, so the replay and the window
/// share one dispatcher and one file path.
struct Session {
    ui: ui::Controller,
    /// What `wait-idle` answers: the window sets it before the reply; the
    /// replay has nothing outstanding, so it is always idle.
    idle: bool,
    /// Set when a dispatch answered `quit`: the window closes on it, the
    /// replay keeps answering.
    quit: bool,
    /// Where an `Export` effect goes: `None` runs it on the request, as the
    /// replay does; the window sets `Some` and drains the requests to its
    /// pool each turn, so no decode runs on its thread.
    exports: Option<Vec<ExportRequest>>,
    /// Where an `Auto` effect's measure goes, as `exports` does: `None`
    /// measures and writes on the request; the window sets `Some`, its
    /// pool measures, and it writes the step as the measure lands.
    autos: Option<Vec<AutoRequest>>,
    /// The picks' auto the window has queued and not seen land whole, by
    /// roll, as `batch` is the picks' export: another roll's measures go on
    /// landing on its files, counted into its own batch.
    auto_batches: BTreeMap<PathBuf, Batch>,
    /// The picks' measures the window has queued and not seen land, so a
    /// second `auto-picks` while they are out neither queues nor counts
    /// them again.
    pending: BTreeSet<PathBuf>,
    /// Where a `MatchLook` effect's fit goes, as `autos` does: `None` fits
    /// and writes on the request; the window sets `Some`, its pool fits,
    /// and it writes the look as the fit lands (`match_landed`).
    matches: Option<Vec<MatchRequest>>,
    /// The look path of the camera match the window has queued and not
    /// seen land: one at a time, so a second `match-look` meanwhile is
    /// `ignored` rather than racing the first for its stem.
    matching: Option<PathBuf>,
    /// The picks' export the window has queued and not seen land whole,
    /// for the status row's note; the replay runs a batch within the turn
    /// and keeps none. Of one roll: a roll opening leaves it to finish on
    /// stderr, and the next batch is that roll's own.
    batch: Option<Batch>,
}

/// What came of a measure's step: written; there already (the same
/// values written since it was asked for); superseded by an edit made
/// while it was measured; refused by the file; the measure failed; or
/// dropped, the photo not in its roll as the window opened it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Landing {
    Written,
    Present,
    Superseded,
    Refused,
    Failed,
    Dropped,
}

/// One photo as the model takes it, from a sidecar as found.
fn photo(name: String, loaded: Loaded) -> Photo {
    match loaded {
        Loaded::None => Photo {
            name,
            ..Photo::default()
        },
        Loaded::Sidecar(sidecar) => Photo {
            name,
            sidecar: Some(sidecar),
            error: None,
        },
        Loaded::Refused(why) => Photo {
            name,
            sidecar: None,
            error: Some(why),
        },
    }
}

/// The status row's note for a finished export: the file's name.
pub(crate) fn export_note(out: &Path) -> String {
    format!(
        "exported {}",
        out.file_name().map_or_else(
            || out.display().to_string(),
            |n| n.to_string_lossy().into_owned()
        )
    )
}

/// A reason that does not fit the wire: the reply carries the code, the
/// reason goes to stderr.
fn note(why: &str) {
    let _ = writeln!(io::stderr().lock(), "td-photo: {why}");
}

impl Session {
    fn new(surface: Surface) -> Session {
        let mut ui = ui::Controller::new(surface);
        // The look palette's list, reported as a fact: again when a camera
        // match writes a look, while a look added on disk otherwise appears
        // on the next run, as the `looks` verb would show it.
        ui.set_looks(look_stems());
        // The export settings, the user's file's or the defaults, settled
        // before the first frame.
        ui.set_settings(read_settings());
        // The default look at open: `D` changes it since
        // (`save_default_look`), a change made elsewhere the next session.
        ui.set_default_look(read_default_look());
        Session {
            ui,
            idle: true,
            quit: false,
            exports: None,
            autos: None,
            matches: None,
            matching: None,
            auto_batches: BTreeMap::new(),
            pending: BTreeSet::new(),
            batch: None,
        }
    }

    /// Opens the roll at `path`: its originals, sorted, each with its
    /// sidecar as found, under the model's sidecar budget. A folder that
    /// cannot be read, or one past the budget, is `refused`, the status row
    /// saying why over the roll that stays.
    fn open(&mut self, path: &[u8]) -> Result<(), ui::Error> {
        let roll = PathBuf::from(OsString::from_vec(path.to_vec()));
        self.open_roll(&roll, path).map_err(|why| {
            // A chooser still open has the row.
            self.ui.note_listing(&why);
            self.refused("Not opened", roll.parent(), &why);
            ui::Error::Refused
        })
    }

    /// `open`, or why not.
    fn open_roll(&mut self, roll: &Path, path: &[u8]) -> Result<(), String> {
        let names = read_roll(roll)?;
        let mut photos = Vec::with_capacity(names.len());
        let mut bytes = 0usize;
        for name in names {
            let loaded = load_sidecar(&roll.join(&name));
            let photo = photo(name, loaded);
            bytes = bytes.saturating_add(photo.bytes());
            if bytes > ui::MAX_SIDECAR_TOTAL {
                return Err(format!(
                    "{}: edits over {} bytes between them; move some photos to another folder",
                    roll.display(),
                    ui::MAX_SIDECAR_TOTAL
                ));
            }
            photos.push(photo);
        }
        // The status row names the roll by its folder.
        let label = roll.file_name().map_or_else(
            || roll.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        // The budget was held while loading, so what is left to refuse is
        // the count; it says so, as every refusal does.
        self.ui
            .open(&label, path, photos)
            .map_err(|_| format!("{}: more than {} photos", roll.display(), ui::MAX_PHOTOS))
    }

    /// Carries out what a dispatch asked for, in order, and says what came
    /// of it: the dispatch's outcome, or for a flag what the file said.
    fn carry_out(&mut self, effects: Vec<Effect>, outcome: Outcome) -> Result<Outcome, ui::Error> {
        let mut outcome = outcome;
        for effect in effects {
            match effect {
                Effect::Open(path) => self.open(&path)?,
                Effect::Flag { index, name, flag } => {
                    outcome = self.edit(index, name, |sidecar| {
                        sidecar.set(Key::Flag, flag.map(Flag::word))
                    })?
                }
                Effect::Edit {
                    index,
                    name,
                    key,
                    value,
                } => {
                    outcome =
                        self.edit(index, name, |sidecar| sidecar.set(key, value.as_deref()))?
                }
                Effect::Nudge {
                    index,
                    name,
                    key,
                    delta,
                } => outcome = self.edit(index, name, |sidecar| sidecar.nudge(key, delta))?,
                Effect::Auto { index, name } => outcome = self.auto(index, name, None)?,
                Effect::SpotAuto { index, name, x, y } => {
                    outcome = self.auto(index, name, Some((x, y)))?
                }
                Effect::AutoPicks => outcome = self.auto_picks()?,
                Effect::Reset { index, name } => {
                    outcome = self.edit(index, name, |sidecar| {
                        sidecar.reset();
                        Ok(())
                    })?
                }
                // A history with no such step is left as it is, which `edit`
                // settles as ignored, the file's word either way.
                Effect::Undo { index, name } => {
                    outcome = self.edit(index, name, |sidecar| {
                        sidecar.undo();
                        Ok(())
                    })?
                }
                Effect::StepToggle { index, name, step } => {
                    outcome = self.edit(index, name, |sidecar| {
                        sidecar.toggle_step(step);
                        Ok(())
                    })?
                }
                Effect::StepDelete { index, name, step } => {
                    outcome = self.edit(index, name, |sidecar| {
                        sidecar.delete_step(step);
                        Ok(())
                    })?
                }
                Effect::Export { name, .. } => outcome = self.export(name)?,
                Effect::ExportPicks => outcome = self.export_picks()?,
                Effect::Settings(settings) => outcome = self.save_settings(settings)?,
                Effect::DefaultLook(stem) => outcome = self.save_default_look(stem)?,
                Effect::MatchLook => outcome = self.match_look()?,
                Effect::DeleteRejected => outcome = self.delete_rejected()?,
                Effect::List { folder, parent } => self.list(folder, parent)?,
            }
        }
        Ok(outcome)
    }

    /// Lists `folder` (`None`: the working directory), or with `parent`
    /// its parent with the folder's own name selected (the root's parent
    /// being the root, and a name that is not text selecting nothing),
    /// for the roll chooser and installs it in the model, that name chosen;
    /// a folder that cannot be listed is `refused` with the reason on
    /// stderr and in the open chooser's status row, the chooser left as
    /// it was.
    fn list(&mut self, folder: Option<Vec<u8>>, parent: bool) -> Result<(), ui::Error> {
        let listed = folder
            .map_or_else(std::env::current_dir, |bytes| {
                Ok(PathBuf::from(OsString::from_vec(bytes)))
            })
            .and_then(|path| std::path::absolute(&path))
            .map_err(|e| format!("{e}"))
            .and_then(|path| {
                let (path, select) = if parent {
                    let name = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_string);
                    let parent = path
                        .parent()
                        .map_or_else(|| path.clone(), Path::to_path_buf);
                    (parent, name)
                } else {
                    (path, None)
                };
                list_folder(&path).map(|listing| (path, listing, select))
            });
        let (path, listing, select) = match listed {
            Ok(listed) => listed,
            Err(why) => {
                note(&why);
                self.ui.note_listing(&why);
                return Err(ui::Error::Refused);
            }
        };
        let display = path.display().to_string();
        self.ui
            .set_listing(path.into_os_string().into_vec(), listing, select.as_deref())
            .inspect_err(|_| note(&format!("{display}: the window cannot show a chooser")))
    }

    /// Chooses `name`'s exposure and contrast over the crop its sidecar
    /// holds now: the request is read here, on the dispatch, so a refused
    /// sidecar refuses the action; the measure runs on the request, and
    /// the step is written, when nothing defers it (the replay), or is
    /// queued for the window's pool, `changed` as it is queued, the step
    /// written as it lands (`auto_landed`). A measure that fails is
    /// `refused` with its reason on stderr and in the status row, as a
    /// refused sidecar's is.
    fn auto(
        &mut self,
        index: usize,
        name: String,
        spot: Option<(u32, u32)>,
    ) -> Result<Outcome, ui::Error> {
        let roll = self.ui.roll().ok_or(ui::Error::NoRoll)?;
        let original = PathBuf::from(OsStr::from_bytes(roll)).join(&name);
        let request = match auto_request(&original) {
            Ok(request) => AutoRequest { spot, ..request },
            Err(why) => {
                note(&why);
                self.failed(
                    format_args!("auto of {name} refused"),
                    original.parent(),
                    &why,
                );
                return Err(ui::Error::Refused);
            }
        };
        if let Some(queue) = self.autos.as_mut() {
            queue.push(request);
            return Ok(Outcome::Changed);
        }
        match auto_measure(&request, None, threads()) {
            Ok((chosen, _)) => match self.write_auto(index, name.clone(), &request, chosen)? {
                (outcome, Landing::Superseded) => {
                    self.ui
                        .set_export(Some(format!("auto of {name} superseded")));
                    Ok(outcome)
                }
                (outcome, _) => Ok(outcome),
            },
            Err(why) => {
                note(&why);
                self.failed(
                    format_args!("auto of {name} failed"),
                    original.parent(),
                    &why,
                );
                Err(ui::Error::Refused)
            }
        }
    }

    /// Gives every pick of the roll, as the files flag them now, that sets
    /// neither exposure nor contrast its auto step, as `export_picks`
    /// exports them: the replay measures and writes them in turn within
    /// the request, `changed` with the batch's note set, `refused` when any
    /// failed (each reason on stderr); the window queues them to its pool
    /// behind any measure already asked for, `changed` as they are queued,
    /// the note counting them as they land (a pick kept, or whose sidecar
    /// the reader refuses, counted at once). `ignored` when the files hold
    /// no pick.
    fn auto_picks(&mut self) -> Result<Outcome, ui::Error> {
        let roll = self.ui.roll().ok_or(ui::Error::NoRoll)?;
        let roll = PathBuf::from(OsStr::from_bytes(roll));
        let picks = match read_picks(&roll) {
            Ok(picks) => picks,
            Err(why) => {
                self.refused("Picks not read", roll.parent(), &why);
                return Err(ui::Error::Refused);
            }
        };
        if picks.is_empty() {
            return Ok(Outcome::Ignored);
        }
        let deferred = self.autos.is_some();
        // A pick whose measure is out already is counted in the batch it
        // was queued with.
        let requests: Vec<(String, Result<Option<AutoRequest>, String>)> = picks
            .into_iter()
            .filter(|name| !(deferred && self.pending.contains(&roll.join(name))))
            .map(|name| {
                let request = auto_pick_request(&roll.join(&name));
                (name, request)
            })
            .collect();
        // Behind the roll's own batch still landing, the counts adding up.
        let mut batch = self
            .auto_batches
            .remove(&roll)
            .filter(|_| deferred)
            .unwrap_or_else(|| Batch {
                roll: roll.clone(),
                kind: BatchKind::Auto,
                ..Batch::default()
            });
        batch.total += requests.len();
        for (name, request) in requests {
            let request = match request {
                Ok(Some(request)) => request,
                Ok(None) => {
                    batch.done += 1;
                    batch.kept += 1;
                    continue;
                }
                Err(why) => {
                    note(&why);
                    batch.done += 1;
                    batch.failed += 1;
                    continue;
                }
            };
            if let Some(queue) = self.autos.as_mut() {
                self.pending.insert(request.path.clone());
                queue.push(request);
                continue;
            }
            batch.done += 1;
            let landing = self.measure_and_write(&name, &request);
            batch.count(landing);
        }
        self.ui.set_export(Some(batch.note()));
        if deferred {
            if !batch.finished() {
                self.auto_batches.insert(roll, batch);
            }
            return Ok(Outcome::Changed);
        }
        if batch.failed > 0 {
            return Err(ui::Error::Refused);
        }
        Ok(Outcome::Changed)
    }

    /// Measures `request` on the request and writes its step on the photo
    /// named `name`: the replay's path for one of the picks' batch.
    fn measure_and_write(&mut self, name: &str, request: &AutoRequest) -> Landing {
        match auto_measure(request, None, threads()) {
            Ok((chosen, _)) => self.land(name, request, Ok(chosen)),
            Err(why) => {
                note(&why);
                Landing::Failed
            }
        }
    }

    /// Writes a measure's step on the photo named `name` in the open roll,
    /// found by name since the model's indices may have moved since it was
    /// asked for, and says what came of it.
    fn land(&mut self, name: &str, request: &AutoRequest, result: Result<Auto, String>) -> Landing {
        let chosen = match result {
            Ok(chosen) => chosen,
            Err(_) => return Landing::Failed,
        };
        let Some(index) = self.ui.photos().iter().position(|photo| photo.name == name) else {
            note(&format!(
                "{}: not in the roll as it is open; auto not written",
                request.path.display()
            ));
            return Landing::Dropped;
        };
        // A write the file refuses is noted on stderr and settles the
        // model from the file, as any edit's.
        match self.write_auto(index, name.to_string(), request, chosen) {
            Ok((_, landing)) => landing,
            Err(_) => Landing::Refused,
        }
    }

    /// Writes a measure's step on the file of a roll the window no longer
    /// holds, as the verbs do: the model is another roll's.
    fn land_file(request: &AutoRequest, result: Result<Auto, String>) -> Landing {
        let chosen = match result {
            Ok(chosen) => chosen,
            Err(_) => return Landing::Failed,
        };
        write_auto_file(request, chosen).unwrap_or_else(|why| {
            note(&why);
            Landing::Refused
        })
    }

    /// Writes `chosen` as an auto step on the file as it is now, unless its
    /// history moved since `request` was read (an edit made meanwhile,
    /// which the step would shadow): then nothing is written and the file
    /// settles the model, as any edit's. The outcome, and whether the step
    /// was written, superseded, or is there already (`a` twice before the
    /// first landed: the same values, which no note should call
    /// superseded).
    fn write_auto(
        &mut self,
        index: usize,
        name: String,
        request: &AutoRequest,
        chosen: Auto,
    ) -> Result<(Outcome, Landing), ui::Error> {
        let mut landing = Landing::Written;
        let outcome = self.edit(index, name, |sidecar| {
            if !unmoved(sidecar.steps(), request) {
                landing = moved(sidecar, chosen);
                return Ok(());
            }
            sidecar.auto(chosen.exposure, chosen.contrast)
        })?;
        Ok((outcome, landing))
    }

    /// A measure the window's pool made for `request` landed: the step is
    /// written on the file as it is now, through the model when its roll
    /// is the open one (`land`) and through the file alone when it is not
    /// (`land_file`). One of the picks' batch is counted into its roll's
    /// batch, whose note is the status row's while that roll is held and
    /// stderr's once another is; one of its own is the row's note when it
    /// failed, was refused (a full history, say) or was superseded, its
    /// reason on stderr and leading the row, and silent when its roll is
    /// not held.
    fn auto_landed(&mut self, request: &AutoRequest, result: Result<Auto, String>) {
        let (Some(roll), Some(name)) = (
            request.path.parent(),
            request.path.file_name().and_then(OsStr::to_str),
        ) else {
            return;
        };
        let held = self
            .ui
            .roll()
            .is_some_and(|open| Path::new(OsStr::from_bytes(open)) == roll);
        if let (Err(why), true, false) = (&result, held, request.batch) {
            // The worker noted why.
            self.failed(format_args!("auto of {name} failed"), Some(roll), why);
            return;
        }
        let landing = if held {
            self.land(name, request, result)
        } else {
            Self::land_file(request, result)
        };
        if request.batch {
            self.pending.remove(&request.path);
            let Some(batch) = self.auto_batches.get_mut(roll) else {
                return;
            };
            batch.done += 1;
            batch.count(landing);
            let text = batch.note();
            if batch.finished() {
                self.auto_batches.remove(roll);
            }
            if held {
                self.ui.set_export(Some(text));
            } else {
                note(&text);
            }
            return;
        }
        if !held {
            return;
        }
        let word = match landing {
            // A measure that failed is said above.
            Landing::Written | Landing::Present | Landing::Dropped | Landing::Failed => return,
            Landing::Superseded => "superseded",
            // The edit said why.
            Landing::Refused => "refused",
        };
        self.ui.set_export(Some(format!("auto of {name} {word}")));
    }

    /// The export a window asks for: the sidecar as it is now, with the
    /// window's settings and the default look it holds now, so it
    /// exports what it shows.
    fn request(&self, path: &Path) -> Result<ExportRequest, String> {
        export_request(path, self.ui.settings(), self.ui.default_look())
    }

    /// Exports `name` through its sidecar as the file holds it now: the
    /// request is read here, on the dispatch, so a refused sidecar refuses
    /// the action; the export itself runs on the request when nothing
    /// defers it (the replay), or is queued for the window's pool. The
    /// status row's note says what came of it, and a failure is `refused`
    /// with its reason on stderr and leading the row.
    fn export(&mut self, name: String) -> Result<Outcome, ui::Error> {
        let roll = self.ui.roll().ok_or(ui::Error::NoRoll)?;
        let original = PathBuf::from(OsStr::from_bytes(roll)).join(&name);
        let request = match self.request(&original) {
            Ok(request) => request,
            Err(why) => {
                note(&why);
                self.failed(
                    format_args!("export of {name} refused"),
                    original.parent(),
                    &why,
                );
                return Err(ui::Error::Refused);
            }
        };
        match self.exports.as_mut() {
            Some(queue) => {
                queue.push(request);
                self.ui.set_export(Some(format!("exporting {name}")));
                Ok(Outcome::Changed)
            }
            None => match export_file(&request, None, threads()) {
                Ok(exported) => {
                    self.ui.set_export(Some(export_note(&exported.out)));
                    Ok(Outcome::Changed)
                }
                Err(why) => {
                    note(&why);
                    self.failed(
                        format_args!("export of {name} failed"),
                        original.parent(),
                        &why,
                    );
                    Err(ui::Error::Refused)
                }
            },
        }
    }

    /// Exports every pick of the roll, as the files flag them now, as the
    /// verb does with the model's settings: the replay runs them in turn
    /// within the request, `changed` with the batch's note set, `refused`
    /// when any failed (each reason on stderr); the window queues them to
    /// its pool behind any export already asked for, `changed` as they are
    /// queued, the note counting them as they land (a request the sidecar
    /// refuses counted at once). `ignored` when the files hold no pick.
    fn export_picks(&mut self) -> Result<Outcome, ui::Error> {
        let roll = self.ui.roll().ok_or(ui::Error::NoRoll)?;
        let roll = PathBuf::from(OsStr::from_bytes(roll));
        let picks = match read_picks(&roll) {
            Ok(picks) => picks,
            Err(why) => {
                self.refused("Picks not read", roll.parent(), &why);
                return Err(ui::Error::Refused);
            }
        };
        if picks.is_empty() {
            return Ok(Outcome::Ignored);
        }
        let settings = self.ui.settings();
        let default = self.ui.default_look().map(str::to_string);
        let requests = picks.iter().map(|name| {
            export_request(&roll.join(name), settings, default.as_deref()).map(|request| {
                ExportRequest {
                    batch: true,
                    ..request
                }
            })
        });
        match self.exports.as_mut() {
            Some(queue) => {
                // Behind the roll's own batch still landing, the counts
                // adding up; another roll's is left to finish on stderr.
                let mut batch = self
                    .batch
                    .take()
                    .filter(|batch| batch.roll == roll)
                    .unwrap_or_else(|| Batch {
                        roll: roll.clone(),
                        ..Batch::default()
                    });
                batch.total += picks.len();
                for request in requests {
                    match request {
                        Ok(request) => queue.push(request),
                        Err(why) => {
                            note(&why);
                            batch.done += 1;
                            batch.failed += 1;
                        }
                    }
                }
                self.ui.set_export(Some(batch.note()));
                if !batch.finished() {
                    self.batch = Some(batch);
                }
                Ok(Outcome::Changed)
            }
            None => {
                let mut batch = Batch {
                    roll: roll.clone(),
                    total: picks.len(),
                    ..Batch::default()
                };
                for request in requests {
                    batch.done += 1;
                    if let Err(why) =
                        request.and_then(|request| export_file(&request, None, threads()))
                    {
                        note(&why);
                        batch.failed += 1;
                    }
                }
                self.ui.set_export(Some(batch.note()));
                if batch.failed > 0 {
                    return Err(ui::Error::Refused);
                }
                Ok(Outcome::Changed)
            }
        }
    }

    /// Writes the export settings the dispatch asked for to the user's
    /// file and settles the model on them: `refused` with the reason on
    /// stderr and in the status row when the file cannot be written, the
    /// model as it was.
    fn save_settings(&mut self, settings: Settings) -> Result<Outcome, ui::Error> {
        if let Err(why) = write_settings(&settings) {
            let dir = config_dir().ok();
            self.refused("Settings not saved", dir.as_deref(), &why);
            return Err(ui::Error::Refused);
        }
        Ok(self.ui.set_settings(settings))
    }

    /// Fits a look to the camera's previews of the open roll, as the
    /// verb does, into the first free `camera-match` stem: the request
    /// is settled here, so a looks directory that cannot be made, or no
    /// free stem, is `refused` before anything is developed; the fit runs
    /// on the request, and the look is written, when nothing defers it
    /// (the replay), or is queued for the window's pool, `changed` as it
    /// is queued, the look written as it lands (`match_landed`). One at
    /// a time: `ignored` while the window's fit is out.
    fn match_look(&mut self) -> Result<Outcome, ui::Error> {
        if self.matching.is_some() {
            // Said on the row, which a roll opened meanwhile has cleared.
            self.ui
                .set_export(Some("a camera match is already running".to_string()));
            return Ok(Outcome::Ignored);
        }
        let roll = self.ui.roll().ok_or(ui::Error::NoRoll)?;
        let roll = PathBuf::from(OsStr::from_bytes(roll));
        let request = match looks_dir()
            .and_then(|dir| free_match_stem(&dir))
            .and_then(|stem| match_request(&roll, stem))
        {
            Ok(request) => request,
            Err(why) => {
                note(&why);
                self.match_failed(format_args!("camera match refused"), &roll, &why);
                return Err(ui::Error::Refused);
            }
        };
        if let Some(queue) = self.matches.as_mut() {
            let count = request.names.len();
            self.matching = Some(request.path.clone());
            queue.push(request);
            self.ui
                .set_export(Some(format!("matching the camera over {count} photos")));
            return Ok(Outcome::Changed);
        }
        let result = match_fit(&request, threads(), &|| false);
        if self.match_landed(&request, result) {
            Ok(Outcome::Changed)
        } else {
            Err(ui::Error::Refused)
        }
    }

    /// A camera match landed: the fitted look is written (never over a
    /// look there meanwhile) and the looks are reported again, so the
    /// palette and the look band list it; the status row says which stem
    /// it took, or that it failed and why, as stderr does. Whether it was
    /// written.
    fn match_landed(&mut self, request: &MatchRequest, result: Result<Fitted, String>) -> bool {
        if self.matching.as_ref() == Some(&request.path) {
            self.matching = None;
        }
        let written = result.and_then(|fitted| write_fitted(request, &fitted).map(|()| fitted));
        match written {
            Ok(fitted) => {
                self.ui.set_looks(look_stems());
                self.ui.set_export(Some(format!(
                    "fitted look {} from {} photos",
                    request.stem, fitted.photos
                )));
                true
            }
            Err(why) => {
                note(&why);
                self.match_failed(format_args!("camera match failed"), &request.roll, &why);
                false
            }
        }
    }

    /// `failed` for a camera match, whose reason is about the user's looks
    /// or about the roll.
    fn match_failed(&mut self, what: std::fmt::Arguments<'_>, roll: &Path, why: &str) {
        let own = config_dir().ok();
        let folder = own
            .as_deref()
            .filter(|own| Path::new(why).starts_with(own))
            .or_else(|| roll.parent());
        self.failed(what, folder, why);
    }

    /// Makes `stem` the user's default look, or with `None` clears it, as
    /// the `default-look` verb does, and settles the model: the window's
    /// previews and exports of a photo without a look take it from here
    /// on. A stem no look answers to, or a file that cannot be written,
    /// is `refused` with why on stderr and in the status row, the default
    /// in force kept. The status row names the default set, or says it was
    /// cleared.
    fn save_default_look(&mut self, stem: Option<String>) -> Result<Outcome, ui::Error> {
        let written =
            default_look_path().and_then(|path| write_default_look(&path, stem.as_deref()));
        if let Err(why) = written {
            let dir = config_dir().ok();
            self.refused("Default look not changed", dir.as_deref(), &why);
            return Err(ui::Error::Refused);
        }
        // The photo it was asked on already shows the look, so the row
        // is the one sign of a change that reaches every roll.
        self.ui.set_export(Some(match &stem {
            Some(stem) => format!("default look {stem}"),
            None => "default look cleared".to_string(),
        }));
        Ok(self.ui.set_default_look(stem))
    }

    /// Moves the roll's rejects into `rejected/` as the verb does, on the
    /// files as they are now, and takes the moved ones out of the model:
    /// `changed` when any moved (a reject added since the roll opened moves
    /// too, though the model never held it), `ignored` when the files hold
    /// no reject, and `refused`, with each reason on stderr, when one was
    /// kept or moved without its sidecar, the ones that moved taken out
    /// all the same. The status row says the first reason and how many
    /// more there are.
    fn delete_rejected(&mut self) -> Result<Outcome, ui::Error> {
        let roll = self.ui.roll().ok_or(ui::Error::NoRoll)?;
        let roll = PathBuf::from(OsStr::from_bytes(roll));
        let report = match move_rejects(&roll) {
            Ok(report) => report,
            Err(why) => {
                self.refused("Rejects not moved", Some(&roll), &why);
                return Err(ui::Error::Refused);
            }
        };
        let mut moved = Vec::new();
        let mut first = None;
        let mut more = 0usize;
        for rejected in report {
            // The verb's own line, so a kept photo, still whole in the
            // roll, is told apart from one split across the two folders.
            if !matches!(rejected.result, Move::Whole) {
                let line = rejected.result.line(&rejected.name);
                note(&line);
                match first {
                    None => first = Some(line),
                    Some(_) => more += 1,
                }
            }
            if rejected.result.moved() {
                moved.push(rejected.name);
            }
        }
        let changed = !moved.is_empty();
        self.ui.remove(&moved);
        if let Some(first) = first {
            let (before, after) = within(Some(&roll), &first);
            // The count first, since the row is cut at its end.
            if more == 0 {
                self.say(format_args!("Rejects not all moved: {before}{after}"));
            } else {
                self.say(format_args!(
                    "Rejects not all moved (first of {}): {before}{after}",
                    more + 1
                ));
            }
            return Err(ui::Error::Refused);
        }
        Ok(if changed {
            Outcome::Changed
        } else {
            Outcome::Ignored
        })
    }

    /// Applies one sidecar edit on the file as it holds it now, not the
    /// model's copy, so an edit made since the roll opened is kept, a
    /// sidecar that became malformed refuses the edit, and a mutation that
    /// leaves the file's value unchanged writes nothing (the flag or value
    /// the file already holds is `ignored`, or `changed` only if the file
    /// differed from the model's copy); an edit that would take the roll
    /// past its sidecar budget is refused before anything is written. The
    /// model is settled from what was written, or from the file when the
    /// write failed, which is `refused`. The status row says why any of
    /// these was refused.
    fn edit(
        &mut self,
        index: usize,
        name: String,
        mutate: impl FnOnce(&mut Sidecar) -> Result<(), library::Error>,
    ) -> Result<Outcome, ui::Error> {
        let roll = self.ui.roll().ok_or(ui::Error::NoRoll)?;
        let original = PathBuf::from(OsStr::from_bytes(roll)).join(&name);
        let refuse = |session: &mut Session, why: &str| {
            session.not_saved(&original, why);
            session
                .ui
                .settle(index, photo(name.clone(), load_sidecar(&original)));
            Err(ui::Error::Refused)
        };
        let mut sidecar = match read_sidecar(&original) {
            Ok(sidecar) => sidecar,
            Err(why) => return refuse(self, &why),
        };
        let before = sidecar.clone();
        if let Err(e) = mutate(&mut sidecar) {
            return refuse(self, &format!("{}: {e}", original.display()));
        }
        if sidecar == before {
            // The value the file already holds: nothing is written, and the
            // model takes the file's word (as the file is, so a photo with
            // no sidecar keeps none), a change only if the file differed
            // from the model's copy.
            let held = photo(name, load_sidecar(&original));
            return Ok(if self.ui.settle(index, held) {
                Outcome::Changed
            } else {
                Outcome::Ignored
            });
        }
        if !self.ui.fits(index, ui::sidecar_bytes(&sidecar)) {
            self.not_saved(
                &original,
                &format!("{}: {}", original.display(), ui::OVER_BUDGET),
            );
            return Err(ui::Error::Refused);
        }
        if let Err(why) = write_sidecar(&original, &sidecar) {
            return refuse(self, &why);
        }
        self.ui.settle(
            index,
            Photo {
                name,
                sidecar: Some(sidecar),
                error: None,
            },
        );
        Ok(Outcome::Changed)
    }

    /// Says why an edit of `original` was refused, as `refused` does.
    fn not_saved(&mut self, original: &Path, why: &str) {
        self.refused("Not saved", original.parent(), why);
    }

    /// Says what was refused and why, on stderr and in the status row,
    /// which leaves out the folder it is about: the row is short.
    fn refused(&mut self, what: &str, folder: Option<&Path>, why: &str) {
        note(why);
        let (before, after) = within(folder, why);
        self.say(format_args!("{what}: {before}{after}"));
    }

    /// Says that `what` came to nothing: with why, leading the status row
    /// as a refusal does, and in its note, which stays. The caller has
    /// said why on stderr.
    pub(crate) fn failed(
        &mut self,
        what: std::fmt::Arguments<'_>,
        folder: Option<&Path>,
        why: &str,
    ) {
        let (before, after) = within(folder, why);
        self.say(format_args!("{what}: {before}{after}"));
        let admission = td_alloc::Alloc::UNLIMITED;
        self.ui
            .set_export(td_alloc::format_in(&admission, what).ok());
    }

    /// Leads the status row with a refusal.
    fn say(&mut self, line: std::fmt::Arguments<'_>) {
        let admission = td_alloc::Alloc::UNLIMITED;
        // A line there is no memory for has been said on stderr.
        self.ui
            .set_refusal(td_alloc::format_in(&admission, line).ok());
    }
}

/// `why` with the first path in it given from inside `folder`, as what
/// comes before that path and the rest.
fn within<'a>(folder: Option<&Path>, why: &'a str) -> (&'a str, &'a str) {
    folder
        .and_then(Path::to_str)
        .filter(|folder| !folder.is_empty())
        .and_then(|folder| why.split_once(folder))
        .and_then(|(before, after)| Some((before, after.strip_prefix('/')?)))
        .unwrap_or(("", why))
}

impl driven::Controller for Session {
    type Error = ui::Error;

    fn bindings(&self) -> &'static [Binding] {
        ui::BINDINGS
    }

    fn action(&mut self, name: &str, arguments: &[&str]) -> Result<Outcome, ui::Error> {
        let (outcome, effects) = self.ui.action(name, arguments)?;
        let outcome = self.carry_out(effects, outcome)?;
        self.quit |= outcome == Outcome::Quit;
        Ok(outcome)
    }

    fn input(&mut self, input: Input<'_>) -> Result<Outcome, ui::Error> {
        let (outcome, effects) = self.ui.input(input)?;
        let outcome = self.carry_out(effects, outcome)?;
        self.quit |= outcome == Outcome::Quit;
        Ok(outcome)
    }

    fn state(&self, reply: driven::StateReply<'_>) -> Result<(), ui::Error> {
        Ok(reply.send(self.ui.state())?)
    }

    fn compose<R>(&self, view: impl FnOnce(&dyn Composition) -> R) -> Result<R, ui::Error> {
        Ok(view(&self.ui.scene()))
    }

    /// `photo N`: the Nth shown photo's facts. `wait-idle MS`: `idle` or
    /// `busy` as the adapter set it, for `MS` up to `MAX_WAIT_MS`; the
    /// window holds the request until one is true, the replay answers at
    /// once.
    fn request(
        &mut self,
        name: &str,
        arguments: &[&str],
        reply: driven::CustomReply<'_>,
    ) -> Result<(), ui::Error> {
        match (name, arguments) {
            ("photo", [position]) => {
                let position = usize::try_from(td_ui::control::decimal(position)?)
                    .map_err(|_| ui::Error::BadArgument)?;
                Ok(reply.send_fields(self.reply_reservations(), self.ui.photo(position)?)?)
            }
            ("wait-idle", [ms]) => {
                if td_ui::control::decimal(ms)? > ui::MAX_WAIT_MS {
                    return Err(ui::Error::BadArgument);
                }
                Ok(reply.send(
                    self.reply_reservations(),
                    if self.idle { "idle" } else { "busy" },
                )?)
            }
            _ => Err(td_ui::control::Error::Protocol.into()),
        }
    }
}

/// `--replay [--size WxH] [ROLL]`: the session on stdin and stdout.
fn replay(rest: &[OsString]) -> Result<(), String> {
    let mut size = None;
    let mut roll: Option<PathBuf> = None;
    let mut args = rest.iter();
    while let Some(arg) = args.next() {
        if arg == "--size" {
            let value = args
                .next()
                .and_then(|value| value.to_str())
                .ok_or("--size needs WxH")?;
            let (width, height) = value
                .split_once('x')
                .and_then(|(w, h)| Some((w.parse::<usize>().ok()?, h.parse::<usize>().ok()?)))
                .ok_or_else(|| format!("--size {value:?} is not WxH"))?;
            size = Some((width, height));
        } else if roll.is_none() && !arg.as_bytes().starts_with(b"--") {
            roll = Some(PathBuf::from(arg));
        } else {
            return Err(format!("unrecognized argument {arg:?}; see --help"));
        }
    }
    let (width, height) = size.unwrap_or((ui::DEFAULT_WIDTH, ui::DEFAULT_HEIGHT));
    let surface =
        Surface::new(width, height, Scale::default()).map_err(|e| format!("--size: {e}"))?;
    let mut session = Session::new(surface);
    if let Some(roll) = roll {
        session
            .open(roll.as_os_str().as_bytes())
            .map_err(|e| format!("{}: {e}", roll.display()))?;
    }
    let mut scratch = driven::Scratch::default();
    td_ui::replay::run_reusing(
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
        &mut Vec::new(),
        &mut String::new(),
        |bytes, reply| scratch.request_into(&mut session, bytes, reply),
    )
    .map_err(|e| e.to_string())
}

/// `--help actions`: the table an agent reads instead of guessing.
fn help_actions() -> Result<(), String> {
    write!(io::stdout().lock(), "{}", driven::help(ui::BINDINGS)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn cache_key_preserves_non_utf8_paths_and_little_endian_stamp_fields() {
        let stamp = Stamp {
            resolved: PathBuf::from(OsStr::from_bytes(b"/r/\xff")),
            len: 0x0102030405060708,
            secs: 0x1020304050607080,
            nanos: 0x12345678,
        };
        assert_eq!(cache_key(&stamp, 400).to_string(), "50439515426b165e-400");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn photo_reuses_reply_storage_for_long_and_empty_hex_fields() {
        let mut session = Session::new(Surface::new(800, 600, Scale::default()).unwrap());
        let name = "猫".repeat(80);
        let reason = "bad\tstep\n".repeat(8);
        session
            .ui
            .open(
                "roll",
                b"/r",
                vec![
                    Photo {
                        name: name.clone(),
                        error: Some(reason.clone()),
                        ..Photo::default()
                    },
                    Photo::default(),
                ],
            )
            .unwrap();
        let mut out = String::with_capacity(1024);
        let ptr = out.as_ptr();
        for (query, name, status, reason) in [
            ("1\t7\tphoto\t0", name.as_str(), "error", reason.as_str()),
            ("1\t7\tphoto\t1", "", "none", ""),
        ] {
            driven::request_into(&mut session, query.as_bytes(), &mut out);
            let name = td_ui::control::hex(name.as_bytes());
            let reason = td_ui::control::hex(reason.as_bytes());
            assert_eq!(
                out,
                format!("1\t7\tok\t{name}\t-\t-\t-\t-\t{status}\t{reason}\t-\t-\t-\t-\t-\t-\t-\t-")
            );
            assert_eq!(out.as_ptr(), ptr);
        }
    }

    #[test]
    #[allow(clippy::unwrap_used, clippy::panic)]
    fn state_refusal_preserves_storage_and_recovers() {
        let mut session = Session::new(Surface::new(800, 600, Scale::default()).unwrap());
        let expected = format!("1\t7\tok\t{}", session.ui.state());
        for attempts in 0..32 {
            let mut text = String::from("prefix");
            let result = driven::Controller::state(
                &session,
                driven::StateReply::new(7, &mut text, &td_alloc::Alloc::new(attempts)),
            );
            if result.is_ok() {
                assert!(attempts > 0);
                assert_eq!(text, format!("prefix{expected}"));
                assert_eq!(driven::request(&mut session, b"1\t7\tstate"), expected);
                return;
            }
            assert_eq!(
                result,
                Err(ui::Error::Transport(td_ui::control::Error::Limit))
            );
            assert_eq!(text, "prefix");
        }
        panic!("state never fit");
    }

    /// Spots pointed at one after another, each asked for before the
    /// last landed: each later one takes up the auto step the earlier
    /// wrote, so the last pointed at is kept as one step; an edit of
    /// another key made meanwhile still supersedes, and an auto step
    /// turned off is not taken up.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_last_spot_asked_for_takes_up_an_auto_step_written_meanwhile() {
        let temp = td_fs::TempDir::new("td-photo-spot-landed").unwrap();
        let path = temp.path().join("DSC_0001.NEF");
        let sidecar_text = || fs::read_to_string(temp.path().join("DSC_0001.NEF.edit")).unwrap();
        let request = |spot| AutoRequest {
            path: path.clone(),
            crop: None,
            steps: read_sidecar(&path).unwrap().steps().to_vec(),
            batch: false,
            spot: Some(spot),
        };
        let (cheek, forehead) = (request((4_000, 5_000)), request((4_000, 3_000)));
        let chosen = |exposure, contrast| Auto { exposure, contrast };
        assert_eq!(
            write_auto_file(&cheek, chosen(200, 50)).unwrap(),
            Landing::Written
        );
        assert_eq!(
            write_auto_file(&forehead, chosen(300, 40)).unwrap(),
            Landing::Written
        );
        assert_eq!(
            sidecar_text(),
            "td-photo edit 1\nexposure 3.00\ncontrast 0.40\nstep-1 on auto 3.00 0.40\n"
        );
        // Asked for, then an exposure set before it landed: superseded.
        let late = request((5_000, 5_000));
        let mut sidecar = read_sidecar(&path).unwrap();
        sidecar.set(Key::Exposure, Some("1.00")).unwrap();
        write_sidecar(&path, &sidecar).unwrap();
        let before = sidecar_text();
        assert_eq!(
            write_auto_file(&late, chosen(250, 45)).unwrap(),
            Landing::Superseded
        );
        assert_eq!(sidecar_text(), before);
        // An auto step written meanwhile and turned off is not taken up.
        let asked = request((5_000, 5_000));
        let mut sidecar = read_sidecar(&path).unwrap();
        sidecar.auto(120, 60).unwrap();
        let last = sidecar.steps().len() - 1;
        sidecar.toggle_step(last);
        write_sidecar(&path, &sidecar).unwrap();
        assert!(!unmoved(sidecar.steps(), &asked));
        assert!(unmoved(&asked.steps, &asked));
        // Auto's own measure keeps a history an auto step moved.
        let mut sidecar = read_sidecar(&path).unwrap();
        sidecar.toggle_step(last);
        assert!(unmoved(sidecar.steps(), &asked));
        let plain = AutoRequest {
            spot: None,
            ..asked.clone()
        };
        assert!(!unmoved(sidecar.steps(), &plain));
    }

    /// A session over a roll of one photo, in `temp`.
    #[allow(clippy::unwrap_used)]
    fn one_photo(temp: &td_fs::TempDir) -> (Session, PathBuf) {
        let path = temp.path().join("DSC_0001.NEF");
        fs::write(&path, "nef").unwrap();
        let mut session = Session::new(Surface::new(800, 600, Scale::default()).unwrap());
        session.open(temp.path().as_os_str().as_bytes()).unwrap();
        (session, path)
    }

    /// Every edit the disk refuses is said first in the status row, with
    /// the file in the way by name, on a new generation, so the window
    /// draws it although no photo changed; the next key or press takes it
    /// away, and the file stays.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_refused_edit_is_said_in_the_status_row_until_the_next_key_or_press() {
        use driven::Controller;
        let temp = td_fs::TempDir::new("td-photo-refused").unwrap();
        let (mut session, path) = one_photo(&temp);
        session.action("develop", &[]).unwrap();
        session.action("exposure", &["1.00"]).unwrap();
        let sidecar = sidecar_path(&path);
        let held = fs::read_to_string(&sidecar).unwrap();
        let left = temp.path().join("DSC_0001.NEF.edit.tmp");
        fs::write(&left, "left over").unwrap();
        let plain = session.ui.scene().status_line();
        let edits: &[(&str, &[&str])] = &[
            ("pick", &[]),
            ("contrast", &["0.50"]),
            ("step-toggle", &[]),
            ("step-delete", &[]),
            ("undo", &[]),
            ("reset", &[]),
        ];
        for (name, arguments) in edits {
            let before = session.ui.generation();
            assert_eq!(
                session.action(name, arguments),
                Err(ui::Error::Refused),
                "{name}"
            );
            assert!(session.ui.generation() > before, "{name} is drawn");
            let line = session.ui.scene().status_line();
            assert!(
                line.starts_with("Not saved: DSC_0001.NEF.edit.tmp: File exists"),
                "{name}: {line}"
            );
            assert!(line.ends_with(&plain), "{name}: {line}");
            let before = session.ui.generation();
            let next = if *name == "undo" {
                Input::Pointer {
                    phase: driven::PointerPhase::Press,
                    x: 799,
                    y: 599,
                }
            } else {
                Input::Key { chord: "F12" }
            };
            assert_eq!(session.input(next), Ok(Outcome::Ignored), "{name}");
            assert!(session.ui.generation() > before, "{name} is drawn over");
            assert_eq!(session.ui.scene().status_line(), plain, "{name}");
        }
        assert_eq!(fs::read_to_string(&sidecar).unwrap(), held);
        assert_eq!(fs::read_to_string(&left).unwrap(), "left over");

        // A motion or a release is no one going on.
        assert!(session.action("pick", &[]).is_err());
        for phase in [driven::PointerPhase::Move, driven::PointerPhase::Release] {
            session.input(Input::Pointer { phase, x: 1, y: 1 }).unwrap();
            let line = session.ui.scene().status_line();
            assert!(line.starts_with("Not saved: "), "{line}");
        }
        // An edit that is saved leaves none.
        fs::remove_file(&left).unwrap();
        session.action("pick", &[]).unwrap();
        let line = session.ui.scene().status_line();
        assert!(!line.contains("Not saved"), "{line}");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_folder_that_cannot_be_written_is_said_in_the_status_row() {
        use driven::Controller;
        let temp = td_fs::TempDir::new("td-photo-read-only").unwrap();
        let (mut session, _) = one_photo(&temp);
        let mode = |mode| fs::set_permissions(temp.path(), fs::Permissions::from_mode(mode));
        mode(0o500).unwrap();
        let probe = temp.path().join("probe");
        if fs::write(&probe, "").is_ok() {
            note("skipped: this account writes to a read-only folder");
            mode(0o700).unwrap();
            return;
        }
        let picked = session.input(Input::Key { chord: "p" });
        mode(0o700).unwrap();
        assert_eq!(picked, Err(ui::Error::Refused));
        let line = session.ui.scene().status_line();
        assert!(
            line.starts_with("Not saved: DSC_0001.NEF.edit.tmp: Permission denied"),
            "{line}"
        );
    }

    /// What `session` answers `action` with, and its status row then.
    fn refused_row(session: &mut Session, action: &str) -> String {
        use driven::Controller;
        let answer = session.action(action, &[]);
        assert_eq!(answer, Err(ui::Error::Refused), "{action}");
        session.ui.scene().status_line()
    }

    /// Auto and an export that come to nothing lead the row with why,
    /// asked or landed, and leave a note once the next key takes that.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn auto_and_an_export_say_in_the_status_row_why_they_failed() {
        use driven::Controller;
        let temp = td_fs::TempDir::new("td-photo-auto-refused").unwrap();
        let (mut session, path) = one_photo(&temp);
        let request = auto_request(&path).unwrap();
        session.action("develop", &[]).unwrap();
        for (action, what) in [("auto", "auto of"), ("export", "export of")] {
            // The file is no photo.
            let line = refused_row(&mut session, action);
            let failed = format!("{what} DSC_0001.NEF failed");
            assert!(
                line.starts_with(&format!("{failed}: DSC_0001.NEF: ")),
                "{line}"
            );
            assert_eq!(line.matches(&failed).count(), 1, "{line}");
            session.input(Input::Key { chord: "F12" }).unwrap();
            let line = session.ui.scene().status_line();
            assert!(!line.starts_with(what), "{line}");
            assert!(line.ends_with(&format!(" | {failed}")), "{line}");
        }
        fs::write(sidecar_path(&path), "td-photo edit 1\nflag maybe\n").unwrap();
        for (action, what) in [("auto", "auto of"), ("export", "export of")] {
            let line = refused_row(&mut session, action);
            let refused = format!("{what} DSC_0001.NEF refused: DSC_0001.NEF.edit: ");
            assert!(line.starts_with(&refused), "{line}");
        }
        // As the window's pool lands one.
        session.ui.set_refusal(None);
        let why = format!("{}: no frame", path.display());
        session.auto_landed(&request, Err(why));
        let line = session.ui.scene().status_line();
        assert!(
            line.starts_with("auto of DSC_0001.NEF failed: DSC_0001.NEF: no frame | "),
            "{line}"
        );
    }

    /// A roll whose folder is gone says so when its picks are asked for.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn picks_that_cannot_be_read_are_said_in_the_status_row() {
        let temp = td_fs::TempDir::new("td-photo-roll-gone").unwrap();
        let roll = temp.path().join("roll");
        fs::create_dir(&roll).unwrap();
        let mut session = Session::new(Surface::new(800, 600, Scale::default()).unwrap());
        session.open(roll.as_os_str().as_bytes()).unwrap();
        fs::remove_dir(&roll).unwrap();
        for action in ["auto-picks", "export-picks"] {
            let line = refused_row(&mut session, action);
            let gone = "Picks not read: roll: No such file or directory";
            assert!(line.starts_with(gone), "{action}: {line}");
            session.ui.set_refusal(None);
        }
    }

    /// A roll that does not open is said with none open, over the roll
    /// that stays, and in a chooser left open; the next key or a roll that
    /// opens takes it away.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_roll_that_does_not_open_is_said_in_the_status_row() {
        use driven::Controller;
        let temp = td_fs::TempDir::new("td-photo-not-opened").unwrap();
        let hex = |name: &str| {
            let path = temp.path().join(name);
            td_ui::control::hex(path.as_os_str().as_bytes())
        };
        let said = "Not opened: gone: No such file or directory";
        let mut session = Session::new(Surface::new(800, 600, Scale::default()).unwrap());
        assert_eq!(
            session.action("open", &[&hex("gone")]),
            Err(ui::Error::Refused)
        );
        let line = session.ui.scene().status_line();
        assert!(line.starts_with(said), "{line}");
        assert!(line.ends_with(" | No roll open"), "{line}");
        session.input(Input::Key { chord: "F12" }).unwrap();
        assert_eq!(session.ui.scene().status_line(), "No roll open");

        fs::create_dir(temp.path().join("roll")).unwrap();
        session.action("open", &[&hex("roll")]).unwrap();
        let plain = session.ui.scene().status_line();
        let before = session.ui.generation();
        assert!(session.action("open", &[&hex("gone")]).is_err());
        assert!(session.ui.generation() > before);
        let line = session.ui.scene().status_line();
        assert!(line.starts_with(said) && line.ends_with(&plain), "{line}");
        session.action("open", &[&hex("roll")]).unwrap();
        assert_eq!(session.ui.scene().status_line(), plain);

        session.action("choose", &[]).unwrap();
        assert!(session.action("open", &[&hex("gone")]).is_err());
        let (_, _, text) = driven::text(&session.ui.scene()).unwrap();
        assert!(text.contains("gone: No such file or directory"), "{text}");
    }

    /// The first reject that stays, or moves without its sidecar, is said
    /// with how many there are; the ones that moved are gone all the same.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn rejects_that_stay_are_said_in_the_status_row() {
        use driven::Controller;
        let temp = td_fs::TempDir::new("td-photo-rejects-stay").unwrap();
        let rejected = temp.path().join("rejected");
        fs::create_dir(&rejected).unwrap();
        for n in 1..=3 {
            let name = format!("DSC_000{n}.NEF");
            fs::write(temp.path().join(&name), "nef").unwrap();
            let sidecar = temp.path().join(library::sidecar_name(&name));
            fs::write(sidecar, "td-photo edit 1\nflag reject\n").unwrap();
            if n != 2 {
                fs::write(rejected.join(&name), "taken").unwrap();
            }
        }
        let mut session = Session::new(Surface::new(800, 600, Scale::default()).unwrap());
        session.open(temp.path().as_os_str().as_bytes()).unwrap();
        let key = Input::Key { chord: "Delete" };
        assert_eq!(session.input(key), Err(ui::Error::Refused));
        assert_eq!(session.ui.photos().len(), 2);
        let line = session.ui.scene().status_line();
        let kept = "kept DSC_0001.NEF: rejected/DSC_0001.NEF: already exists | ";
        let said = format!("Rejects not all moved (first of 2): {kept}");
        assert!(line.starts_with(&said), "{line}");
        fs::remove_file(rejected.join("DSC_0003.NEF")).unwrap();
        let key = Input::Key { chord: "Delete" };
        assert_eq!(session.input(key), Err(ui::Error::Refused));
        let line = session.ui.scene().status_line();
        let said = format!("Rejects not all moved: {kept}");
        assert!(line.starts_with(&said), "{line}");

        // Nowhere to move them to.
        fs::remove_dir_all(&rejected).unwrap();
        fs::write(&rejected, "a file").unwrap();
        let key = Input::Key { chord: "Delete" };
        assert_eq!(session.input(key), Err(ui::Error::Refused));
        let line = session.ui.scene().status_line();
        assert!(line.starts_with("Rejects not moved: rejected"), "{line}");
    }

    /// The batch's note names the pick being written while any is
    /// outstanding, then counts what landed and what failed.
    #[test]
    fn the_batch_note_counts_as_the_picks_land() {
        let mut batch = Batch {
            total: 3,
            ..Batch::default()
        };
        assert!(!batch.finished());
        assert_eq!(batch.note(), "exporting pick 1 of 3");
        batch.done = 2;
        batch.failed = 1;
        assert_eq!(batch.note(), "exporting pick 3 of 3");
        batch.done = 3;
        assert!(batch.finished());
        assert_eq!(batch.note(), "exported 2 of 3 picks, 1 failed");
        batch.failed = 0;
        assert_eq!(batch.note(), "exported 3 of 3 picks");
        let none = Batch::default();
        assert!(none.finished());
        assert_eq!(none.note(), "exported 0 of 0 picks");
        let mut auto = Batch {
            kind: BatchKind::Auto,
            total: 4,
            done: 1,
            kept: 1,
            ..Batch::default()
        };
        assert_eq!(auto.note(), "measuring pick 2 of 4");
        auto.done = 4;
        auto.failed = 1;
        assert_eq!(auto.note(), "auto on 2 of 4 picks, 1 kept, 1 failed");
    }

    /// The window's camera match: one at a time, a second `ignored` with a
    /// note; the guard cleared and the row noted whether the fit failed
    /// or landed, the look written at the request's path and never over
    /// a look there.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_landed_camera_match_writes_its_look_or_says_why_not() {
        let temp = td_fs::TempDir::new("td-photo-match-landed").unwrap();
        let mut session = Session::new(Surface::new(800, 600, Scale::default()).unwrap());
        let request = MatchRequest {
            roll: temp.path().to_path_buf(),
            names: Vec::new(),
            stem: "camera-match".to_string(),
            path: temp.path().join("camera-match.look"),
        };
        session.matches = Some(Vec::new());
        session.matching = Some(request.path.clone());
        assert_eq!(session.match_look().unwrap(), Outcome::Ignored);
        assert_eq!(
            session.ui.export_note(),
            Some("a camera match is already running")
        );
        let why = format!("{}: no photo to match", request.roll.display());
        assert!(!session.match_landed(&request, Err(why)));
        assert_eq!(session.matching, None);
        assert_eq!(session.ui.export_note(), Some("camera match failed"));
        let line = session.ui.scene().status_line();
        let roll = request.roll.file_name().unwrap().to_str().unwrap();
        let said = format!("camera match failed: {roll}: no photo to match | ");
        assert!(line.starts_with(&said), "{line}");
        let fitted = Fitted {
            text: "td-photo look 1\nname Camera match\nsaturation 1.20\n".to_string(),
            photos: 2,
            points: 3,
            saturation: 1.2,
        };
        session.matching = Some(request.path.clone());
        assert!(session.match_landed(&request, Ok(fitted.clone())));
        assert_eq!(session.matching, None);
        assert_eq!(fs::read_to_string(&request.path).unwrap(), fitted.text);
        assert_eq!(
            session.ui.export_note(),
            Some("fitted look camera-match from 2 photos")
        );
        // A look there meanwhile is never written over.
        let other = Fitted {
            text: "td-photo look 1\nname Other\n".to_string(),
            ..fitted.clone()
        };
        assert!(!session.match_landed(&request, Ok(other)));
        assert_eq!(fs::read_to_string(&request.path).unwrap(), fitted.text);
    }

    /// The window exports with the default it read at open and shows,
    /// not the file's as it is at the export.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_windows_export_takes_the_default_it_shows() {
        let temp = td_fs::TempDir::new("td-photo-window-default").unwrap();
        let roll = temp.path().join("roll");
        fs::create_dir_all(&roll).unwrap();
        let photo = roll.join("DSC_0001.NEF");
        fs::write(&photo, "DSC_0001.NEF").unwrap();
        fs::write(
            roll.join("DSC_0001.NEF.edit"),
            "td-photo edit 1\nflag pick\n",
        )
        .unwrap();
        let mut session = Session::new(Surface::new(800, 600, Scale::default()).unwrap());
        session.ui.set_default_look(None);
        assert_eq!(session.request(&photo).unwrap().look, None);
        session.ui.set_default_look(Some("mono".to_string()));
        assert_eq!(
            session.request(&photo).unwrap().look.as_deref(),
            Some("mono")
        );
        fs::write(
            roll.join("DSC_0001.NEF.edit"),
            "td-photo edit 1\nflag pick\nlook none\n",
        )
        .unwrap();
        assert_eq!(session.request(&photo).unwrap().look, None);
    }

    /// The window's picks' auto: the picks that set neither key queued,
    /// the others kept and counted at once, each landing counted into the
    /// batch's note, and the batch let go once all have landed.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_picks_auto_counts_as_the_measures_land() {
        let roll = std::env::temp_dir().join(format!("td-photo-picks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&roll);
        fs::create_dir_all(&roll).unwrap();
        for name in ["DSC_0001.NEF", "DSC_0002.NEF", "DSC_0003.NEF"] {
            fs::write(roll.join(name), name).unwrap();
        }
        let pick = "td-photo edit 1\nflag pick\n";
        fs::write(roll.join("DSC_0001.NEF.edit"), pick).unwrap();
        fs::write(
            roll.join("DSC_0002.NEF.edit"),
            "td-photo edit 1\nflag pick\nexposure 0.33\n",
        )
        .unwrap();
        let mut session = Session::new(Surface::new(800, 600, Scale::default()).unwrap());
        session.autos = Some(Vec::new());
        session.open(roll.as_os_str().as_bytes()).unwrap();
        assert_eq!(session.auto_picks(), Ok(Outcome::Changed));
        let queued = session.autos.replace(Vec::new()).unwrap();
        assert_eq!(queued.len(), 1);
        let request = &queued[0];
        assert!(request.batch);
        assert!(request.path.ends_with("DSC_0001.NEF"));
        assert_eq!(session.ui.export_note(), Some("measuring pick 2 of 2"));
        // Asked for again while its measure is out: not queued or counted
        // again; the kept pick is counted again, as each run counts it.
        assert_eq!(session.auto_picks(), Ok(Outcome::Changed));
        assert!(session.autos.as_ref().unwrap().is_empty());
        assert_eq!(session.ui.export_note(), Some("measuring pick 3 of 3"));
        let chosen = Auto {
            exposure: 112,
            contrast: 60,
        };
        session.auto_landed(request, Ok(chosen));
        assert_eq!(
            session.ui.export_note(),
            Some("auto on 1 of 3 picks, 2 kept")
        );
        assert!(session.auto_batches.is_empty());
        assert!(fs::read_to_string(roll.join("DSC_0001.NEF.edit"))
            .unwrap()
            .ends_with("step-1 on auto 1.12 0.60\n"));
        // Again: both are kept now, the batch finished as it is asked for.
        assert_eq!(session.auto_picks(), Ok(Outcome::Changed));
        assert!(session.autos.as_ref().unwrap().is_empty());
        assert_eq!(
            session.ui.export_note(),
            Some("auto on 0 of 2 picks, 2 kept")
        );
        // A failed measure is counted failed.
        fs::write(roll.join("DSC_0001.NEF.edit"), pick).unwrap();
        assert_eq!(session.auto_picks(), Ok(Outcome::Changed));
        let queued = session.autos.replace(Vec::new()).unwrap();
        session.auto_landed(&queued[0], Err("why".to_string()));
        assert_eq!(
            session.ui.export_note(),
            Some("auto on 0 of 2 picks, 1 kept, 1 failed")
        );
        // A roll with no pick asks for nothing.
        for name in ["DSC_0001.NEF", "DSC_0002.NEF"] {
            fs::write(roll.join(library::sidecar_name(name)), "td-photo edit 1\n").unwrap();
        }
        session.open(roll.as_os_str().as_bytes()).unwrap();
        session.ui.set_export(None);
        assert_eq!(session.auto_picks(), Ok(Outcome::Ignored));
        assert!(session.autos.as_ref().unwrap().is_empty());
        assert_eq!(session.ui.export_note(), None);
        let _ = fs::remove_dir_all(&roll);
    }

    /// A measure that lands writes its step on the photo by name; one that
    /// failed, or whose step the file refuses, is the status row's note;
    /// one whose photo's history moved since it was asked for writes
    /// nothing, superseded; one of another roll is dropped with the files
    /// untouched.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_landed_measure_writes_its_step_or_says_why_not() {
        let roll = std::env::temp_dir().join(format!("td-photo-landed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&roll);
        fs::create_dir_all(&roll).unwrap();
        for name in ["DSC_0001.NEF", "DSC_0002.NEF"] {
            fs::write(roll.join(name), name).unwrap();
        }
        // A full history with no step to give up: the step is refused.
        let mut full = String::from("td-photo edit 1\n");
        for n in 1..=library::MAX_STEPS {
            full.push_str(&format!("step-{n} on newer mono\n"));
        }
        fs::write(roll.join("DSC_0002.NEF.edit"), &full).unwrap();
        let mut session = Session::new(Surface::new(800, 600, Scale::default()).unwrap());
        session.open(roll.as_os_str().as_bytes()).unwrap();
        let chosen = Auto {
            exposure: 112,
            contrast: 60,
        };
        let request = |name: &str| auto_request(&roll.join(name)).unwrap();
        let first = request("DSC_0001.NEF");
        session.auto_landed(&first, Ok(chosen));
        let written = "td-photo edit 1\nexposure 1.12\ncontrast 0.60\nstep-1 on auto 1.12 0.60\n";
        assert_eq!(
            fs::read_to_string(roll.join("DSC_0001.NEF.edit")).unwrap(),
            written
        );
        assert_eq!(session.ui.export_note(), None);
        session.auto_landed(&request("DSC_0002.NEF"), Ok(chosen));
        assert_eq!(
            fs::read_to_string(roll.join("DSC_0002.NEF.edit")).unwrap(),
            full
        );
        assert_eq!(
            session.ui.export_note(),
            Some("auto of DSC_0002.NEF refused")
        );
        session.auto_landed(&first, Err("why".to_string()));
        assert_eq!(
            session.ui.export_note(),
            Some("auto of DSC_0001.NEF failed")
        );
        // Asked for before the step above was written, with its values:
        // the step is there, nothing is written and nothing noted.
        session.ui.set_export(None);
        session.auto_landed(&first, Ok(chosen));
        assert_eq!(
            fs::read_to_string(roll.join("DSC_0001.NEF.edit")).unwrap(),
            written
        );
        assert_eq!(session.ui.export_note(), None);
        // With one of the values there and not the other: superseded.
        for (exposure, contrast) in [(112, 70), (50, 60)] {
            session.auto_landed(&first, Ok(Auto { exposure, contrast }));
            assert_eq!(
                session.ui.export_note(),
                Some("auto of DSC_0001.NEF superseded")
            );
            session.ui.set_export(None);
        }
        // With others: the history moved, so the measure is superseded and
        // nothing is written.
        let later = Auto {
            exposure: 50,
            contrast: 40,
        };
        session.auto_landed(&first, Ok(later));
        assert_eq!(
            fs::read_to_string(roll.join("DSC_0001.NEF.edit")).unwrap(),
            written
        );
        assert_eq!(
            session.ui.export_note(),
            Some("auto of DSC_0001.NEF superseded")
        );
        // Another roll's photo of the same name is another photo: its step
        // is written on its own file, and the row's note is the open roll's.
        let elsewhere = roll.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("DSC_0001.NEF"), "DSC_0001.NEF").unwrap();
        let other = auto_request(&elsewhere.join("DSC_0001.NEF")).unwrap();
        session.auto_landed(&other, Err("why".to_string()));
        session.auto_landed(&other, Ok(later));
        assert_eq!(
            fs::read_to_string(roll.join("DSC_0001.NEF.edit")).unwrap(),
            written
        );
        assert!(fs::read_to_string(elsewhere.join("DSC_0001.NEF.edit"))
            .unwrap()
            .ends_with("step-1 on auto 0.50 0.40\n"));
        assert_eq!(
            session.ui.export_note(),
            Some("auto of DSC_0001.NEF superseded")
        );
        let _ = fs::remove_dir_all(&roll);
    }

    /// Each roll's picks' batch counts its own landings: superseded by an
    /// edit as kept, a pick not in the roll as opened as failed, a full
    /// history as failed. A roll opened meanwhile leaves the batch landing
    /// on its files, counted on, and a batch asked for there is its own.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn each_rolls_batch_counts_its_own_landings() {
        let base = std::env::temp_dir().join(format!("td-photo-batches-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (first, second) = (base.join("first"), base.join("second"));
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let pick = "td-photo edit 1\nflag pick\n";
        for name in ["DSC_0001.NEF", "DSC_0002.NEF", "DSC_0003.NEF"] {
            fs::write(first.join(name), name).unwrap();
            fs::write(first.join(library::sidecar_name(name)), pick).unwrap();
        }
        // A pick with a full history: its step is refused.
        let mut full = String::from(pick);
        for n in 1..=library::MAX_STEPS {
            full.push_str(&format!("step-{n} on newer mono\n"));
        }
        fs::write(second.join("DSC_0001.NEF"), "DSC_0001.NEF").unwrap();
        fs::write(second.join("DSC_0001.NEF.edit"), &full).unwrap();
        let mut session = Session::new(Surface::new(800, 600, Scale::default()).unwrap());
        session.autos = Some(Vec::new());
        session.open(first.as_os_str().as_bytes()).unwrap();
        // A pick the roll did not hold as it opened.
        fs::write(first.join("DSC_0004.NEF"), "DSC_0004.NEF").unwrap();
        fs::write(first.join("DSC_0004.NEF.edit"), pick).unwrap();
        assert_eq!(session.auto_picks(), Ok(Outcome::Changed));
        let queued = session.autos.replace(Vec::new()).unwrap();
        assert_eq!(queued.len(), 4);
        let chosen = Auto {
            exposure: 112,
            contrast: 60,
        };
        let moved = "td-photo edit 1\nflag pick\nexposure 0.50\nstep-1 on exposure 0.50\n";
        // Superseded by a hand edit: kept.
        fs::write(first.join("DSC_0001.NEF.edit"), moved).unwrap();
        session.auto_landed(&queued[0], Ok(chosen));
        assert_eq!(
            fs::read_to_string(first.join("DSC_0001.NEF.edit")).unwrap(),
            moved
        );
        assert_eq!(session.ui.export_note(), Some("measuring pick 2 of 4"));
        // Not in the roll as it opened: dropped, failed.
        session.auto_landed(&queued[3], Ok(chosen));
        assert_eq!(
            fs::read_to_string(first.join("DSC_0004.NEF.edit")).unwrap(),
            pick
        );
        assert_eq!(session.ui.export_note(), Some("measuring pick 3 of 4"));
        // Another roll opened and its picks asked for: the first's batch
        // goes on, the second's is its own.
        session.open(second.as_os_str().as_bytes()).unwrap();
        assert_eq!(session.auto_picks(), Ok(Outcome::Changed));
        let later = session.autos.replace(Vec::new()).unwrap();
        assert_eq!(later.len(), 1);
        assert_eq!(session.ui.export_note(), Some("measuring pick 1 of 1"));
        // The full history's step refused: failed, on the row, and counted
        // into the second roll's batch alone.
        session.auto_landed(&later[0], Ok(chosen));
        assert_eq!(
            fs::read_to_string(second.join("DSC_0001.NEF.edit")).unwrap(),
            full
        );
        assert_eq!(
            session.ui.export_note(),
            Some("auto on 0 of 1 picks, 1 failed")
        );
        assert!(!session.auto_batches.contains_key(&second));
        // The first roll's land on its files, the row the open roll's: the
        // values there already (written meanwhile) kept.
        let present =
            "td-photo edit 1\nflag pick\nexposure 1.12\ncontrast 0.60\nstep-1 on auto 1.12 0.60\n";
        fs::write(first.join("DSC_0002.NEF.edit"), present).unwrap();
        session.auto_landed(&queued[1], Ok(chosen));
        assert_eq!(
            fs::read_to_string(first.join("DSC_0002.NEF.edit")).unwrap(),
            present
        );
        assert_eq!(
            session
                .auto_batches
                .get(&first)
                .map(|b| (b.done, b.kept, b.failed)),
            Some((3, 2, 1))
        );
        session.auto_landed(&queued[2], Ok(chosen));
        assert!(fs::read_to_string(first.join("DSC_0003.NEF.edit"))
            .unwrap()
            .ends_with("step-1 on auto 1.12 0.60\n"));
        assert_eq!(
            session.ui.export_note(),
            Some("auto on 0 of 1 picks, 1 failed")
        );
        assert!(session.auto_batches.is_empty());
        assert!(session.pending.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    /// A reject whose sidecar cannot follow its original is reported as
    /// moved without it, and the next reject still moves.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_sidecar_that_cannot_follow_is_reported_and_the_rest_go_on() {
        let roll = std::env::temp_dir().join(format!("td-photo-split-{}", std::process::id()));
        let _ = fs::remove_dir_all(&roll);
        fs::create_dir_all(&roll).unwrap();
        for name in ["DSC_0001.NEF", "DSC_0002.NEF"] {
            fs::write(roll.join(name), name).unwrap();
            fs::write(
                roll.join(library::sidecar_name(name)),
                "td-photo edit 1\nflag reject\n",
            )
            .unwrap();
        }
        let mut mover = |from: &Path, to: &Path| -> io::Result<()> {
            if from.ends_with("DSC_0001.NEF.edit") {
                return Err(io::Error::other("the sidecar's move refused"));
            }
            move_file(from, to)
        };
        let report = move_rejects_with(&roll, &mut mover).unwrap();
        let lines: Vec<String> = report.iter().map(|r| r.result.line(&r.name)).collect();
        assert!(
            lines[0].starts_with("moved DSC_0001.NEF without its sidecar: ")
                && lines[0].contains("the sidecar's move refused")
                && lines[0].ends_with(&format!(
                    "; the original is at {}",
                    roll.join("rejected/DSC_0001.NEF").display()
                )),
            "{}",
            lines[0]
        );
        assert_eq!(lines[1], "moved DSC_0002.NEF");
        assert!(report.iter().all(|r| r.result.moved()));
        // The first original moved, its sidecar stayed; the second pair
        // moved whole.
        assert!(roll.join("rejected/DSC_0001.NEF").is_file());
        assert!(!roll.join("DSC_0001.NEF").exists());
        assert!(roll.join("DSC_0001.NEF.edit").is_file());
        assert!(!roll.join("rejected/DSC_0001.NEF.edit").exists());
        assert!(roll.join("rejected/DSC_0002.NEF").is_file());
        assert!(roll.join("rejected/DSC_0002.NEF.edit").is_file());
        assert!(!roll.join("DSC_0002.NEF").exists());
        // The real mover refuses a taken name without touching either side.
        fs::write(roll.join("DSC_0003.NEF"), b"3").unwrap();
        let taken = roll.join("rejected/DSC_0003.NEF");
        fs::write(&taken, b"taken").unwrap();
        let e = move_file(&roll.join("DSC_0003.NEF"), &taken).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&taken).unwrap(), b"taken");
        assert_eq!(fs::read(roll.join("DSC_0003.NEF")).unwrap(), b"3");
        // A move interrupted after the link, the file under both names, is
        // finished: the old name dropped, nothing replaced.
        fs::write(roll.join("DSC_0004.NEF"), b"4").unwrap();
        fs::hard_link(
            roll.join("DSC_0004.NEF"),
            roll.join("rejected/DSC_0004.NEF"),
        )
        .unwrap();
        assert!(same_file(
            &roll.join("DSC_0004.NEF"),
            &roll.join("rejected/DSC_0004.NEF")
        ));
        assert!(!same_file(&roll.join("DSC_0003.NEF"), &taken));
        assert!(linked_twice(&roll.join("rejected/DSC_0004.NEF")));
        assert!(!linked_twice(&taken));
        move_file(
            &roll.join("DSC_0004.NEF"),
            &roll.join("rejected/DSC_0004.NEF"),
        )
        .unwrap();
        assert!(!roll.join("DSC_0004.NEF").exists());
        assert_eq!(fs::read(roll.join("rejected/DSC_0004.NEF")).unwrap(), b"4");
        // The roll under its own folder's name is refused before anything
        // moves: `.` is the roll itself, as a bind mount there would be.
        assert!(own_folder(&roll, ".")
            .unwrap_err()
            .ends_with("is the roll itself"));
        assert!(own_folder(&roll, "rejected").is_ok());
        let _ = fs::remove_dir_all(&roll);
    }

    /// No count of earlier files refuses an export or a fit.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn taken_names_never_end_the_search_for_a_free_one() {
        let dir = td_fs::TempDir::new("td-photo-names").unwrap();
        let made = dir.join("made.tmp");
        fs::write(&made, b"new").unwrap();
        let plain = publish_named(&made, &dir, "DSC", "jpg").unwrap();
        assert_eq!(plain, dir.join("DSC.jpg"));
        fs::write(&made, b"next").unwrap();
        for n in 2..=1005 {
            fs::write(dir.join(format!("DSC-{n}.jpg")), b"").unwrap();
        }
        let out = publish_named(&made, &dir, "DSC", "jpg").unwrap();
        assert_eq!(out, dir.join("DSC-1006.jpg"));
        assert_eq!(fs::read(out).unwrap(), b"next");
        assert!(!made.exists());

        assert_eq!(free_match_stem(&dir).unwrap(), "camera-match");
        fs::write(dir.join("camera-match.look"), b"").unwrap();
        for n in 2..=120 {
            fs::write(dir.join(format!("camera-match-{n}.look")), b"").unwrap();
        }
        assert_eq!(free_match_stem(&dir).unwrap(), "camera-match-121");
    }
}
