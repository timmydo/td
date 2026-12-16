//! Single-origin HTTPS to SCGI gateway and name router. No mail or database configuration.
#![forbid(unsafe_code)]
use std::{
    ffi::{OsStr, OsString},
    net::{SocketAddr, TcpListener},
    path::Path,
    process::ExitCode,
};
use td_acme::order::Settings;
use td_https::Application;

const USAGE: &str = "usage: td-https HOST EMAIL DIRECTORY_URL CHECKPOINT SOCKET (HTTP_BIND HTTPS_BIND | --routed RUN EXTERNAL_TLS_PORT) --accept-terms [--git-protocol | --session-cookie NAME] | td-https --check HOST EMAIL DIRECTORY_URL | td-https --route HTTP_BIND HTTPS_BIND NAME RUN NAME RUN";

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

fn route(mut args: impl Iterator<Item = OsString>) -> Result<(), &'static str> {
    let http = args.next().ok_or(USAGE)?;
    let https = args.next().ok_or(USAGE)?;
    let a = args.next().ok_or(USAGE)?;
    let first = args.next().ok_or(USAGE)?;
    let b = args.next().ok_or(USAGE)?;
    let second = args.next().ok_or(USAGE)?;
    if args.next().is_some() {
        return Err(USAGE);
    }
    let routes = td_https::Routes::new(
        (a.to_str().ok_or(USAGE)?, Path::new(&first)),
        (b.to_str().ok_or(USAGE)?, Path::new(&second)),
    )
    .map_err(|_| "invalid or duplicate route")?;
    let (http, https) = endpoints(&http, &https)?;
    td_https::route(
        &routes,
        http,
        https,
        &td_acme::challenge::Control::default(),
    )
    .map_err(|_| "router stopped")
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
    if host == "--route" {
        return route(args);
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
    let second = args.next().ok_or(USAGE)?;
    let port = if first == "--routed" {
        Some(
            args.next()
                .and_then(|s| s.to_str()?.parse::<u16>().ok())
                .filter(|n| *n != 0)
                .ok_or(USAGE)?,
        )
    } else {
        None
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
        (Some(flag), None) if flag == "--git-protocol" => Application::git(socket),
        (Some(flag), Some(name)) if flag == "--session-cookie" => {
            Application::session(socket, name.to_str().ok_or(USAGE)?).ok_or(USAGE)?
        }
        _ => return Err(USAGE),
    };
    td_crypto::SystemEntropy::try_new().map_err(|_| "entropy unavailable")?;
    let stop = td_acme::challenge::Control::default();
    if let Some(port) = port {
        td_https::run_routed(&settings, state, app, Path::new(&second), port, &stop)
    } else {
        let (http, https) = endpoints(&first, &second)?;
        td_https::run(&settings, state, app, http, https, &stop)
    }
    .map_err(|e| {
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
