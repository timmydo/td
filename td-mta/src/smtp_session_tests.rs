#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
use super::*;
static ALLOCATION: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
use crate::{
    config::{
        routing::{AliasSlot, Builder, DomainSlot},
        syntax::Location,
    },
    format::Sequence,
    ids::StoreEpoch,
    ports::Commit,
};
use long_lines::receive_chunks;
use std::num::NonZeroU32;
const ACCOUNT: AccountId = AccountId::from_bytes([1; 16]);
fn fixture(run: impl FnOnce(&Routing<'_>)) {
    let mut text = [0; 1024];
    let mut domains = [DomainSlot::EMPTY; 1];
    let mut aliases = [AliasSlot::EMPTY; 3];
    let at = Location {
        line: NonZeroU32::new(1).unwrap(),
        column: 1,
    };
    let mut b = Builder::new(&mut text, &mut domains, &mut aliases).unwrap();
    b.account(ACCOUNT, at).unwrap();
    b.domain("example.test", at).unwrap();
    b.alias("Alice@example.test", ACCOUNT, at).unwrap();
    b.alias("alias@example.test", ACCOUNT, at).unwrap();
    b.alias("\"a>b\"@example.test", ACCOUNT, at).unwrap();
    run(&b.finish().unwrap());
}
fn session<'a>(routes: &'a Routing<'a>) -> Session<'a> {
    let mut s = Session::new(
        routes,
        Settings {
            allocation: &ALLOCATION,
            hostname: "mx.example.test",
            message_bytes: 4096 + 256,
            trace_bytes: 256,
            recipients: 100,
            starttls: true,
        },
    )
    .unwrap();
    assert!(reply(&s).starts_with("220 mx.example.test"));
    s.reply_sent().unwrap();
    s
}
fn reply<'s>(s: &'s Session<'_>) -> &'s str {
    match s.pending() {
        Pending::Reply { bytes, .. } => std::str::from_utf8(bytes).unwrap(),
        other => panic!("{other:?}"),
    }
}
fn command(s: &mut Session<'_>, line: &str, code: &str) {
    assert_eq!(s.feed(line.as_bytes()).unwrap(), line.len());
    if matches!(s.pending(), Pending::Recipient { .. }) {
        s.recipient_checked(Ok(Check::Accepted)).unwrap();
    }
    assert!(reply(s).starts_with(code), "{}", reply(s));
    s.reply_sent().unwrap();
}
fn begin(s: &mut Session<'_>, body: &str) {
    command(s, "EHLO sender.test\r\n", "250-");
    command(s, &format!("MAIL FROM:<> {body}\r\n"), "250 ");
    command(s, "RCPT TO:<Alice@example.test>\r\n", "250 ");
    assert_eq!(s.feed(b"DATA\r\n").unwrap(), 6);
    assert_eq!(
        s.pending(),
        Pending::BeginData {
            maximum_bytes: s.settings.message_bytes
        }
    );
    assert_eq!(s.feed(b"ignored"), Err(Error::Conflict));
    s.data_ready(Ok(())).unwrap();
    assert!(reply(s).starts_with("354 "));
    s.reply_sent().unwrap();
}
fn receipt() -> Commit {
    Commit {
        account: ACCOUNT,
        epoch: StoreEpoch::from_bytes([2; 16]),
        sequence: Sequence::from_u64(1),
    }
}
#[test]
fn session_allocation_covers_greeting_and_accepted_envelope() {
    fixture(|routes| {
        let exchange = |allocation: &td_alloc::Alloc| -> Result<(), Error> {
            let mut session = Session::new(
                routes,
                Settings {
                    allocation,
                    hostname: "mx.example.test",
                    message_bytes: 4352,
                    trace_bytes: 256,
                    recipients: 100,
                    starttls: true,
                },
            )?;
            session.reply_sent()?;
            for line in [
                "EHLO sender.test\r\n",
                "MAIL FROM:<s@sender.test>\r\n",
                "RCPT TO:<Alice@example.test>\r\n",
                "RCPT TO:<alias@example.test>\r\n",
            ] {
                if let Err(error) = session.feed(line.as_bytes()) {
                    assert_eq!(session.pending(), Pending::Closed);
                    assert!(session.envelope().is_none());
                    return Err(error);
                }
                if matches!(session.pending(), Pending::Recipient { .. }) {
                    session.recipient_checked(Ok(Check::Accepted))?;
                }
                assert!(reply(&session).starts_with("250"));
                session.reply_sent()?;
            }
            assert_eq!(session.envelope().unwrap().recipients.len(), 2);
            Ok(())
        };
        for limit in 0..7 {
            assert_eq!(
                exchange(&td_alloc::Alloc::new(limit)),
                Err(Error::Capacity),
                "{limit}"
            );
        }
        exchange(&td_alloc::Alloc::new(7)).unwrap();
        exchange(&ALLOCATION).unwrap();
    });
}

#[test]
fn sequence_routes_aliases_and_reset() {
    fixture(|routes| {
        let mut s = session(routes);
        command(&mut s, "MAIL FROM:<>\r\n", "503 ");
        command(&mut s, "VRFY secret@example.test\r\n", "252 ");
        command(&mut s, "RSET\r\n", "250 ");
        command(&mut s, "EHLO sender.test\r\n", "250-");
        command(&mut s, "MAIL FROM:<>\r\n", "250 ");
        assert!(s.take_spf_envelope().unwrap().reverse_path.is_empty());
        assert!(s.take_spf_envelope().is_none());
        command(&mut s, "MAIL FROM:<other@example.test>\r\n", "503 ");
        assert!(s.take_spf_envelope().is_none());
        for (address, code) in [
            ("ALICE@EXAMPLE.TEST", "250 "),
            ("alias@other.test", "550 "),
            ("Alice@EXAMPLE.TEST", "250 "),
            ("alias@example.test", "250 "),
            ("PoStMaStEr", "250 "),
            ("PoStMaStEr@example.test", "250 "),
            ("\"a>b\"@example.test", "250 "),
        ] {
            command(&mut s, &format!("RCPT TO:<{address}>\r\n"), code);
        }
        let e = s.envelope().unwrap();
        assert!(e
            .recipients
            .iter()
            .all(|recipient| recipient.account == ACCOUNT));
        assert_eq!(e.recipients.len(), 6);
        assert_eq!(e.recipients[0].address, "ALICE@EXAMPLE.TEST");
        assert!(e.reverse_path.is_empty());
        command(&mut s, "EHLO bad_domain\r\n", "501 ");
        assert_eq!(s.envelope().unwrap().recipients.len(), 6);
        command(&mut s, "RSET\r\n", "250 ");
        assert!(s.envelope().is_none());
        command(&mut s, "DATA\r\n", "503 ");
        command(&mut s, "HELO [IPv6:::1]\r\n", "250 ");
        command(&mut s, "MAIL FROM:<> SIZE=10\r\n", "555 ");
        command(&mut s, "MAIL FROM:<x@[192.0.2.1]>\r\n", "250 ");
        command(&mut s, "EHLO again.test\r\n", "250-");
        assert!(s.envelope().is_none());
        command(&mut s, "AUTH PLAIN\r\n", "500 ");
        for bad in [
            "QUIT extra\r\n",
            "RSET extra\r\n",
            "DATA extra\r\n",
            "STARTTLS extra\r\n",
            "STARTTLS \r\n",
            "VRFY\r\n",
        ] {
            command(&mut s, bad, "501 ");
        }
        command(&mut s, "QUIT\r\n", "221 ");
        assert_eq!(s.pending(), Pending::Closed);
    });
}

#[cfg(test)]
mod recipient_diagnostics {
    use super::*;

    #[test]
    fn rejection_only_retains_valid_recipient_paths_and_marks_truncation() {
        let refusal = Rejection::from_reply(b"550 5.1.1 Unknown local recipient\r\n").unwrap();
        for command in [
            "AUTH secret@example.test",
            "RCPT TO:<bad address@example.test>",
            "RCPT TO:<valid@example.test> SECRET=credential",
            "RCPT TO:<valid@example.test>\r\nAUTH secret",
        ] {
            assert_eq!(refusal.with_command(command).recipient(), None);
        }
        let address = format!(
            "{}@{}.{}.test",
            "a".repeat(64),
            "b".repeat(63),
            "c".repeat(63)
        );
        let retained = refusal.with_command(&format!("RCPT TO:<{address}>"));
        assert_eq!(retained.recipient(), Some((&address[..96], true)));
        assert_eq!(
            refusal
                .with_command("RCPT TO:<@old.test:routed@new.test>")
                .recipient(),
            Some(("routed@new.test", false))
        );
        let data = Rejection::from_reply(b"554 5.6.0 Invalid message framing\r\n").unwrap();
        assert_eq!(
            data.with_command("RCPT TO:<private@example.test>")
                .recipient(),
            None
        );
    }
}

#[test]
fn transcript_every_split_preserves_octets_and_waits_for_publication() {
    fixture(|routes| {
        let wire = b"Subject: example\r\n\r\n..stuffed\r\n.dot\r\n\xff\r\n.\r\n";
        let expected = b"Subject: example\r\n\r\n.stuffed\r\ndot\r\n\xff\r\n";
        for parameters in ["BODY=8BITMIME SIZE=1", "SIZE=1", "BODY=7BIT"] {
            for split in 0..=wire.len() {
                let mut s = session(routes);
                begin(&mut s, parameters);
                let mut stored = Vec::new();
                for mut input in [&wire[..split], &wire[split..]] {
                    while !input.is_empty() {
                        let n = s.feed(input).unwrap();
                        input = &input[n..];
                        match s.pending() {
                            Pending::Data(bytes) => {
                                stored.extend_from_slice(bytes);
                                s.data_written(Ok(())).unwrap();
                            }
                            Pending::Commit => assert!(input.is_empty()),
                            Pending::Input => (),
                            other => panic!("{other:?}"),
                        }
                    }
                }
                assert_eq!(stored, expected);
                assert_eq!(s.pending(), Pending::Commit);
                assert_eq!(s.feed(b"QUIT\r\n"), Err(Error::Conflict));
                s.committed(Ok(Commits::new([receipt()]).unwrap())).unwrap();
                assert!(reply(&s).starts_with("250 2.0.0 Message accepted"));
                assert_eq!(s.feed(b"QUIT\r\n"), Err(Error::Conflict));
                s.reply_sent().unwrap();
                assert!(s.envelope().is_none());
            }
        }
    });
}
#[test]
fn command_every_split_and_unread_tail() {
    fixture(|routes| {
        let wire = b"EHLO sender.test\r\n";
        for split in 0..=wire.len() {
            let mut s = session(routes);
            s.feed(&wire[..split]).unwrap();
            if split < wire.len() {
                s.feed(&wire[split..]).unwrap();
            }
            let response = reply(&s);
            assert!(response.contains("8BITMIME"));
            assert!(response.contains("SIZE 4096"));
            for unsupported in [
                "PIPELINING",
                "AUTH",
                "SMTPUTF8",
                "CHUNKING",
                "BINARYMIME",
                "DSN",
            ] {
                assert!(!response.contains(unsupported));
            }
        }
        let mut s = session(routes);
        assert_eq!(s.feed(b"NOOP\r\nQUIT\r\n").unwrap(), 6);
        assert_eq!(s.feed(b"QUIT\r\n"), Err(Error::Conflict));
        s.reply_sent().unwrap();
        command(&mut s, "QUIT\r\n", "221 ");
    });
}
#[test]
fn data_failures_are_terminal_and_cannot_smuggle_commands() {
    fixture(|routes| {
        for body in [
            b"a\n.\nQUIT\r\n".as_slice(),
            b"a\rb\r\n.\r\n",
            b"\0\r\n.\r\n",
        ] {
            let mut s = session(routes);
            begin(&mut s, "BODY=7BIT");
            s.feed(body).unwrap();
            assert!(matches!(s.pending(), Pending::Reply { close: true, .. }));
            assert!(!reply(&s).starts_with("250"));
            s.reply_sent().unwrap();
            assert_eq!(s.pending(), Pending::Closed);
            assert_eq!(s.feed(b"QUIT\r\n"), Err(Error::Conflict));
        }
        let mut s = session(routes);
        begin(&mut s, "BODY=8BITMIME");
        s.feed(b"a\r\n").unwrap();
        s.data_written(Err(Error::Quota)).unwrap();
        assert!(matches!(s.pending(), Pending::Reply { close: true, .. }));
    });
}
#[test]
fn sizes_line_limits_and_recipient_exhaustion() {
    fixture(|routes| {
        let mut s = session(routes);
        command(&mut s, "EHLO sender.test\r\n", "250-");
        for (arg, code) in [
            ("SIZE=4097", "552 "),
            ("SIZE=99999999999999999999", "552 "),
            ("SIZE=1 SIZE=2", "501 "),
            ("SIZE=-1", "501 "),
            ("BODY=8BITMIME BODY=7BIT", "501 "),
            ("BODY=BINARYMIME", "501 "),
            ("SMTPUTF8", "555 "),
        ] {
            command(&mut s, &format!("MAIL FROM:<> {arg}\r\n"), code);
            assert!(s.envelope().is_none());
        }
        command(&mut s, "MAIL FROM:<>\r\n", "250 ");
        for _ in 0..100 {
            command(&mut s, "RCPT TO:<postmaster>\r\n", "250 ");
        }
        command(&mut s, "RCPT TO:<alias@example.test>\r\n", "452 ");
        for (count, dot) in [(998, false), (999, false), (998, true), (999, true)] {
            let mut s = session(routes);
            begin(&mut s, "");
            let mut line = Vec::new();
            if dot {
                line.push(b'.');
            }
            line.extend(vec![b'x'; count]);
            line.extend(b"\r\n");
            assert_eq!(
                receive_chunks(&mut s, &line, line.len()),
                &line[usize::from(dot)..]
            );
            assert_eq!(s.pending(), Pending::Input);
        }
        let mut s = session(routes);
        s.settings.message_bytes = s.settings.trace_bytes + 3;
        begin(&mut s, "");
        s.feed(b"x\r\n").unwrap();
        s.data_written(Ok(())).unwrap();
        s.feed(b"\r\n.\r\n").unwrap();
        assert!(reply(&s).starts_with("552 "));
        assert!(matches!(s.pending(), Pending::Reply { close: true, .. }));
    });
}
#[cfg(test)]
mod long_lines {
    use super::*;
    pub(super) fn receive_chunks(s: &mut Session<'_>, wire: &[u8], fragment: usize) -> Vec<u8> {
        let mut stored = Vec::new();
        for mut input in wire.chunks(fragment) {
            while !input.is_empty() {
                let n = s.feed(input).unwrap();
                assert!(n > 0);
                input = &input[n..];
                match s.pending() {
                    Pending::Data(bytes) => {
                        assert!(!bytes.is_empty() && bytes.len() <= 1000);
                        stored.extend_from_slice(bytes);
                        assert_eq!(s.feed(b"ignored"), Err(Error::Conflict));
                        s.data_written(Ok(())).unwrap();
                    }
                    Pending::Input | Pending::Commit => (),
                    other => panic!("{other:?}"),
                }
            }
        }
        stored
    }

    #[test]
    fn long_data_lines_preserve_bytes_across_chunk_and_crlf_boundaries() {
        fixture(|routes| {
            for length in [997, 998, 999, 1000, 1001, 1998, 1999, 2000, 65_537] {
                for dot in [false, true] {
                    let mut wire = Vec::new();
                    if dot {
                        wire.push(b'.');
                    }
                    wire.extend(vec![b'x'; length]);
                    // Dots at internal chunk starts must neither unstuff nor terminate.
                    wire.extend(b".\r\n..stuffed\r\n.dot\r\n.\r\n");
                    let mut expected = vec![b'x'; length];
                    expected.extend(b".\r\n.stuffed\r\ndot\r\n");
                    for fragment in [1, 7, 999, 1000, 1001, wire.len()] {
                        let mut s = session(routes);
                        s.settings.message_bytes = s.settings.trace_bytes + expected.len();
                        begin(&mut s, "");
                        assert_eq!(receive_chunks(&mut s, &wire, fragment), expected);
                        assert_eq!(s.pending(), Pending::Commit);
                        s.committed(Ok(Commits::new([receipt()]).unwrap())).unwrap();
                        assert!(reply(&s).starts_with("250 "));
                        s.reply_sent().unwrap();
                        begin(&mut s, "");
                        assert_eq!(receive_chunks(&mut s, b"..\r\n.\r\n", 1), b".\r\n");
                        assert_eq!(s.pending(), Pending::Commit);
                    }
                }
            }
        });
    }

    #[test]
    fn long_data_keeps_size_framing_and_storage_refusals_terminal() {
        fixture(|routes| {
            for prefix in [999, 1000, 1999, 2000] {
                for tail in [b"\n".as_slice(), b"\rX", b"\0", b"\r\r\n"] {
                    let mut s = session(routes);
                    begin(&mut s, "");
                    receive_chunks(&mut s, &vec![b'x'; prefix], 1);
                    let mut input = tail;
                    while !input.is_empty() {
                        let used = s.feed(input).unwrap();
                        input = &input[used..];
                        if matches!(s.pending(), Pending::Data(_)) {
                            s.data_written(Ok(())).unwrap();
                        } else if matches!(s.pending(), Pending::Reply { .. }) {
                            break;
                        }
                    }
                    assert_eq!(reply(&s), "554 5.6.0 Invalid message framing\r\n");
                    assert_eq!(s.feed(b"QUIT\r\n"), Err(Error::Conflict));
                    s.reply_sent().unwrap();
                    assert_eq!(s.pending(), Pending::Closed);
                }
            }
            let mut s = session(routes);
            s.settings.message_bytes = s.settings.trace_bytes + 1500;
            begin(&mut s, "");
            receive_chunks(&mut s, &[b'x'; 1000], 1000);
            s.feed(&[b'x'; 1000]).unwrap();
            assert_eq!(reply(&s), "552 5.3.4 Message too large\r\n");
            s.reply_sent().unwrap();
            assert_eq!(s.pending(), Pending::Closed);

            let mut s = session(routes);
            begin(&mut s, "");
            assert_eq!(s.feed(&[b'x'; 1000]).unwrap(), 1000);
            s.data_written(Err(Error::Capacity)).unwrap();
            assert_eq!(reply(&s), "451 4.3.0 Delivery temporarily unavailable\r\n");
            s.reply_sent().unwrap();
            assert_eq!(s.pending(), Pending::Closed);
        });
    }
}

#[test]
fn commit_outcomes_and_begin_refusal() {
    fixture(|routes| {
        for outcome in [
            Err(CommitFailure::Rejected(Error::Busy)),
            Err(CommitFailure::Indeterminate(Error::Io {
                kind: std::io::ErrorKind::Other,
                os_code: None,
            })),
            Ok(Commit {
                account: AccountId::from_bytes([9; 16]),
                ..receipt()
            }),
        ] {
            let mut s = session(routes);
            begin(&mut s, "");
            s.feed(b".\r\nQUIT\r\n").unwrap();
            assert_eq!(s.pending(), Pending::Commit);
            s.committed(outcome.map(|commit| Commits::new([commit]).unwrap()))
                .unwrap();
            if outcome.is_err() {
                assert!(reply(&s).starts_with("451 "));
                s.reply_sent().unwrap();
                assert_eq!(s.pending(), Pending::Input);
            } else {
                assert_eq!(s.pending(), Pending::Closed);
            }
        }
        let mut s = session(routes);
        command(&mut s, "EHLO sender.test\r\n", "250-");
        command(&mut s, "MAIL FROM:<>\r\n", "250 ");
        command(&mut s, "RCPT TO:<postmaster>\r\n", "250 ");
        s.feed(b"DATA\r\n").unwrap();
        s.data_ready(Err(Error::Quota)).unwrap();
        assert!(reply(&s).starts_with("451 "));
        assert!(s.envelope().is_none());
    });
}
#[test]
fn starttls_handoff_resets_and_refuses_plaintext_tail() {
    fixture(|routes| {
        let mut s = session(routes);
        command(&mut s, "STARTTLS\r\n", "503 ");
        command(&mut s, "EHLO sender.test\r\n", "250-");
        s.feed(b"STARTTLS\r\n").unwrap();
        assert_eq!(
            s.pending(),
            Pending::StartTls {
                command: b"STARTTLS\r\n"
            }
        );
        if let Pending::StartTls { command } = s.pending() {
            let mut storage = [0; crate::smtp_wire::LINE_BYTES];
            let mut reader = crate::smtp_wire::LineReader::new(&mut storage).unwrap();
            let progress = reader.feed(command).unwrap();
            assert!(progress.complete);
            assert_eq!(progress.consumed, command.len());
            assert_eq!(reader.line(), Some(b"STARTTLS".as_slice()));
        } else {
            panic!("missing upgrade");
        }
        assert_eq!(s.feed(b"EHLO attacker\r\n"), Err(Error::Conflict));
        s.tls_established().unwrap();
        command(&mut s, "MAIL FROM:<>\r\n", "503 ");
        s.feed(b"EHLO sender.test\r\n").unwrap();
        assert!(!reply(&s).contains("STARTTLS"));
        s.reply_sent().unwrap();
        command(&mut s, "STARTTLS\r\n", "502 ");
        let mut s = session(routes);
        command(&mut s, "EHLO sender.test\r\n", "250-");
        s.feed(b"STARTTLS\r\nMAIL FROM:<>\r\n").unwrap();
        assert!(matches!(s.pending(), Pending::Reply { close: true, .. }));
        assert_eq!(s.tls_established(), Err(Error::Conflict));
    });
}
#[test]
fn smtp_paths_are_not_header_addresses_or_relay_instructions() {
    let long = "b".repeat(70);
    let sender = format!("FROM:<list-return+{long}=example.org@example.test>");
    let (address, _) = path(&sender, "FROM:", true).unwrap();
    assert_eq!(address, &sender[6..sender.len() - 1]);
    // Nobody here has such an address.
    assert!(path(&sender, "FROM:", false).is_none());
    for bad in [
        format!("FROM:<{long}..x@example.test>"),
        format!("FROM:<{long} x@example.test>"),
        format!("FROM:<{}@example.test>", "b".repeat(254)),
    ] {
        assert!(path(&bad, "FROM:", true).is_none(), "{bad}");
    }
    for (wire, expected) in [
        ("FROM:<>", ""),
        (
            "FROM:<@first.test,@next.test:user@example.test>",
            "user@example.test",
        ),
        ("FROM:<\"\"@example.test>", "\"\"@example.test"),
        ("FROM:<\"a>b\"@example.test>", "\"a>b\"@example.test"),
        ("FROM:<x@[IPv6:::1]>", "x@[IPv6:::1]"),
    ] {
        assert_eq!(path(wire, "FROM:", true).unwrap().0, expected);
    }
    for wire in [
        "FROM:<x@example.test>junk",
        "FROM:<x@example.test>\tSIZE=1",
        "FROM:<x..y@example.test>",
        "FROM:<Name <x@example.test>>",
        "FROM:<x@[999.0.0.1]>",
        "FROM:<@bad_domain:x@example.test>",
        "FROM:<é@example.test>",
        "FROM:<@first.test:>",
        "FROM: <x@example.test>",
        "FROM :<x@example.test>",
    ] {
        assert!(path(wire, "FROM:", true).is_none(), "{wire}");
    }
}

#[test]
fn retained_recipients_fit_the_actual_receipt_codec() {
    fixture(|routes| {
        let mut s = session(routes);
        s.settings.recipients = MAX_RECIPIENTS as usize;
        command(&mut s, "EHLO sender.test\r\n", "250-");
        command(&mut s, "MAIL FROM:<>\r\n", "250 ");
        let address = r#""\P\o\S\t\M\a\S\t\E\r"@example.test"#;
        let count = (MAX_RECEIPT_BYTES - 4) / (4 + address.len());
        // Use the longest equivalent postmaster spelling this fixture accepts.
        assert!(count < MAX_RECIPIENTS as usize);
        for _ in 0..count {
            command(&mut s, &format!("RCPT TO:<{address}>\r\n"), "250 ");
        }
        command(&mut s, &format!("RCPT TO:<{address}>\r\n"), "452 ");
        let e = s.envelope().unwrap();
        let recipients: Vec<_> = e
            .recipients
            .iter()
            .map(|recipient| recipient.address.as_str())
            .collect();
        let mut output = [0; MAX_RECEIPT_BYTES];
        let receipt =
            crate::format::row::ReceiptRecipients::encode(&recipients, &mut output).unwrap();
        assert_eq!(receipt.count() as usize, count);
    });
}

#[test]
fn trace_allowance_reduces_size_offer_but_not_the_storage_reservation() {
    fixture(|routes| {
        let settings = || Settings {
            allocation: &ALLOCATION,
            hostname: "mx.example.test",
            message_bytes: MAX_MESSAGE_BYTES,
            trace_bytes: 1024,
            recipients: 100,
            starttls: false,
        };
        for (trace, recipients) in [
            (0, 100),
            (MAX_MESSAGE_BYTES, 100),
            (MAX_MESSAGE_BYTES + 1, 100),
            (1024, 99),
            (1024, 1001),
        ] {
            let mut config = settings();
            config.trace_bytes = trace;
            config.recipients = recipients;
            assert!(matches!(Session::new(routes, config), Err(Error::Invalid)));
        }
        let mut s = Session::new(routes, settings()).unwrap();
        s.reply_sent().unwrap();
        let incoming = MAX_MESSAGE_BYTES - 1024;
        assert_eq!(s.incoming_limit(), incoming);
        s.feed(b"EHLO sender.test\r\n").unwrap();
        assert!(reply(&s).contains(&format!("250-SIZE {incoming}\r\n")));
        s.reply_sent().unwrap();
        command(
            &mut s,
            &format!("MAIL FROM:<> SIZE={}\r\n", incoming + 1),
            "552 ",
        );
        command(&mut s, &format!("MAIL FROM:<> SIZE={incoming}\r\n"), "250 ");
        command(&mut s, "RCPT TO:<postmaster>\r\n", "250 ");
        s.feed(b"DATA\r\n").unwrap();
        assert_eq!(
            s.pending(),
            Pending::BeginData {
                maximum_bytes: MAX_MESSAGE_BYTES
            }
        );
    });
}

#[test]
fn temporary_data_refusal_precedes_the_service_close_notice() {
    fixture(|routes| {
        let mut s = session(routes);
        begin(&mut s, "");
        s.feed(b".\r\n").unwrap();
        assert_eq!(s.service_unavailable(), Err(Error::Conflict));
        s.committed(Err(CommitFailure::Rejected(Error::Forbidden)))
            .unwrap();
        assert!(reply(&s).starts_with("451 "));
        assert_eq!(s.service_unavailable(), Err(Error::Conflict));
        s.reply_sent().unwrap();
        s.service_unavailable().unwrap();
        assert!(reply(&s).starts_with("421 4.3.2 "));
        assert_eq!(s.feed(b"MAIL FROM:<>\r\n"), Err(Error::Conflict));
        s.reply_sent().unwrap();
        assert_eq!(s.pending(), Pending::Closed);
        let mut s = session(routes);
        s.feed(b"NO").unwrap();
        assert_eq!(s.service_unavailable(), Err(Error::Conflict));
        s.abort();
        assert_eq!(s.pending(), Pending::Closed);
    });
}

#[test]
fn command_lengths_follow_base_and_extended_limits() {
    fixture(|routes| {
        for (length, extended, prefix, code, closed) in [
            (512, false, "NOOP ", "250 ", false),
            (513, false, "NOOP ", "500 ", false),
            (554, true, "MAIL FROM:<> SIZE=1 ", "250 ", false),
            (554, false, "MAIL FROM:<> ", "500 ", false),
            (555, true, "MAIL FROM:<> SIZE=1 ", "500 ", true),
        ] {
            let mut s = session(routes);
            command(
                &mut s,
                if extended {
                    "EHLO sender.test\r\n"
                } else {
                    "HELO sender.test\r\n"
                },
                "250",
            );
            let line = format!("{prefix}{}\r\n", " ".repeat(length - 2 - prefix.len()));
            assert_eq!(line.len(), length);
            s.feed(line.as_bytes()).unwrap();
            assert!(reply(&s).starts_with(code), "{}", reply(&s));
            assert_eq!(
                matches!(s.pending(), Pending::Reply { close: true, .. }),
                closed
            );
        }
    });
}

#[test]
fn command_control_octets_and_tls_policy_refusals() {
    fixture(|routes| {
        for input in [b"NOOP\0\r\n".as_slice(), b"NOOP\xff\r\n"] {
            let mut s = session(routes);
            s.feed(input).unwrap();
            assert_eq!(reply(&s), "501 5.5.2 Invalid command framing\r\n");
            assert!(matches!(s.pending(), Pending::Reply { close: true, .. }));
        }
        let mut s = session(routes);
        s.settings.starttls = false;
        s.feed(b"EHLO sender.test\r\n").unwrap();
        assert!(!reply(&s).contains("STARTTLS"));
        s.reply_sent().unwrap();
        command(&mut s, "STARTTLS\r\n", "502 ");
        let mut s = session(routes);
        command(&mut s, "EHLO sender.test\r\n", "250-");
        command(&mut s, "MAIL FROM:<>\r\n", "250 ");
        command(&mut s, "STARTTLS\r\n", "503 ");
    });
}

#[test]
fn pending_debug_never_formats_the_raw_message_bytes() {
    fixture(|routes| {
        let mut s = session(routes);
        begin(&mut s, "");
        s.feed(b"private mail content\r\n").unwrap();
        assert_eq!(format!("{:?}", s.pending()), "Data(<redacted>)");
    });
}

#[test]
fn accepted_mail_limit_survives_rset_ehlo_and_tls_reset() {
    fixture(|routes| {
        let mut s = session(routes);
        command(&mut s, "EHLO sender.test\r\n", "250-");
        for n in 0..100 {
            command(&mut s, "MAIL FROM:<>\r\n", "250 ");
            command(&mut s, "RSET\r\n", "250 ");
            if n == 49 {
                assert_eq!(s.feed(b"STARTTLS\r\n").unwrap(), 10);
                s.tls_established().unwrap();
                command(&mut s, "EHLO after.test\r\n", "250-");
            }
        }
        command(&mut s, "MAIL FROM:<>\r\n", "421 ");
        assert_eq!(s.pending(), Pending::Closed);
    });
}

#[test]
fn multi_account_envelope_requires_complete_commit_set() {
    let other = AccountId::from_bytes([3; 16]);
    let mut text = [0; 1024];
    let mut domains = [DomainSlot::EMPTY; 1];
    let mut aliases = [AliasSlot::EMPTY; 3];
    let at = Location {
        line: NonZeroU32::new(1).unwrap(),
        column: 1,
    };
    let mut builder = Builder::new(&mut text, &mut domains, &mut aliases).unwrap();
    builder.account(ACCOUNT, at).unwrap();
    builder.account(other, at).unwrap();
    builder.postmaster(ACCOUNT, at).unwrap();
    builder.domain("example.test", at).unwrap();
    builder.alias("Alice@example.test", ACCOUNT, at).unwrap();
    builder.alias("alias@example.test", ACCOUNT, at).unwrap();
    builder.alias("second@example.test", other, at).unwrap();
    let routing = builder.finish().unwrap();
    for complete in [false, true] {
        let mut s = session(&routing);
        command(&mut s, "EHLO sender.test\r\n", "250-");
        command(&mut s, "MAIL FROM:<>\r\n", "250 ");
        command(&mut s, "RCPT TO:<second@example.test>\r\n", "250 ");
        command(&mut s, "RCPT TO:<Alice@example.test>\r\n", "250 ");
        command(&mut s, "RCPT TO:<alias@example.test>\r\n", "250 ");
        command(&mut s, "RCPT TO:<outside@external.test>\r\n", "550 ");
        command(&mut s, "RCPT TO:<unknown@example.test>\r\n", "550 ");
        assert_eq!(s.envelope().unwrap().recipients.len(), 3);
        assert_eq!(s.envelope().unwrap().recipients[0].account, other);
        s.feed(b"DATA\r\n").unwrap();
        s.data_ready(Ok(())).unwrap();
        s.reply_sent().unwrap();
        s.feed(b".\r\n").unwrap();
        let mut commits = vec![receipt()];
        if complete {
            commits.push(Commit {
                account: other,
                ..receipt()
            });
        }
        s.committed(Ok(Commits::new(commits).unwrap())).unwrap();
        if complete {
            assert!(reply(&s).starts_with("250 "));
        } else {
            assert_eq!(s.pending(), Pending::Closed);
        }
    }
    assert_eq!(Commits::new([receipt(), receipt()]), Err(Error::Invalid));
    assert_eq!(Commits::new([]), Err(Error::Invalid));
}

#[test]
fn recipient_checks_refuse_only_their_own_account() {
    let other = AccountId::from_bytes([3; 16]);
    let mut text = [0; 1024];
    let mut domains = [DomainSlot::EMPTY; 1];
    let mut aliases = [AliasSlot::EMPTY; 3];
    let at = Location {
        line: NonZeroU32::new(1).unwrap(),
        column: 1,
    };
    let mut builder = Builder::new(&mut text, &mut domains, &mut aliases).unwrap();
    builder.account(ACCOUNT, at).unwrap();
    builder.account(other, at).unwrap();
    builder.postmaster(ACCOUNT, at).unwrap();
    builder.domain("example.test", at).unwrap();
    builder.alias("Alice@example.test", ACCOUNT, at).unwrap();
    builder.alias("alias@example.test", ACCOUNT, at).unwrap();
    builder.alias("second@example.test", other, at).unwrap();
    let routing = builder.finish().unwrap();
    let mut s = session(&routing);
    command(&mut s, "EHLO sender.test\r\n", "250-");
    command(&mut s, "MAIL FROM:<> SIZE=1200\r\n", "250 ");
    for (check, reply_text, reason) in [
        (
            Ok(Check::Full),
            "452 4.2.2 Mailbox full\r\n",
            "mailbox_full",
        ),
        (
            Ok(Check::ExceedsQuota),
            "552 5.2.3 Message exceeds mailbox quota\r\n",
            "mailbox_quota",
        ),
        (
            Ok(Check::Unavailable),
            "450 4.2.1 Mailbox unavailable\r\n",
            "mailbox_unavailable",
        ),
        (
            Err(Error::Busy),
            "451 4.3.0 Recipient check unavailable\r\n",
            "recipient_check_unavailable",
        ),
    ] {
        s.feed(b"RCPT TO:<second@example.test>\r\n").unwrap();
        assert_eq!(
            s.pending(),
            Pending::Recipient {
                account: other,
                declared_bytes: Some(1200)
            }
        );
        assert_eq!(s.feed(b"NOOP\r\n"), Err(Error::Conflict));
        assert_eq!(s.data_ready(Ok(())), Err(Error::Conflict));
        s.recipient_checked(check).unwrap();
        assert_eq!(reply(&s), reply_text);
        let refusal = s.rejection().unwrap();
        assert_eq!(refusal.reason(), reason);
        assert_eq!(refusal.recipient(), Some(("second@example.test", false)));
        s.reply_sent().unwrap();
        assert!(s.envelope().unwrap().recipients.is_empty());
        // The same account is answered again without another check.
        s.feed(b"RCPT TO:<second@example.test>\r\n").unwrap();
        assert_eq!(reply(&s), reply_text);
        assert_eq!(s.rejection().unwrap().reason(), reason);
        s.reply_sent().unwrap();
        // A new transaction checks it afresh.
        command(&mut s, "RSET\r\n", "250 ");
        command(&mut s, "MAIL FROM:<> SIZE=1200\r\n", "250 ");
    }
    assert_eq!(
        s.recipient_checked(Ok(Check::Accepted)),
        Err(Error::Conflict)
    );
    s.feed(b"RCPT TO:<Alice@example.test>\r\n").unwrap();
    assert!(matches!(s.pending(), Pending::Recipient { account, .. } if account == ACCOUNT));
    s.recipient_checked(Ok(Check::Accepted)).unwrap();
    assert_eq!(reply(&s), "250 2.1.5 Recipient accepted\r\n");
    s.reply_sent().unwrap();
    // A further address of a checked account needs no second check.
    s.feed(b"RCPT TO:<alias@example.test>\r\n").unwrap();
    assert_eq!(reply(&s), "250 2.1.5 Recipient accepted\r\n");
    s.reply_sent().unwrap();
    command(&mut s, "RCPT TO:<second@example.test>\r\n", "250 ");
    assert_eq!(s.envelope().unwrap().recipients.len(), 3);
    s.feed(b"DATA\r\n").unwrap();
    s.data_ready(Ok(())).unwrap();
    s.reply_sent().unwrap();
    s.feed(b".\r\n").unwrap();
    // The account whose quota refused the message at DATA holds a notice.
    let noticed = Commit {
        account: other,
        ..receipt()
    };
    s.committed(Ok(Commits::with_notices([receipt()], [noticed]).unwrap()))
        .unwrap();
    assert!(reply(&s).starts_with("250 "));
    assert_eq!(
        Commits::with_notices([], [noticed]),
        Err(Error::Invalid),
        "a notice alone is no delivery"
    );
    assert_eq!(
        Commits::with_notices([receipt()], [receipt()]),
        Err(Error::Invalid)
    );
    // Abort discards an offered recipient awaiting its check.
    s.reply_sent().unwrap();
    command(&mut s, "MAIL FROM:<>\r\n", "250 ");
    s.feed(b"RCPT TO:<second@example.test>\r\n").unwrap();
    s.abort();
    assert_eq!(s.pending(), Pending::Closed);
}

#[test]
fn data_write_refusal_keeps_a_recipient_shaped_body_line_out_of_diagnostics() {
    fixture(|routes| {
        let mut s = session(routes);
        begin(&mut s, "");
        s.feed(b"RCPT TO:<leak@example.test>\r\n").unwrap();
        assert!(matches!(s.pending(), Pending::Data(_)));
        s.data_written(Err(Error::Deadline)).unwrap();
        assert_eq!(reply(&s), "451 4.3.0 Delivery temporarily unavailable\r\n");
        let refusal = s.rejection().unwrap();
        assert_eq!(refusal.reason(), "delivery_unavailable");
        assert_eq!(refusal.recipient(), None);
    });
}

#[test]
fn data_refusals_have_content_free_diagnostics() {
    fixture(|routes| {
        for (input, reason) in [
            (b"private\n".to_vec(), "invalid_data_framing"),
            (b"private\0\r\n".to_vec(), "invalid_data_framing"),
            (vec![b'\n'; 1002], "invalid_data_framing"),
        ] {
            let mut s = session(routes);
            begin(&mut s, "");
            s.feed(&input).unwrap();
            let Pending::Reply { bytes, close } = s.pending() else {
                panic!("missing refusal")
            };
            assert!(close);
            let refusal = Rejection::from_reply(bytes).unwrap();
            assert_eq!(refusal.status(), 554);
            assert_eq!(refusal.reason(), reason);
        }
        assert_eq!(
            Rejection::from_reply(b"250 2.0.0 Message accepted\r\n"),
            None
        );
    });
}

#[test]
fn rate_limit_refuses_the_next_mail_and_charges_only_acceptance() {
    crate::performance::tests::with_isolated_counters(check_rate_refusal);
}

fn check_rate_refusal() {
    fixture(|routes| {
        let mut s = session(routes);
        begin(&mut s, "");
        // A decision made mid-transaction leaves that transaction alone.
        s.set_rate_limited(true);
        assert_eq!(s.feed(b"body\r\n").unwrap(), 6);
        assert!(matches!(s.pending(), Pending::Data(b"body\r\n")));
        s.data_written(Ok(())).unwrap();
        s.feed(b".\r\n").unwrap();
        assert_eq!(s.take_accepted(), None);
        s.committed(Ok(Commits::new([receipt()]).unwrap())).unwrap();
        assert!(reply(&s).starts_with("250 2.0.0"));
        s.reply_sent().unwrap();
        assert_eq!(s.take_accepted(), Some(Charge::accepted(6)));
        assert_eq!(s.take_accepted(), None);
        let refused = || {
            crate::performance::snapshot(crate::performance::Phase::SmtpRateRefused)
                .unwrap()
                .busy
        };
        let before = refused();
        s.feed(b"MAIL FROM:<>\r\n").unwrap();
        assert_eq!(refused() - before, 1);
        assert_eq!(
            reply(&s),
            "421 4.7.0 Too much mail from this address, try again later\r\n"
        );
        assert_eq!(s.rejection().unwrap().reason(), "rate_limited");
        assert_eq!(s.rejection().unwrap().status(), 421);
        assert!(s.envelope().is_none());
        s.reply_sent().unwrap();
        assert_eq!(s.pending(), Pending::Closed);

        // Refused, uncertain and unreportable deliveries are not charged.
        for outcome in [
            Err(CommitFailure::Indeterminate(Error::Busy)),
            Ok(Commit {
                account: AccountId::from_bytes([9; 16]),
                ..receipt()
            }),
        ] {
            let mut s = session(routes);
            begin(&mut s, "");
            s.feed(b".\r\n").unwrap();
            s.committed(outcome.map(|commit| Commits::new([commit]).unwrap()))
                .unwrap();
            assert_eq!(s.take_accepted(), None);
        }
        // A cleared decision admits MAIL.
        let mut s = session(routes);
        begin(&mut s, "");
        s.feed(b".\r\n").unwrap();
        s.committed(Err(CommitFailure::Rejected(Error::Quota)))
            .unwrap();
        // A quota refusal at the dot is temporary and names no recipient.
        assert_eq!(reply(&s), "452 4.2.2 Recipient mailbox full\r\n");
        let refusal = s.rejection().unwrap();
        assert_eq!(refusal.reason(), "message_mailbox_full");
        assert_eq!(refusal.recipient(), None);
        s.reply_sent().unwrap();
        assert_eq!(s.take_accepted(), None);
        s.set_rate_limited(true);
        s.set_rate_limited(false);
        command(&mut s, "MAIL FROM:<>\r\n", "250 ");
    });
}

#[cfg(test)]
mod data_envelope_diagnostics {
    use super::*;
    #[test]
    fn malformed_data_retains_only_its_current_envelope_for_diagnostics() {
        fixture(|routes| {
            for malformed in [b"private\n".as_slice(), b"private\rX", b"private\0"] {
                for sender in ["", "sender@remote.test"] {
                    let mut s = session(routes);
                    command(&mut s, "EHLO remote.test\r\n", "250-");
                    command(&mut s, "MAIL FROM:<old@remote.test>\r\n", "250 ");
                    command(&mut s, "RCPT TO:<alias@example.test>\r\n", "250 ");
                    command(&mut s, "RSET\r\n", "250 ");
                    command(&mut s, &format!("MAIL FROM:<{sender}>\r\n"), "250 ");
                    command(&mut s, "RCPT TO:<Alice@example.test>\r\n", "250 ");
                    command(&mut s, "RCPT TO:<\"a>b\"@example.test>\r\n", "250 ");
                    assert!(s.rejected_envelope().is_none());
                    s.feed(b"DATA\r\n").unwrap();
                    s.data_ready(Ok(())).unwrap();
                    s.reply_sent().unwrap();
                    for byte in malformed {
                        s.feed(std::slice::from_ref(byte)).unwrap();
                    }
                    assert_eq!(s.rejection().unwrap().reason(), "invalid_data_framing");
                    assert!(s.envelope().is_none());
                    let diagnostic = s.rejected_envelope().unwrap();
                    assert_eq!(diagnostic.reverse_path, sender);
                    assert_eq!(diagnostic.recipients.len(), 2);
                    assert_eq!(diagnostic.recipients[0].address, "Alice@example.test");
                    assert_eq!(diagnostic.recipients[1].address, "\"a>b\"@example.test");
                    assert_eq!(
                        EnvelopeAddress::new(diagnostic, None).unwrap().text(),
                        sender
                    );
                    assert_eq!(
                        s.feed(b"RCPT TO:<leak@example.test>\r\n"),
                        Err(Error::Conflict)
                    );
                    s.abort();
                    assert!(s.rejected_envelope().is_none());
                }
            }
            let mut s = session(routes);
            begin(&mut s, "BODY=8BITMIME");
            s.feed(b"private body\r\n").unwrap();
            s.message_too_large().unwrap();
            assert_eq!(s.rejection().unwrap().reason(), "headers_too_large");
            assert!(s.rejected_envelope().is_some());
            assert!(s.envelope().is_none());
        });
    }

    #[test]
    fn envelope_address_diagnostics_validate_and_bound_public_fields() {
        let mut envelope = Envelope {
            ehlo: "not logged".into(),
            reverse_path: "".into(),
            recipients: vec![],
            eight_bit: false,
            declared_bytes: None,
        };
        let null = EnvelopeAddress::new(&envelope, None).unwrap();
        assert_eq!(null.text(), "");
        assert!(!null.truncated());
        envelope.reverse_path = format!("{}@{}.test", "a".repeat(64), "b".repeat(63));
        let long = EnvelopeAddress::new(&envelope, None).unwrap();
        assert_eq!(long.text(), &envelope.reverse_path[..96]);
        assert!(long.truncated());
        assert!(!format!("{long:?}").contains(&"a".repeat(64)));
        for invalid in [
            "bad\naddress@example.test",
            "bad address@example.test",
            "x@example.test> AUTH secret",
            "é@example.test",
        ] {
            envelope.reverse_path = invalid.into();
            assert!(EnvelopeAddress::new(&envelope, None).is_none());
        }
        for _ in 0..5 {
            envelope.recipients.push(Recipient {
                account: ACCOUNT,
                address: "alias@example.test".into(),
            });
        }
        let last = EnvelopeAddress::new(&envelope, Some(3)).unwrap();
        assert_eq!(last.recipients(), 5);
        assert_eq!(last.index(), Some(3));
        assert!(EnvelopeAddress::new(&envelope, Some(4)).is_none());
    }
}
