#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

use td_alloc::Budget;
use td_js_web::{
    content::{Error, Frame, FromPeer, Header, Message},
    TaskPhase,
};
use td_web_site::control::{Activity, Command, Control};

fn command(b: &Budget, document: u64, request: u64, message: Message<'_>) -> Command {
    let packet = Frame {
        document,
        request,
        message,
    }
    .encode()
    .unwrap();
    let mut cmd = Command::new(b, &packet.header).unwrap();
    cmd.body()
        .copy_from_slice(&[packet.first, packet.second].concat());
    cmd
}

#[test]
fn stop_matches_one_request_and_warning_survives_suspension() {
    let b = Budget::new(1 << 20).unwrap();
    let signal = Activity::default();
    let mut q = Control::new(&b, 4, &signal).unwrap();
    q.submit(command(&b, 2, 3, Message::Timer)).unwrap();
    let active = q.take().unwrap();
    signal.phase(TaskPhase::Started, 0);
    signal.phase(TaskPhase::Suspended, 9);
    assert!(q.warning(9, 10).unwrap().is_none());
    let slow = q.warning(10, 10).unwrap().unwrap();
    let slow = Header::parse(&slow.header, FromPeer::Site)
        .unwrap()
        .decode(&[])
        .unwrap();
    assert_eq!(
        slow,
        Frame {
            document: 2,
            request: 3,
            message: Message::Slow
        }
    );
    assert!(q.warning(20, 10).unwrap().is_none());
    signal.phase(TaskPhase::Finished, 21);
    signal.phase(TaskPhase::Started, 22);
    assert!(q.warning(40, 10).unwrap().is_none());
    q.submit(command(&b, 1, 3, Message::Release)).unwrap();
    q.submit(command(&b, 2, 2, Message::Stop)).unwrap();
    assert!(!signal.cancelled());
    q.submit(command(&b, 2, 3, Message::Stop)).unwrap();
    assert!(signal.cancelled());
    assert!(q.take().is_none());
    assert!(!q.finish(&active).unwrap());
    assert_eq!(q.finish(&active), Err(Error::Stale));
}

#[test]
fn cancellation_reaches_queued_work_and_resets_for_the_next_tab() {
    let b = Budget::new(1 << 20).unwrap();
    let signal = Activity::default();
    let mut q = Control::new(&b, 3, &signal).unwrap();
    let load = Message::Load {
        url: "https://one.test/",
        markup: "<script>1</script>",
    };
    q.submit(command(&b, 1, 1, load)).unwrap();
    q.submit(command(&b, 2, 2, load)).unwrap();
    q.submit(command(&b, 1, 1, Message::Release)).unwrap();
    let first = q.take().unwrap();
    assert_eq!(first.frame().unwrap().message, load);
    assert!(signal.cancelled());
    assert!(!q.finish(&first).unwrap());
    let second = q.take().unwrap();
    assert!(!signal.cancelled());
    assert!(q.finish(&second).unwrap());
    let release = q.take().unwrap();
    assert_eq!(release.frame().unwrap().message, Message::Release);
    q.finish(&release).unwrap();
    assert!(q.take().is_none());
}

#[test]
fn exhaustion_disconnect_and_direction() {
    let b = Budget::new(1 << 20).unwrap();
    let signal = Activity::default();
    let mut q = Control::new(&b, 1, &signal).unwrap();
    q.submit(command(&b, 1, 2, Message::Paint)).unwrap();
    assert_eq!(
        q.submit(command(&b, 2, 3, Message::Timer)),
        Err(Error::Limit)
    );
    let active = q.take().unwrap();
    let bad = Frame {
        document: 1,
        request: 2,
        message: Message::Slow,
    }
    .encode()
    .unwrap();
    assert!(matches!(
        Command::new(&b, &bad.header),
        Err(Error::Direction)
    ));
    let tiny = Budget::new(Budget::metadata_bytes()).unwrap();
    let load = Frame {
        document: 3,
        request: 3,
        message: Message::Load {
            url: "https://one.test/",
            markup: "",
        },
    }
    .encode()
    .unwrap();
    assert!(matches!(
        Command::new(&tiny, &load.header),
        Err(Error::Memory)
    ));
    q.submit(command(&b, 2, 3, Message::Timer)).unwrap();
    q.close();
    assert!(q.closed() && signal.cancelled());
    assert!(!q.finish(&active).unwrap());
    assert!(q.take().is_none());
    assert_eq!(
        q.submit(command(&b, 1, 2, Message::Release)),
        Err(Error::Stale)
    );
}

#[test]
fn a_short_first_task_does_not_spend_the_next_tasks_allowance() {
    let b = Budget::new(1 << 20).unwrap();
    let signal = Activity::default();
    for limit in [0, 129] {
        assert!(matches!(
            Control::new(&b, limit, &signal),
            Err(Error::Limit)
        ));
    }
    for stop in [false, true] {
        let mut q = Control::new(&b, 2, &signal).unwrap();
        let mut invalid = command(
            &b,
            1,
            1,
            Message::Load {
                url: "https://site.test/",
                markup: "x",
            },
        );
        invalid.body().fill(255);
        assert_eq!(q.submit(invalid), Err(Error::Format));
        q.submit(command(&b, 1, 2, Message::Timer)).unwrap();
        let active = q.take().unwrap();
        signal.phase(TaskPhase::Started, 0);
        signal.phase(TaskPhase::Finished, 9);
        signal.phase(TaskPhase::Started, 10);
        assert!(q.warning(19, 10).unwrap().is_none());
        if stop {
            q.submit(command(&b, 1, 2, Message::Release)).unwrap();
        }
        assert_eq!(q.warning(20, 10).unwrap().is_none(), stop);
        assert_eq!(q.finish(&active).unwrap(), !stop);
    }
}
