//! What a session takes besides the buffers it is lent: the size of what a
//! program holds, and how deep a whole handshake goes into its stack.
use super::super::client::ClientHandshake;
use super::super::connection::Connection;
use super::super::peer::Progress;
use super::super::server::ServerHandshake;
use super::{client, client_tls12, server, server_tls12, HERE};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicUsize, Ordering};

const PAGE: usize = 4096;
/// Where a program may have 256 KiB in all. The tests' own frames, in which
/// they sign and check, are counted too.
const DEEPEST: usize = 96 << 10;

/// How far below its caller `work` went, to a page, on a stack of its own.
fn depth(work: fn()) -> usize {
    // Each larger than any before it, so that the C library has no used one to
    // give for it, and less than a quarter of the test harness's 2 MiB, whose
    // it does not give for one so small.
    static SIZE: AtomicUsize = AtomicUsize::new(256 << 10);
    let size = SIZE.fetch_add(2 * PAGE, Ordering::Relaxed);
    assert!(size < 512 << 10);
    let run = move || {
        let here = 0u8;
        let here = std::ptr::from_ref(std::hint::black_box(&here)).addr() / PAGE;
        work();
        let pages = std::fs::File::open("/proc/self/pagemap").unwrap();
        // Present or swapped out; a large frame touches each of its pages.
        let touched = |page: usize| {
            let mut entry = [0; 8];
            pages.read_exact_at(&mut entry, page as u64 * 8).unwrap();
            u64::from_ne_bytes(entry) >> 62 != 0
        };
        (1..).take_while(|down| touched(here - down)).count() * PAGE
    };
    let thread = std::thread::Builder::new().stack_size(size);
    thread.spawn(run).unwrap().join().unwrap()
}

#[test]
fn a_handshake_is_shallow() {
    if !HERE {
        return;
    }
    assert!(depth(|| {}) < 4 * PAGE);
    let deep = || {
        std::hint::black_box([1u8; 128 << 10]);
    };
    assert!(depth(deep) >= 128 << 10);
    for (at, work) in [
        client::every_signature_kind_authenticates_the_server as fn(),
        client::the_longest_path_authenticates_the_server,
        client_tls12::every_kind_of_signature,
        server::every_signature_kind_authenticates_a_client,
        server_tls12::every_suite_and_group,
    ]
    .into_iter()
    .enumerate()
    {
        let depth = depth(work);
        assert!((4 * PAGE..=DEEPEST).contains(&depth), "{at}: {depth}");
    }
}

/// Handshakes are moved with every record, and a program holds one, and then
/// a connection, for each peer.
#[test]
fn a_session_is_small() {
    type Client = ClientHandshake<&'static mut [u8]>;
    type Server = ServerHandshake<&'static mut [u8]>;
    for size in [
        size_of::<Progress<Client, &mut [u8]>>(),
        size_of::<Progress<Server, &mut [u8]>>(),
    ] {
        assert!(size <= 2048, "{size}");
    }
    assert!(size_of::<Connection>() <= 384);
}
