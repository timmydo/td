#![allow(clippy::unwrap_used)]
use std::num::NonZeroU64;
use td_desktop_protocol::{
    Output, Position, Reply, Request, MAX_PIXELS, MAX_REPLY, MAX_REQUEST, MAX_TEXT,
};

const OUTPUT: Output = Output(NonZeroU64::MIN);
const AT: Position = Position {
    output: OUTPUT,
    x: 300,
    y: 200,
};

#[test]
fn input_transitions_and_clipboard_round_trip() {
    for request in [
        Request::Frame,
        Request::SizedFrame {
            width: 1277,
            height: 699,
        },
        Request::Key {
            code: 42,
            down: true,
        },
        Request::Key {
            code: 42,
            down: false,
        },
        Request::Pointer { at: AT, buttons: 7 },
        Request::Scroll {
            at: AT,
            x: -2,
            y: 1,
        },
        Request::ReleaseAll,
        Request::ReadText,
        Request::AgentAnswer { cancel: false },
        Request::AgentAnswer { cancel: true },
        Request::PrepareText,
        Request::WriteText {
            revision: 123,
            text: "two\n行",
        },
        Request::WriteText {
            revision: 9,
            text: "",
        },
    ] {
        let mut message = request.with_bytes(|fields| fields.concat()).unwrap();
        assert_eq!(Request::decode(&message).unwrap(), request);
        if !matches!(request, Request::WriteText { .. }) {
            for length in 0..message.len() {
                assert!(Request::decode(message.get(..length).unwrap()).is_err());
            }
            message.push(0);
            assert!(Request::decode(&message).is_err());
        }
    }
}

#[test]
fn frame_extent_and_payload_must_agree_exactly() {
    let pixels = [0xd2; 24];
    let frame = Reply::Frame {
        output: OUTPUT,
        width: 3,
        height: 2,
        pixels: &pixels,
    };
    let mut message = frame
        .with_bytes(|fields| {
            assert!(std::ptr::eq(*fields.last().unwrap(), pixels.as_slice()));
            fields.concat()
        })
        .unwrap();
    assert_eq!(Reply::decode(&message).unwrap(), frame);
    for length in 0..message.len() {
        assert!(Reply::decode(message.get(..length).unwrap()).is_err());
    }
    message.push(0);
    assert!(Reply::decode(&message).is_err());
    for (width, height) in [(3, 1), (0, 0), (u16::MAX, u16::MAX)] {
        let bad = Reply::Frame {
            output: OUTPUT,
            width,
            height,
            pixels: &pixels,
        };
        let mut emitted = false;
        assert!(bad.with_bytes(|_| emitted = true).is_err());
        assert!(!emitted);
    }
    for (width, height) in [(0, 1), (1, 0), (u16::MAX, u16::MAX)] {
        let mut emitted = false;
        assert!(Request::SizedFrame { width, height }
            .with_bytes(|_| emitted = true)
            .is_err());
        assert!(!emitted);
        let [a, b] = width.to_be_bytes();
        let [c, d] = height.to_be_bytes();
        assert!(Request::decode(&[9, a, b, c, d]).is_err());
    }
    assert_eq!(MAX_REPLY, 13 + 4 * MAX_PIXELS);
}

#[test]
fn text_limit_is_in_bytes_and_invalid_utf8_is_refused() {
    let mut text = "é".repeat(MAX_TEXT / 2);
    let mut message = (Request::WriteText {
        revision: 77,
        text: &text,
    })
    .with_bytes(|fields| {
        assert!(std::ptr::eq(*fields.last().unwrap(), text.as_bytes()));
        fields.concat()
    })
    .unwrap();
    assert_eq!(message.len(), MAX_TEXT + 9);
    assert_eq!(
        Request::decode(&message).unwrap(),
        (Request::WriteText {
            revision: 77,
            text: &text
        })
    );
    text.push('x');
    message.push(b'x');
    assert!(Request::decode(&message).is_err());
    let mut emitted = false;
    assert!((Request::WriteText {
        revision: 77,
        text: &text
    })
    .with_bytes(|_| emitted = true)
    .is_err());
    assert!(Reply::Text(&text).with_bytes(|_| emitted = true).is_err());
    assert!(!emitted);
    assert!(Request::decode(&[7, 0xff]).is_err());
    assert!(Reply::decode(&[4, 0xff]).is_err());
}

#[test]
fn reply_status_text_and_unknown_discriminants() {
    for reply in [
        Reply::Revision(123),
        Reply::Applied,
        Reply::Unavailable,
        Reply::StaleOutput,
        Reply::Text("plain\ntext"),
    ] {
        let bytes = reply.with_bytes(|fields| fields.concat()).unwrap();
        assert_eq!(Reply::decode(&bytes).unwrap(), reply);
    }
    for bytes in [&[0u8][..], &[255], &[1, 0]] {
        assert!(Request::decode(bytes).is_err());
        assert!(Reply::decode(bytes).is_err());
    }
    let mut emitted = false;
    assert!(Request::Pointer { at: AT, buttons: 8 }
        .with_bytes(|_| emitted = true)
        .is_err());
    assert!(!emitted);
    assert!(Request::decode(&[2, 0, 42, 2]).is_err());
    assert!(Request::decode(&[3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]).is_err());
}

#[test]
fn desktop_prompts_accept_printable_text_or_one_bounded_clip() {
    let pcm = vec![0; td_desktop_protocol::MAX_VOICE];
    let legacy = [b'x'; 512];
    let old = Request::Spoken(&legacy, pcm.get(..3200).unwrap());
    let bytes = old.with_bytes(|f| f.concat()).unwrap();
    assert_eq!(bytes.first(), Some(&12));
    assert_eq!(Request::decode(&bytes), Ok(old));
    let mut words = [b'x'; td_desktop_protocol::MAX_PROMPT];
    let spoken = Request::Spoken(&words, &pcm);
    let mut message = spoken.with_bytes(|f| f.concat()).unwrap();
    assert_eq!(message.len(), MAX_REQUEST);
    assert_eq!(Request::decode(&message), Ok(spoken));
    *message.get_mut(3).unwrap() = 0;
    assert!(Request::decode(&message).is_err());
    words.fill(b' ');
    assert!(Request::Spoken(&words, &pcm).with_bytes(|_| ()).is_err());
    let request = Request::Prompt(&[b'x'; td_desktop_protocol::MAX_PROMPT]);
    assert_eq!(
        Request::decode(&request.with_bytes(|f| f.concat()).unwrap()),
        Ok(request)
    );
    for bad in [
        b"".as_slice(),
        b" ",
        b"ab\0c",
        b"x\ny",
        &[b'x'; td_desktop_protocol::MAX_PROMPT + 1],
    ] {
        assert!(Request::Prompt(bad).with_bytes(|_| ()).is_err());
    }
    for bad_mode in [0, 2] {
        let request = Request::Voice(&pcm);
        let mut message = request.with_bytes(|f| f.concat()).unwrap();
        assert_eq!(Request::decode(&message), Ok(request));
        message.push(0);
        assert!(Request::decode(&message).is_err());
        message.truncate(3203);
        assert!(Request::decode(&message).is_err());
        message.truncate(3202);
        *message.get_mut(1).unwrap() = bad_mode;
        assert!(Request::decode(&message).is_err());
    }
}
