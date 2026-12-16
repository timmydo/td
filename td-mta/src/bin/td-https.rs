//! Single-origin HTTPS to SCGI gateway. No mail or database configuration.
#![forbid(unsafe_code)]
use std::{
    net::{SocketAddr, TcpListener},
    path::Path,
    process::ExitCode,
};
use td_mta::{acme::order::Settings, https_gateway};

const USAGE: &str = "usage: td-https HOST EMAIL DIRECTORY_URL CHECKPOINT SOCKET HTTP_BIND HTTPS_BIND --accept-terms [--review] | td-https --check HOST EMAIL DIRECTORY_URL";

fn run() -> Result<(), &'static str> {
    let mut args = std::env::args_os().skip(1);
    let host = args.next().ok_or(USAGE)?;
    if host == "--internal-resolve" {
        if args.next().is_some() {
            return Err(USAGE);
        }
        td_mta::resolver::run_helper_and_exit();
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
    let mut bind = || {
        args.next()
            .and_then(|s| s.to_str()?.parse::<SocketAddr>().ok())
            .filter(|a| a.port() != 0)
            .ok_or(USAGE)
    };
    let http = bind()?;
    let https = bind()?;
    let state = Path::new(&state);
    let socket = Path::new(&socket);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--accept-terms"))
        || !state.is_absolute()
        || !socket.is_absolute()
        || state == socket
    {
        return Err(USAGE);
    }
    let app = match args.next() {
        None => https_gateway::Application::Public(socket),
        Some(mode) if mode == "--review" && args.next().is_none() => {
            https_gateway::Application::Review(socket)
        }
        _ => return Err(USAGE),
    };
    td_crypto::SystemEntropy::try_new().map_err(|_| "entropy unavailable")?;
    let http = TcpListener::bind(http).map_err(|_| "cannot bind HTTP-01")?;
    let https = TcpListener::bind(https).map_err(|_| "cannot bind HTTPS")?;
    https_gateway::run(
        &settings,
        state,
        app,
        http,
        https,
        &td_mta::acme::challenge::Control::default(),
    )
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
