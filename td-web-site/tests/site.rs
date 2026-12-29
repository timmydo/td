#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

mod support;
use std::sync::atomic::AtomicBool;
use std::time::Instant;
use support::{pane, Clock};
use td_alloc::Budget;
use td_js_web::content::{Error, Frame, FromPeer, Header, Message};
use td_web_site::Site;

const URL: &str = "https://site.test/";
const HTML: &str = "<body><script>document.body.textContent='hello'</script>";
fn load<'a>(id: u64, url: &'a str, markup: &'a str) -> Frame<'a> {
    Frame {
        document: id,
        request: id,
        message: Message::Load { url, markup },
    }
}

fn step<'a>(
    site: &mut Site,
    frame: Frame<'_>,
    host: &mut Clock,
    out: &'a mut [u8],
) -> Result<Option<Message<'a>>, Error> {
    host.renew();
    let Some(packet) = site.handle(frame, host, &AtomicBool::new(false), out)? else {
        return Ok(None);
    };
    let decoded = Header::parse(&packet.header, FromPeer::Site)?.decode(packet.first)?;
    assert_eq!(decoded.document, frame.document);
    assert_eq!(decoded.request, frame.request);
    Ok(Some(decoded.message))
}

const READY: Option<Message<'static>> = Some(Message::Done {
    dirty: true,
    prevented: false,
    wait_ms: None,
});

#[test]
fn long_browser_address_keeps_the_site_bound_to_the_host() {
    let root = Budget::new(64 << 20).unwrap();
    let mut site = Site::new(&root, 2, 56 << 20, pane()).unwrap();
    let mut host = Clock::new();
    let url = format!("https://site.test/{}", "x".repeat(6000));
    assert_eq!(
        step(&mut site, load(1, &url, HTML), &mut host, &mut []),
        Ok(READY)
    );
    assert_eq!(
        step(
            &mut site,
            load(2, "https://other.test/", HTML),
            &mut host,
            &mut []
        ),
        Err(Error::Direction)
    );
}

#[test]
fn one_site_until_exit_even_after_release() {
    let root = Budget::new(64 << 20).unwrap();
    for other in ["http://site.test/", "https://different.test/"] {
        let mut site = Site::new(&root, 1, 56 << 20, pane()).unwrap();
        let mut host = Clock::new();
        let first = load(1, URL, HTML);
        assert_eq!(step(&mut site, first, &mut host, &mut []), Ok(READY));
        assert_eq!(
            step(
                &mut site,
                Frame {
                    message: Message::Release,
                    ..first
                },
                &mut host,
                &mut []
            ),
            Ok(None)
        );
        assert_eq!(
            step(&mut site, load(2, other, HTML), &mut host, &mut []),
            Err(Error::Direction)
        );
    }
    assert_eq!(root.used(), Budget::metadata_bytes());
}

#[test]
fn stop_after_idle_and_refuse_replay() {
    let root = Budget::new(64 << 20).unwrap();
    for stale in [
        load(1, URL, HTML),
        Frame {
            message: Message::Timer,
            request: 2,
            ..load(1, URL, HTML)
        },
    ] {
        let mut site = Site::new(&root, 1, 56 << 20, pane()).unwrap();
        let mut host = Clock::new();
        let first = load(1, URL, HTML);
        assert_eq!(step(&mut site, first, &mut host, &mut []), Ok(READY));
        let before = root.used();
        for message in [Message::Stop, Message::Release] {
            assert_eq!(
                step(&mut site, Frame { message, ..first }, &mut host, &mut []),
                Ok(None)
            );
        }
        assert!(root.used() < before);
        assert_eq!(
            step(&mut site, stale, &mut host, &mut []),
            Err(Error::Stale)
        );
    }
}

#[test]
fn refusal_and_failed_paint_discard_only_their_document() {
    let root = Budget::new(128 << 20).unwrap();
    assert!(Site::new(&root, 0, 1, pane()).is_err());
    assert!(Site::new(&root, 33, 1, pane()).is_err());
    let mut host = Clock::new();
    let mut tiny = Site::new(&root, 2, 1, pane()).unwrap();
    let first = load(1, URL, HTML);
    assert_eq!(
        step(&mut tiny, first, &mut host, &mut []),
        Ok(Some(Message::Failed))
    );
    assert_eq!(
        step(
            &mut tiny,
            load(2, "https://other.test/", HTML),
            &mut host,
            &mut []
        ),
        Err(Error::Direction)
    );
    let mut site = Site::new(&root, 2, 56 << 20, pane()).unwrap();
    let second = load(2, URL, HTML);
    for page in [first, second] {
        assert_eq!(step(&mut site, page, &mut host, &mut []), Ok(READY));
    }
    let paint = Frame {
        message: Message::Paint,
        request: 3,
        ..first
    };
    assert_eq!(
        step(&mut site, paint, &mut host, &mut [0; 16]),
        Ok(Some(Message::Failed))
    );
    assert!(matches!(
        step(
            &mut site,
            Frame {
                document: 2,
                request: 4,
                ..paint
            },
            &mut host,
            &mut [0; 4096]
        ),
        Ok(Some(Message::Painted(_)))
    ));
    assert_eq!(
        step(&mut site, load(5, URL, HTML), &mut host, &mut []),
        Ok(READY)
    );
    assert_eq!(
        step(
            &mut site,
            Frame {
                request: 6,
                ..paint
            },
            &mut host,
            &mut []
        ),
        Err(Error::Stale)
    );
}

#[test]
#[ignore = "measures a local fixture and synthetic DOMs"]
fn retained() {
    let fixture = std::path::PathBuf::from(std::env::var_os("TD_WEB_CORPUS").unwrap());
    let mut markup = std::fs::read_to_string(fixture.join("reading-queue.html")).unwrap();
    for rows in [0, 32, 1024, 4096] {
        if rows != 0 {
            markup = format!(
                "<body><button>change</button>{}<script>document.querySelector('button').onclick=()=>document.querySelector('p').textContent='changed'</script>",
                "<p>One paragraph to change</p>".repeat(rows)
            );
        }
        let root = Budget::new(256 << 20).unwrap();
        let mut site = Site::new(&root, 2, 128 << 20, pane()).unwrap();
        let mut host = Clock::new();
        let mut out = vec![0; 9 << 20];
        let base = root.used();
        let first = load(1, URL, &markup);
        let now = Instant::now();
        assert_eq!(step(&mut site, first, &mut host, &mut []), Ok(READY));
        let time = now.elapsed();
        let loaded = root.used();
        let paint = Frame {
            request: 2,
            message: Message::Paint,
            ..first
        };
        let bytes = match step(&mut site, paint, &mut host, &mut out).unwrap() {
            Some(Message::Painted(bytes)) => bytes.len(),
            _ => 0,
        };
        assert!(bytes > 0);
        let click = Frame {
            request: 3,
            message: Message::Click { x: 12, y: 12 },
            ..first
        };
        let now = Instant::now();
        assert!(matches!(
            step(&mut site, click, &mut host, &mut []),
            Ok(Some(Message::Done { dirty: true, .. }))
        ));
        eprintln!(
            "rows={rows} base={base} live={loaded} clicked={} paint={bytes} load={time:?} click={:?}",
            root.used(), now.elapsed()
        );
    }
}

#[test]
fn cancelled_and_expired_tasks_retire_even_without_script_work() {
    let root = Budget::new(64 << 20).unwrap();
    let mut host = Clock::new();
    for task in [
        Message::Click { x: -1, y: -1 },
        Message::Timer,
        Message::Paint,
    ] {
        for cancel in [true, false] {
            let mut site = Site::new(&root, 1, 56 << 20, pane()).unwrap();
            let first = load(1, URL, HTML);
            assert_eq!(step(&mut site, first, &mut host, &mut []), Ok(READY));
            if task != Message::Paint {
                let noop = Frame {
                    request: 2,
                    message: task,
                    ..first
                };
                assert_eq!(
                    step(&mut site, noop, &mut host, &mut []),
                    Ok(Some(Message::Done {
                        dirty: false,
                        prevented: false,
                        wait_ms: None
                    }))
                );
            }
            let expired = Frame {
                request: 3,
                message: task,
                ..first
            };
            if !cancel {
                host.1 = 0;
            }
            let mut output = [0; 4096];
            let packet = site
                .handle(expired, &mut host, &AtomicBool::new(cancel), &mut output)
                .unwrap()
                .unwrap();
            assert_eq!(
                Header::parse(&packet.header, FromPeer::Site)
                    .unwrap()
                    .decode(&[])
                    .unwrap()
                    .message,
                Message::Failed
            );
            assert_eq!(
                step(
                    &mut site,
                    Frame {
                        request: 4,
                        ..expired
                    },
                    &mut host,
                    &mut output
                ),
                Err(Error::Stale)
            );
        }
    }
}

#[test]
fn stop_and_release_cannot_retire_a_different_request() {
    let root = Budget::new(64 << 20).unwrap();
    let mut host = Clock::new();
    for message in [Message::Stop, Message::Release] {
        for (document, request) in [(2, 1), (3, 3), (2, 4)] {
            let mut site = Site::new(&root, 1, 56 << 20, pane()).unwrap();
            assert_eq!(
                step(&mut site, load(2, URL, HTML), &mut host, &mut []),
                Ok(READY)
            );
            assert_eq!(
                step(
                    &mut site,
                    Frame {
                        document,
                        request,
                        message
                    },
                    &mut host,
                    &mut []
                ),
                Err(Error::Stale)
            );
        }
    }
}
