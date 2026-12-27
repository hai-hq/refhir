use std::sync::Arc;
use std::time::Instant;

use super::{Note, Sockets};
use refhir_types::Timestamp;

fn note(body: &str) -> Note {
    Note {
        ts: Timestamp::ZERO,
        event: Arc::from("event"),
        body: Arc::from(body),
        at: Instant::now(),
        channel: 0,
    }
}

#[test]
fn a_second_listener_does_not_take_the_first_ones_notifications() {
    let sockets = Sockets::default();
    let mut first = sockets.register("sub".into());
    let mut second = sockets.register("sub".into());
    sockets.notify("sub", &[note("one")]);
    assert_eq!(first.try_recv().unwrap(), "one");
    assert_eq!(second.try_recv().unwrap(), "one");
}

#[test]
fn a_closed_listener_is_let_go() {
    let sockets = Sockets::default();
    let closed = sockets.register("sub".into());
    drop(closed);
    let mut open = sockets.register("sub".into());
    sockets.notify("sub", &[note("two")]);
    assert_eq!(open.try_recv().unwrap(), "two");
    assert_eq!(sockets.0.lock().unwrap()["sub"].len(), 1);
}
