//! Single-origin HTTPS to SCGI gateway. No mail or database configuration.
#![forbid(unsafe_code)]
use std::{
    ffi::{OsStr, OsString},
    net::{SocketAddr, TcpListener},
    os::fd::AsFd,
    path::Path,
    process::ExitCode,
};
use td_acme::order::Settings;
use td_https::Application;

const USAGE: &str = "usage: td-https HOST EMAIL DIRECTORY_URL CHECKPOINT SOCKET (HTTP_BIND HTTPS_BIND | --inherited) --accept-terms [--session-cookie NAME] | td-https --check HOST EMAIL DIRECTORY_URL";

/// Where the gateway gets its HTTP-01 and TLS listeners.
enum Bind {
    Addresses(OsString, OsString),
    /// A trusted launcher passed 0.0.0.0:80 on stdin and 0.0.0.0:443 on stdout.
    Inherited,
}

fn endpoints(http: &OsStr, https: &OsStr) -> Result<(TcpListener, TcpListener), &'static str> {
    let bind = |s: &OsStr| {
        s.to_str()
            .and_then(|s| s.parse::<SocketAddr>().ok())
            .filter(|a| a.port() != 0)
            .ok_or(USAGE)
    };
    let http = bind(http)?;
    let https = bind(https)?;
    Ok((
        TcpListener::bind(http).map_err(|_| "cannot bind HTTP-01")?,
        TcpListener::bind(https).map_err(|_| "cannot bind HTTPS")?,
    ))
}

fn inherited(fd: impl AsFd, port: u16) -> Result<TcpListener, &'static str> {
    let fd = fd
        .as_fd()
        .try_clone_to_owned()
        .map_err(|_| "missing inherited listener")?;
    let listener = TcpListener::from(fd);
    if listener.local_addr().ok() != Some(SocketAddr::from(([0, 0, 0, 0], port))) {
        return Err("wrong inherited listener address");
    }
    Ok(listener)
}

fn run() -> Result<(), &'static str> {
    let mut args = std::env::args_os().skip(1);
    let host = args.next().ok_or(USAGE)?;
    if host == "--internal-resolve" {
        if args.next().is_some() {
            return Err(USAGE);
        }
        td_transport::resolver::run_helper_and_exit();
    }
    let check = host == "--check";
    let host = if check {
        args.next().ok_or(USAGE)?
    } else {
        host
    };
    let contact = args.next().ok_or(USAGE)?;
    let directory = args.next().ok_or(USAGE)?;
    let mut names = Vec::new();
    let alloc = td_alloc::Alloc::UNLIMITED;
    td_alloc::push_in(&alloc, &mut names, host.into_string().map_err(|_| USAGE)?)
        .map_err(|_| "capacity")?;
    let settings = Settings {
        directory: directory.into_string().map_err(|_| USAGE)?,
        contact: contact.into_string().map_err(|_| USAGE)?,
        names,
    };
    settings
        .validate()
        .map_err(|_| "invalid directory, contact or hostname")?;
    if check {
        return if args.next().is_none() {
            Ok(())
        } else {
            Err(USAGE)
        };
    }
    let state = args.next().ok_or(USAGE)?;
    let socket = args.next().ok_or(USAGE)?;
    let first = args.next().ok_or(USAGE)?;
    let bind = if first == "--inherited" {
        Bind::Inherited
    } else {
        Bind::Addresses(first, args.next().ok_or(USAGE)?)
    };
    let state = Path::new(&state);
    let socket = Path::new(&socket);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--accept-terms"))
        || !state.is_absolute()
        || !socket.is_absolute()
        || state == socket
    {
        return Err(USAGE);
    }
    let mode = args.next();
    let name = args.next();
    if args.next().is_some() {
        return Err(USAGE);
    }
    let app = match (mode.as_deref(), name.as_deref()) {
        (None, None) => Application::public(socket),
        (Some(flag), Some(name)) if flag == "--session-cookie" => {
            Application::session(socket, name.to_str().ok_or(USAGE)?).ok_or(USAGE)?
        }
        _ => return Err(USAGE),
    };
    td_crypto::SystemEntropy::try_new().map_err(|_| "entropy unavailable")?;
    let stop = td_acme::challenge::Control::default();
    let (http, https) = match bind {
        Bind::Inherited => (
            inherited(std::io::stdin(), 80)?,
            inherited(std::io::stdout(), 443)?,
        ),
        Bind::Addresses(http, https) => endpoints(&http, &https)?,
    };
    td_https::run(&settings, state, app, http, https, &stop).map_err(|e| {
        eprintln!("td-https: {e:?}");
        "gateway stopped"
    })
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("td-https: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_listeners_must_match_the_expected_binding() -> std::io::Result<()> {
        let socket = TcpListener::bind("0.0.0.0:0")?;
        let port = socket.local_addr()?.port();
        assert!(inherited(&socket, 0).is_err());
        let local = TcpListener::bind("127.0.0.1:0")?;
        assert!(inherited(&local, local.local_addr()?.port()).is_err());
        assert!(inherited(std::fs::File::open("/dev/null")?, port).is_err());
        let listener = inherited(socket, port).map_err(std::io::Error::other)?;
        let _client = std::net::TcpStream::connect(("127.0.0.1", port))?;
        listener.set_nonblocking(true)?;
        let _ = listener.accept()?;
        Ok(())
    }
}
