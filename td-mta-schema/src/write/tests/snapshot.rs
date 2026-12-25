use super::{budget, connect, parsed};
use crate::snapshot::{service, singleton, Error};
use crate::write::Role;
use td_db_client::client::{Error as ClientError, Refusal};
use td_db_client::wire::Answer;
use td_db_client::TransportError;

const SNAP: Answer<'static> = Answer::Snapshot {
    commit_seq: 7,
    now_ms: 17,
};
const ONE: Answer<'static> = done(1, false);
const EPOCH: [u8; 16] = [3; 16];

const fn done(rows: u32, partial: bool) -> Answer<'static> {
    Answer::Done {
        partial,
        rows,
        work: 1,
        continuation: if partial { &[7] } else { &[] },
    }
}

/// The null bitmap, the epoch and the barrier.
fn admission(epoch: u8, blocked: u8) -> Vec<u8> {
    [&[0][..], &[epoch; 16], &[blocked]].concat()
}

#[test]
fn a_service_reads_only_the_expected_store_in_service() {
    use Answer::{Ended, Rows};
    let s = parsed(&budget());
    let check = |replies: &[Answer<'_>]| {
        let mut db = connect(&s, Role::Receive, 1, replies);
        let mut read = false;
        let result = service(&mut db, 5000, &EPOCH, |_| {
            read = true;
            Ok(())
        });
        assert_eq!(read, result.is_ok());
        result
    };
    let (open, blocked) = (admission(3, 0), admission(3, 1));
    assert_eq!(check(&[SNAP, Rows(&open), ONE, Ended]), Ok(()));
    assert_eq!(
        check(&[SNAP, Rows(&blocked), ONE, Ended]),
        Err(Error::Blocked)
    );
    // Another epoch says so even while that store is blocked.
    for barrier in [0, 1] {
        assert_eq!(
            check(&[SNAP, Rows(&admission(4, barrier)), ONE, Ended]),
            Err(Error::Epoch)
        );
    }
    assert_eq!(
        check(&[SNAP, done(0, false), Ended]),
        Err(Error::Uninitialized)
    );
    let two = [SNAP, Rows(&open), Rows(&open), done(2, false), Ended];
    assert_eq!(check(&two), Err(Error::Integrity));
    // A page the store cut short goes on, and may have no row at all.
    let later = [SNAP, done(0, true), Rows(&open), ONE, Ended];
    assert_eq!(check(&later), Ok(()));
    let page = done(1, true);
    let partial = [SNAP, Rows(&open), page, Rows(&open), ONE, Ended];
    assert_eq!(check(&partial), Err(Error::Integrity));
}

#[test]
fn a_client_error_ends_the_connection_and_keeps_its_text() {
    let s = parsed(&budget());
    let mut db = connect(&s, Role::Frontend, 1, &[SNAP]);
    assert_eq!(
        service(&mut db, 5000, &EPOCH, |_| Ok(())),
        Err(Error::Client(ClientError::Receive(TransportError::Closed)))
    );
    let open = admission(3, 0);
    let replies = [
        SNAP,
        Answer::Rows(&open),
        ONE,
        Answer::Busy("snapshot expired"),
        Answer::Ended,
    ];
    let mut db = connect(&s, Role::Frontend, 1, &replies);
    let result = service(&mut db, 5000, &EPOCH, |db| {
        singleton(db, "selection_state", &[], |_| Ok(()))
    });
    assert_eq!(
        result,
        Err(Error::Client(ClientError::Refused(Refusal::Busy)))
    );
    assert_eq!(db.message(), "snapshot expired");
    // Hello, Begin and two queries, but no End.
    assert_eq!(db.client.into_transport().sent.len(), 4);
}
