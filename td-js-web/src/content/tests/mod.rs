#![allow(clippy::unwrap_used)]
use super::*;

#[test]
fn long_browser_address_crosses_the_page_channel() {
    let url = format!("https://app.test/{}", "a".repeat(65536 - 17));
    let packet = Frame {
        document: 1,
        request: 1,
        message: Message::Load {
            url: &url,
            markup: ".",
        },
    }
    .encode()
    .unwrap();
    assert_eq!(packet.first.len(), 65536);
    let header = Header::parse(&packet.header, FromPeer::Window).unwrap();
    let data = [packet.first, packet.second].concat();
    assert!(
        matches!(header.decode(&data), Ok(Frame{message:Message::Load {url: decoded,..},..}) if decoded==url)
    );
}

#[test]
fn directions_lengths_and_all_message_shapes() {
    use Message::*;
    let paint = [0x55; 256];
    let commands = [
        Load {
            url: "https://example.test/a",
            markup: "<p>hé</p>",
        },
        Click {
            x: i32::MIN,
            y: i32::MAX,
        },
        Timer,
        Paint,
        Stop,
        Release,
    ];
    let replies = [
        Slow,
        Done {
            dirty: true,
            prevented: false,
            wait_ms: None,
        },
        Done {
            dirty: false,
            prevented: true,
            wait_ms: Some(u32::MAX),
        },
        Painted(&paint),
        Failed,
    ];
    for (messages, from, other) in [
        (commands.as_slice(), FromPeer::Window, FromPeer::Site),
        (replies.as_slice(), FromPeer::Site, FromPeer::Window),
    ] {
        for &message in messages {
            let frame = Frame {
                document: u64::MAX,
                request: 0xabcdef01_12345678,
                message,
            };
            let p = frame.encode().unwrap();
            let mut body = [p.first, p.second].concat();
            assert_eq!(Header::parse(&p.header, other), Err(Error::Direction));
            let h = Header::parse(&p.header, from).unwrap();
            assert_eq!(h.body_len(), body.len());
            assert_eq!(h.decode(&body), Ok(frame));
            body.push(0);
            assert_eq!(h.decode(&body), Err(Error::Format));
            for n in 0..HEADER {
                assert_eq!(
                    Header::parse(p.header.get(..n).unwrap(), from),
                    Err(Error::Format)
                );
            }
        }
    }
}

#[test]
fn refuse_oversized_and_malformed_inputs_before_reading_the_body() {
    let f = Frame {
        document: 1,
        request: 2,
        message: Message::Painted(&[0; 20]),
    };
    let mut bytes = f.encode().unwrap().header;
    bytes
        .get_mut(24..28)
        .unwrap()
        .copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(Header::parse(&bytes, FromPeer::Site), Err(Error::Limit));
    let f = Frame {
        message: Message::Load {
            url: "https://t.example/",
            markup: "a",
        },
        ..f
    };
    let p = f.encode().unwrap();
    let h = Header::parse(&p.header, FromPeer::Window).unwrap();
    assert_eq!(h.decode(&[p.first, &[255]].concat()), Err(Error::Format));
    assert_eq!(h.decode(p.first), Err(Error::Format));
    let mut bytes = p.header;
    bytes.get_mut(16..24).unwrap().fill(0);
    assert_eq!(Header::parse(&bytes, FromPeer::Window), Err(Error::Format));
    for url in ["https://t.example/#x", "file://a", "https://u@t.example/"] {
        assert!(Frame {
            message: Message::Load { url, markup: "" },
            ..f
        }
        .encode()
        .is_err());
    }
}

fn answer(route: &Route, message: Message<'static>) -> Frame<'static> {
    Frame {
        document: route.document(),
        request: route.request(),
        message,
    }
}

#[test]
fn a_site_groups_ports_but_never_schemes_or_windows() {
    let b = td_alloc::Budget::new(16 << 10).unwrap();
    let mut sites = Sites::new(&b, 2).unwrap();
    let (a, _) = sites.load("https://a.test/", "", Some).unwrap();
    let (a2, _) = sites.load("https://a.test:8443/", "", |_| None).unwrap();
    let (other, _) = sites.load("http://a.test/", "", Some).unwrap();
    assert_ne!(a.document(), a2.document());
    let receiver = sites.process(a.peer()).unwrap().try_clone().unwrap();
    sites.shown(&other).unwrap();
    sites.shown(&a2).unwrap();
    let (b_site, _) = sites.load("https://b.test/", "", Some).unwrap();
    assert!(sites.process(other.peer()).is_err());
    assert!(sites.process(&receiver).is_ok());
    assert!(sites.disconnected(a.peer()));
    assert!(!sites.disconnected(a.peer()));
    assert!(sites.process(a2.peer()).is_err());
    let (reloaded, _) = sites.load("https://a.test/", "", Some).unwrap();
    assert!(sites.process(&receiver).is_err());
    assert!(sites.process(reloaded.peer()).is_ok());
    let mut second = Sites::new(&b, 1).unwrap();
    let (new, _) = second.load("https://a.test/", "", Some).unwrap();
    assert!(sites.process(new.peer()).is_err());
    sites.clear();
    assert!(sites.process(reloaded.peer()).is_err());
    assert!(sites.process(b_site.peer()).is_err());
}

#[test]
fn replies_need_the_right_channel_document_request_and_phase() {
    use Message::*;
    let b = td_alloc::Budget::new(16 << 10).unwrap();
    let mut sites = Sites::new(&b, 2).unwrap();
    let (mut a, _) = sites.load("https://a.test/", "", Some).unwrap();
    let (mut a2, _) = sites.load("https://a.test/2", "", Some).unwrap();
    let (other, _) = sites.load("https://b.test/", "", Some).unwrap();
    let source = sites.process(a.peer()).unwrap().try_clone().unwrap();
    let done = answer(
        &a,
        Done {
            dirty: true,
            prevented: false,
            wait_ms: None,
        },
    );
    assert_eq!(sites.accept(other.peer(), &mut a, done), Err(Error::Stale));
    assert_eq!(sites.accept(&source, &mut a2, done), Err(Error::Stale));
    assert!(matches!(sites.begin(&mut a, Timer), Err(Error::Busy)));
    let paint = answer(&a, Painted(&[0; 16])).encode().unwrap();
    assert_eq!(
        sites.admit(
            &source,
            &a,
            Header::parse(&paint.header, FromPeer::Site).unwrap()
        ),
        Err(Error::Direction)
    );
    let slow = answer(&a, Slow);
    assert_eq!(sites.accept(&source, &mut a, slow), Ok(Slow));
    assert!(sites.accept(&source, &mut a, slow).is_err());
    assert!(sites.accept(&source, &mut a, done).is_ok());
    assert!(sites.accept(&source, &mut a, done).is_err());
    sites.begin(&mut a, Paint).unwrap();
    assert!(sites.accept(&source, &mut a, done).is_err());
    let fake = answer(&a, done.message);
    assert_eq!(sites.accept(&source, &mut a, fake), Err(Error::Direction));
    let short = answer(&a, Painted(&[1; 15]));
    assert_eq!(sites.accept(&source, &mut a, short), Err(Error::Limit));
    let image = answer(&a, Painted(&[1; 16]));
    let packet = image.encode().unwrap();
    let header = Header::parse(&packet.header, FromPeer::Site).unwrap();
    sites.admit(&source, &a, header).unwrap();
    assert_eq!(header.body_len(), 16);
    assert_eq!(header.decode(packet.first), Ok(image));
    assert!(sites.accept(&source, &mut a, image).is_ok());
    sites.begin(&mut a, Click { x: 10, y: 10 }).unwrap();
    let delayed = answer(&a, done.message);
    sites.begin(&mut a, Stop).unwrap();
    assert!(sites.accept(&source, &mut a, delayed).is_err());
    assert!(sites.begin(&mut a, Timer).is_err());
    sites.release(a).unwrap();
    let failed = answer(&a2, Failed);
    assert_eq!(sites.accept(&source, &mut a2, failed), Ok(Failed));
    assert!(sites.begin(&mut a2, Timer).is_err());
}

#[test]
fn bounded_admission_and_launch_failure_never_reuse_a_route() {
    let b = td_alloc::Budget::new(16 << 10).unwrap();
    assert!(Sites::<()>::new(&b, 0).is_err());
    assert!(Sites::<()>::new(&b, 33).is_err());
    let mut sites = Sites::new(&b, 1).unwrap();
    let (a, _) = sites.load("https://a.test/", "", Some).unwrap();
    assert!(matches!(
        sites.load("https://b.test/#x", "", Some),
        Err(Error::Format)
    ));
    assert!(sites.process(a.peer()).is_ok());
    assert!(matches!(
        sites.load("https://b.test/", "", |_| None),
        Err(Error::Launch)
    ));
    assert!(sites.process(a.peer()).is_err());
    sites.sequence = u64::MAX;
    assert!(matches!(
        sites.load("https://a.test/", "", Some),
        Err(Error::Limit)
    ));
}

#[test]
fn reservation_refusals_keep_the_old_connection_until_eviction() {
    let mut refused = 0;
    let mut success = false;
    for n in 0..32 {
        let Ok(b) = td_alloc::Budget::with_reservation_limit(16 << 10, n) else {
            continue;
        };
        let Ok(mut sites) = Sites::new(&b, 1) else {
            continue;
        };
        let Ok((old, _)) = sites.load("https://a.test/", "", Some) else {
            continue;
        };
        match sites.load("https://b.test/", "", Some) {
            Err(Error::Memory) => {
                assert!(sites.process(old.peer()).is_ok());
                refused += 1;
            }
            Ok(_) => {
                assert!(refused > 0);
                assert!(sites.process(old.peer()).is_err());
                assert!(sites.release(old).is_err());
                success = true;
                break;
            }
            _ => break,
        }
    }
    assert!(success, "expected a successful reservation");
}

#[test]
fn unused_words_and_lengths_are_validated_in_the_header() {
    let frame = Frame {
        document: 12,
        request: 4,
        message: Message::Timer,
    };
    for (tag, a, b, error) in [
        (0u32, 0u32, 0u32, Error::Format),
        (11, 0, 0, Error::Format),
        (1, 0, 1, Error::Format),
        (1, MAX_URL as u32 + 1, 1, Error::Limit),
        (1, 1, MAX_MARKUP as u32 + 1, Error::Limit),
        (3, 0, 1, Error::Format),
        (4, 1, 0, Error::Format),
        (5, 0, 1, Error::Format),
        (6, 0, 1, Error::Format),
        (7, 0, 1, Error::Format),
        (8, 8, 0, Error::Format),
        (8, 1, 2, Error::Format),
        (9, 16, 1, Error::Format),
        (9, 15, 0, Error::Limit),
        (9, MAX_PAINT as u32 + 1, 0, Error::Limit),
        (10, 1, 0, Error::Format),
    ] {
        let mut bytes = frame.encode().unwrap().header;
        for (at, word) in [(4, tag), (24, a), (28, b)] {
            bytes
                .get_mut(at..at + 4)
                .unwrap()
                .copy_from_slice(&word.to_le_bytes());
        }
        let from = if tag > 6 {
            FromPeer::Site
        } else {
            FromPeer::Window
        };
        assert_eq!(Header::parse(&bytes, from), Err(error));
    }
    let mut bytes = frame.encode().unwrap().header;
    bytes.get_mut(..4).unwrap().fill(0);
    assert_eq!(Header::parse(&bytes, FromPeer::Window), Err(Error::Format));
}
