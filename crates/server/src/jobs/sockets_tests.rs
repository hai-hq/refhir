use std::sync::Arc;
use std::time::Instant;

use super::{Note, Sockets, SOCKET_QUEUE};
use refhir_types::Timestamp;

fn note(body: &str) -> Note {
    Note {
        ts: Timestamp::ZERO,
        event: Arc::from("event"),
        body: body.to_owned().into(),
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
    assert_eq!(first.try_recv().as_deref(), Some("one"));
    assert_eq!(second.try_recv().as_deref(), Some("one"));
}

#[test]
fn a_closed_listener_is_let_go() {
    let sockets = Sockets::default();
    let closed = sockets.register("sub".into());
    drop(closed);
    let mut open = sockets.register("sub".into());
    sockets.notify("sub", &[note("two")]);
    assert_eq!(open.try_recv().as_deref(), Some("two"));
    assert_eq!(sockets.0.lock().unwrap()["sub"].len(), 1);
}

#[test]
fn a_listener_that_does_not_read_is_let_go_without_holding_up_the_others() {
    let sockets = Sockets::default();
    let mut stalled = sockets.register("sub".into());
    let mut reading = sockets.register("sub".into());
    let batch: Vec<Note> = (0..SOCKET_QUEUE).map(|_| note("n")).collect();
    let started = Instant::now();
    sockets.notify("sub", &batch);
    while reading.try_recv().is_some() {}
    sockets.notify("sub", &[note("last")]);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "delivery waited for a client"
    );
    assert_eq!(reading.try_recv().as_deref(), Some("last"));
    assert_eq!(sockets.0.lock().unwrap()["sub"].len(), 1);
    let mut queued = 0;
    while stalled.try_recv().is_some() {
        queued += 1;
    }
    assert_eq!(queued, SOCKET_QUEUE, "what was queued before it was let go");
}
