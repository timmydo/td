//! Where a sign-in page opens. The OAuth callback listens on this
//! computer's loopback, so the browser must run here too. On a td desktop
//! the page goes to Firefox through the desktop portal's `OpenURI` on the
//! invoking user's session bus (applications/portals.md, the `.OpenURI`
//! row), and the URL is never written to a terminal or an agent's
//! transcript. Printing it is for a person at a terminal.
use crate::portal_open::{self, Failure, Request, Target};
use crate::profile::Result;
use std::fs;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::{Duration, Instant};
use td_alloc::format_into;

/// The portal's Request token for this program's requests.
const TOKEN: &str = "td_infra";
/// The portal answers a link within 20 seconds, finding a running browser
/// or failing (applications/portals.md); this outlasts that.
const DEADLINE: Duration = Duration::from_secs(30);
const NO_DESKTOP: &str =
    "no td desktop session for this user on this computer: sign in to the desktop, open Firefox and retry";
const NO_TERMINAL: &str = "no td desktop session for this user on this computer and no terminal to show the sign-in URL: sign in to the desktop and open Firefox, or run at a terminal with --browser print";
const BAD_ADDRESS: &str = "DBUS_SESSION_BUS_ADDRESS names no single unix:path= socket";
pub(crate) const REFUSED: &str =
    "Firefox did not open the sign-in page: open Firefox on this computer and retry";

/// How the operator asked for the sign-in page to open.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Browser {
    /// The desktop's Firefox when this user's session bus is here, else
    /// the printed URL when stderr is a terminal, else refused.
    Auto,
    /// The desktop's Firefox, or refused.
    Desktop,
    /// The URL on stderr.
    Print,
}

impl Browser {
    pub(crate) fn parse(word: &str) -> Result<Self> {
        match word {
            "desktop" => Ok(Self::Desktop),
            "print" => Ok(Self::Print),
            _ => Err("expected --browser desktop or --browser print"),
        }
    }
}

/// Where this sign-in's page goes, decided before the callback listens.
pub(crate) enum Handoff<'a> {
    Print,
    Desktop(&'a Path),
}

/// Resolves `browser` against this user's session bus: the address in
/// `DBUS_SESSION_BUS_ADDRESS`, or td's `/run/td-bus/UID/bus` without one,
/// as over SSH. `buf` holds the derived path. Without an option, an
/// address naming no usable socket counts as no session bus; with
/// `--browser desktop` it is refused by name.
pub(crate) fn handoff<'a>(browser: Browser, buf: &'a mut [u8]) -> Result<Handoff<'a>> {
    if browser == Browser::Print {
        return Ok(Handoff::Print);
    }
    let bus = match std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        Ok(address) => crate::bus_client::unix_path(&address)
            .and_then(|path| format_into(buf, format_args!("{path}")).ok()),
        Err(std::env::VarError::NotPresent) => {
            let uid = fs::metadata("/proc/self")
                .map_err(|_| "cannot identify this process")?
                .uid();
            Some(format_into(buf, format_args!("/run/td-bus/{uid}/bus")).map_err(|_| NO_DESKTOP)?)
        }
        Err(_) => None,
    };
    let present =
        bus.filter(|bus| fs::metadata(bus).is_ok_and(|meta| meta.file_type().is_socket()));
    match (browser, present) {
        (_, Some(bus)) => Ok(Handoff::Desktop(Path::new(bus))),
        (Browser::Auto, None) if std::io::stderr().is_terminal() => Ok(Handoff::Print),
        (Browser::Auto, None) => Err(NO_TERMINAL),
        (_, None) if bus.is_none() => Err(BAD_ADDRESS),
        (_, None) => Err(NO_DESKTOP),
    }
}

/// Asks the portal on `bus` to open `url` in Firefox and waits for its
/// answer. Neither the URL nor anything the portal says about it is
/// written: a failure is said to `operator` in fixed words.
pub(super) fn open(bus: &Path, url: &str, operator: &mut impl Write) -> Result<()> {
    let uid = fs::metadata("/proc/self")
        .map_err(|_| "cannot identify this process")?
        .uid();
    let request = Request {
        bus,
        uid,
        token: TOKEN,
        handler: Some("firefox"),
        deadline: Instant::now().checked_add(DEADLINE).ok_or(REFUSED)?,
        connect_thread: Some("td-infra-portal"),
    };
    let mut frame = [0u8; portal_open::MAX_FRAME];
    portal_open::open(&request, Target::Link(url), &mut frame, &mut [0u8; 256]).map_err(|failure| {
        let why = match failure {
            Failure::Local(why) => why,
            Failure::Refused(_) => "the call was refused",
            Failure::Response(1) => "cancelled",
            Failure::TimedOut => "the portal did not answer in time",
            Failure::NoBrowser | Failure::Response(_) => "no running Firefox opened the page",
        };
        // The refusal below is the error; this line only says why.
        let _ = writeln!(operator, "td-infra: desktop portal: {why}");
        REFUSED
    })
}
