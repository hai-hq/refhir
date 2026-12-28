//! Rest-hook notifications on their way out.
//!
//! Each Subscription has a lane of its own, which is sent in commit order by one thread at a time.
//! A few threads take turns at the lanes, so an endpoint that is slow or does not answer holds up
//! only its own notifications: not those of others, and not the matching of what is committed next.
//!
//! A notification that fails stays at the head of its lane, and nothing after it goes out until it
//! is delivered or given up on. Its retries back off, each lane on its own.
//!
//! A lane holds a limited number of notifications. Past that it remembers only which commits the
//! rest came from, and they are matched again, as of those commits, once the lane gets to them. So
//! a receiver can fall any distance behind and is still told of everything.
//!
//! Each lane knows the oldest commit it has not finished with. That is what delivery stores (see
//! `jobs::save_progress`), so a restart matches again what a lane had not sent.

use std::collections::{BTreeMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use refhir_types::Timestamp;

use super::{failure, http_post, notifications_of, Note, Outcome, Relay, Target, DELIVERY_STEP};

/// How many Subscriptions are sent to at once.
const WORKERS: usize = 16;

/// How many of those may be ones whose last notification failed. The rest are left to the others,
/// so that any number of endpoints that hang do not take every thread between them.
const FAILING_WORKERS: usize = 8;

/// How many notifications a lane holds before it remembers only their commits.
pub(super) const LANE: usize = 1024;

/// How long a thread stays with one Subscription while others wait for a turn. The Subscription is
/// read at the start of each turn, so this is also about how long `off` takes to be noticed.
const TURN: Duration = Duration::from_millis(250);

/// How a failed rest-hook notification is tried again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookRetry {
    /// Attempts in all before the notification is given up on.
    pub attempts: u8,
    /// The wait after the attempts made at once. It doubles with each attempt after that.
    pub backoff: Duration,
    /// The longest wait between two attempts.
    pub max_backoff: Duration,
}

impl Default for HookRetry {
    fn default() -> Self {
        Self {
            attempts: 8,
            backoff: Duration::from_millis(1500),
            max_backoff: Duration::from_secs(60),
        }
    }
}

/// Attempts made straight away, a moment apart, before a failed notification waits.
const QUICK_ATTEMPTS: u8 = 3;

impl HookRetry {
    /// The wait before the next attempt, after `made` attempts.
    fn wait(&self, made: u8) -> Duration {
        let doublings = u32::from(made.saturating_sub(QUICK_ATTEMPTS)).min(16);
        self.backoff
            .saturating_mul(1 << doublings)
            .min(self.max_backoff.max(self.backoff))
    }
}

#[derive(Default)]
pub(super) struct Outbox(Mutex<Lanes>);

#[derive(Default)]
struct Lanes {
    /// The Subscriptions that have something to send, by id.
    lanes: BTreeMap<String, Lane>,
    /// Those waiting for a turn, by whether their last notification failed.
    ready: VecDeque<String>,
    failing: VecDeque<String>,
    /// Threads at work, and how many of them are with a lane that was taken from `failing`.
    workers: usize,
    on_failing: usize,
}

#[derive(Default)]
struct Lane {
    /// The notification that failed and waits for another attempt. It goes before `waiting`.
    retry: Option<Hook>,
    waiting: VecDeque<Note>,
    /// Newer than all of `waiting`. While there is any, what is new is added to it.
    behind: Option<Behind>,
    failing: bool,
    /// In `ready` or `failing`, or having its turn.
    listed: bool,
    /// The oldest commit with a notification that is not delivered or given up on, and since when
    /// it waits. Kept while a turn has the notifications, so it never passes one in flight.
    oldest: Option<(Timestamp, Instant)>,
}

/// The commits after `after` and up to `to`, whose notifications are still to be matched.
#[derive(Clone, Copy)]
struct Behind {
    after: Timestamp,
    to: Timestamp,
    since: Instant,
}

/// One notification, and how sending it has gone.
struct Hook {
    note: Note,
    attempts: u8,
    /// Where it was sent when it failed.
    endpoint: String,
    /// Not sent again before this.
    due: Instant,
}

/// What a thread takes from a lane for a turn, and gives back what is left of.
#[derive(Default)]
struct Turn {
    retry: Option<Hook>,
    waiting: VecDeque<Note>,
    behind: Option<Behind>,
    /// How far into `behind` this turn has got.
    reached: Option<Timestamp>,
    /// Whether the last notification sent got through.
    delivered: Option<bool>,
    /// The database could not be read, so the lane waits for the next commit or tick.
    unreadable: bool,
}

/// A lane that has something left to send, for `/healthz?verbose=1` and the stored checkpoint.
pub(super) struct Pending {
    pub id: String,
    /// The oldest commit not finished with.
    pub oldest: Timestamp,
    pub waiting_ms: u64,
    pub failing: bool,
    /// Attempts made at the notification that waits for a retry.
    pub attempts: u8,
}

impl Lane {
    fn is_empty(&self) -> bool {
        self.retry.is_none() && self.waiting.is_empty() && self.behind.is_none()
    }

    fn has_work(&self, now: Instant) -> bool {
        match &self.retry {
            Some(hook) => hook.due <= now,
            None => !self.waiting.is_empty() || self.behind.is_some(),
        }
    }

    fn find_oldest(&self) -> Option<(Timestamp, Instant)> {
        let retry = self.retry.as_ref().map(|hook| (hook.note.ts, hook.note.at));
        let waiting = self.waiting.front().map(|note| (note.ts, note.at));
        let behind = self
            .behind
            .map(|behind| (behind.after.succ().unwrap_or(behind.to), behind.since));
        [retry, waiting, behind]
            .into_iter()
            .flatten()
            .min_by_key(|(ts, _)| *ts)
    }
}

impl Lanes {
    /// Gives the lane `id` a turn when its time comes, unless it is already waiting for one or has
    /// nothing to send yet.
    fn list(&mut self, id: &str) {
        let Some(lane) = self.lanes.get_mut(id) else {
            return;
        };
        if lane.listed || !lane.has_work(Instant::now()) {
            return;
        }
        lane.listed = true;
        let queue = if lane.failing {
            &mut self.failing
        } else {
            &mut self.ready
        };
        queue.push_back(id.to_string());
    }

    /// The next lane to have a turn, and whether it counts as a failing one.
    fn next(&mut self) -> Option<(String, bool)> {
        if self.on_failing < FAILING_WORKERS {
            if let Some(id) = self.failing.pop_front() {
                self.on_failing += 1;
                return Some((id, true));
            }
        }
        self.ready.pop_front().map(|id| (id, false))
    }
}

impl Outbox {
    /// Adds what the commits after `after` and up to `to` notify the Subscription `id` of, in
    /// order. Never waits. `in_error` is whether its `status` says its last notification failed.
    pub(super) fn add(
        &self,
        id: &str,
        in_error: bool,
        notes: Vec<Note>,
        after: Timestamp,
        to: Timestamp,
    ) {
        let mut lanes = self.0.lock().expect("outbox");
        let lane = lanes.lanes.entry(id.to_string()).or_insert_with(|| Lane {
            failing: in_error,
            ..Lane::default()
        });
        let now = Instant::now();
        match &mut lane.behind {
            Some(behind) => behind.to = to,
            None if lane.waiting.len() < LANE => lane.waiting.extend(notes),
            None => {
                lane.behind = Some(Behind {
                    after,
                    to,
                    since: now,
                })
            }
        }
        if lane.oldest.is_none() {
            lane.oldest = lane.find_oldest();
        }
        lanes.list(id);
    }

    /// Restores, after a restart, a lane that had not sent what the commits after `after` and up to
    /// `to` notify.
    pub(super) fn resume(&self, id: &str, after: Timestamp, to: Timestamp) {
        if after >= to {
            return;
        }
        let mut lanes = self.0.lock().expect("outbox");
        let lane = lanes.lanes.entry(id.to_string()).or_default();
        lane.behind = Some(Behind {
            after,
            to,
            since: Instant::now(),
        });
        lane.oldest = lane.find_oldest();
    }

    /// The lanes with something left to send.
    pub(super) fn pending(&self) -> Vec<Pending> {
        let lanes = self.0.lock().expect("outbox");
        lanes
            .lanes
            .iter()
            .filter_map(|(id, lane)| {
                let (oldest, since) = lane.oldest?;
                Some(Pending {
                    id: id.clone(),
                    oldest,
                    waiting_ms: since.elapsed().as_millis() as u64,
                    failing: lane.failing,
                    attempts: lane.retry.as_ref().map_or(0, |hook| hook.attempts),
                })
            })
            .collect()
    }

    /// The lane whose turn it is, and what it has to send. `None` ends the thread that asks.
    fn take(&self, ended: bool) -> Option<(String, bool, Turn)> {
        let mut lanes = self.0.lock().expect("outbox");
        let next = if ended { None } else { lanes.next() };
        let Some((id, failing)) = next else {
            // Counted out under the same lock, so a lane listed after this gets a new thread.
            lanes.workers -= 1;
            return None;
        };
        let mut turn = Turn::default();
        if let Some(lane) = lanes.lanes.get_mut(&id) {
            let now = Instant::now();
            match &lane.retry {
                Some(hook) if hook.due > now => {}
                _ => {
                    turn.retry = lane.retry.take();
                    turn.waiting = std::mem::take(&mut lane.waiting);
                    turn.behind = lane.behind;
                }
            }
        }
        Some((id, failing, turn))
    }

    /// Puts back what a turn has left, ahead of what has been added since.
    fn give_back(&self, id: &str, failing: bool, mut turn: Turn) {
        let mut lanes = self.0.lock().expect("outbox");
        if failing {
            lanes.on_failing -= 1;
        }
        let Some(lane) = lanes.lanes.get_mut(id) else {
            return;
        };
        turn.waiting.append(&mut lane.waiting);
        lane.waiting = turn.waiting;
        if turn.retry.is_some() {
            lane.retry = turn.retry;
        }
        if let (Some(behind), Some(reached)) = (&mut lane.behind, turn.reached) {
            behind.after = reached;
            if reached >= behind.to {
                lane.behind = None;
            }
        }
        if let Some(delivered) = turn.delivered {
            lane.failing = !delivered;
        }
        lane.listed = false;
        lane.oldest = lane.find_oldest();
        if lane.is_empty() {
            lanes.lanes.remove(id);
        } else if !turn.unreadable && lane.has_work(Instant::now()) {
            lanes.list(id);
        }
    }

    /// Whether nothing is being sent, or waits for anything but its next attempt.
    #[cfg(test)]
    pub(super) fn is_idle(&self) -> bool {
        let lanes = self.0.lock().expect("outbox");
        lanes.lanes.values().all(|lane| {
            !lane.listed
                && lane.behind.is_none()
                && (lane.waiting.is_empty() || lane.retry.is_some())
        })
    }

    /// Whether some lane has more to send than it holds.
    #[cfg(test)]
    pub(super) fn is_behind(&self) -> bool {
        let lanes = self.0.lock().expect("outbox");
        lanes.lanes.values().any(|lane| lane.behind.is_some())
    }
}

/// Starts sending whatever has something to send now. Returns at once: the threads end when there
/// is nothing left. The retries that are due are found here, so this is run after each step of
/// delivery and on every tick.
pub(super) fn run(relay: &Arc<Relay>) {
    let mut lanes = relay.outbox.0.lock().expect("outbox");
    let now = Instant::now();
    let due: Vec<String> = lanes
        .lanes
        .iter()
        .filter(|(_, lane)| !lane.listed && lane.has_work(now))
        .map(|(id, _)| id.clone())
        .collect();
    for id in due {
        lanes.list(&id);
    }
    let failing = lanes.failing.len().min(FAILING_WORKERS - lanes.on_failing);
    let wanted = lanes.ready.len() + failing;
    for _ in 0..wanted.min(WORKERS - lanes.workers) {
        let relay = relay.clone();
        let started = std::thread::Builder::new()
            .name("rest-hook".into())
            .spawn(move || work(&relay));
        if let Err(error) = started {
            // What waits is found again at the next commit or tick.
            tracing::warn!(%error, "could not start a thread to send notifications");
            break;
        }
        lanes.workers += 1;
    }
}

fn work(relay: &Relay) {
    while let Some((id, failing, mut turn)) = relay.outbox.take(relay.has_ended()) {
        // The lane is given back whatever happens, or its Subscription would never be sent to again.
        let run = std::panic::catch_unwind(AssertUnwindSafe(|| take_turn(relay, &id, &mut turn)));
        if run.is_err() {
            tracing::error!(subscription = %id, "sending a notification panicked");
        }
        relay.outbox.give_back(&id, failing, turn);
    }
}

/// Sends the notifications of the Subscription `id` in order until one fails, there are no more,
/// or others should have a turn. A retry that is due goes first.
fn take_turn(relay: &Relay, id: &str, turn: &mut Turn) {
    // Where notifications go, and whether they still do, is decided on the Subscription as it is
    // now.
    let mut target = match relay.current(id) {
        Ok(Some(target)) => target,
        Ok(None) => {
            turn.retry = None;
            turn.waiting.clear();
            turn.reached = turn.behind.map(|behind| behind.to);
            return;
        }
        Err(error) => {
            tracing::warn!(subscription = %id, %error, "could not read a Subscription; trying again");
            turn.unreadable = true;
            return;
        }
    };
    if let Some(behind) = turn
        .behind
        .filter(|_| turn.waiting.is_empty() && turn.retry.is_none())
    {
        let step = Timestamp::from_u64(behind.after.as_u64().saturating_add(DELIVERY_STEP))
            .map_or(behind.to, |step| step.min(behind.to));
        // Set before it is done, so that a step that panics is not run again for ever.
        turn.reached = Some(step);
        match notifications_of(relay, id, behind.after, step) {
            Ok((notes, through)) => {
                turn.reached = Some(through);
                turn.waiting.extend(notes);
            }
            Err(error) => {
                tracing::warn!(subscription = %id, %error, "could not read what to notify a Subscription of; trying again");
                turn.reached = None;
                turn.unreadable = true;
                return;
            }
        }
    }
    let started = Instant::now();
    while started.elapsed() < TURN && !relay.has_ended() {
        let Some(mut hook) = turn.retry.take().or_else(|| {
            turn.waiting.pop_front().map(|note| Hook {
                note,
                attempts: 0,
                endpoint: String::new(),
                due: started,
            })
        }) else {
            return;
        };
        // One that failed is not sent somewhere else than it was, and none is sent once the
        // endpoint or the criteria it was matched under have changed.
        if hook.note.channel != target.channel
            || (hook.attempts > 0 && hook.endpoint != target.endpoint)
        {
            continue;
        }
        match post(relay, &target, &mut hook) {
            Some(Outcome::Delivered) => {
                turn.delivered = Some(true);
                if target.is_in_error() {
                    relay.record(&target, Outcome::Delivered);
                    // So that this is written once, and not looked at for each that follows.
                    match relay.current(id) {
                        Ok(Some(now)) => target = now,
                        _ => return,
                    }
                }
            }
            Some(failed) => {
                relay.record(&target, failed);
                if hook.attempts > 0 {
                    turn.delivered = Some(false);
                    return;
                }
            }
            None => {
                hook.endpoint = target.endpoint.clone();
                turn.retry = Some(hook);
                turn.delivered = Some(false);
                return;
            }
        }
    }
}

/// Sends a notification: a new one a few times a moment apart, and one that is retried once. Says
/// how it ended, or `None` if it failed and has attempts left.
fn post(relay: &Relay, target: &Target, hook: &mut Hook) -> Option<Outcome> {
    if target.endpoint.is_empty() {
        return Some(failure("the rest-hook channel has no endpoint"));
    }
    let headers = match &target.headers {
        Ok(headers) => headers,
        // The same entries would fail again.
        Err(message) => return Some(failure(message)),
    };
    let limit = relay.retry.attempts.max(1);
    let until = QUICK_ATTEMPTS.max(hook.attempts + 1);
    let body = if target.payload { &*hook.note.body } else { "" };
    loop {
        hook.attempts += 1;
        let Err(error) = http_post(
            &relay.hooks,
            &target.endpoint,
            headers,
            &hook.note.event,
            body,
        ) else {
            return Some(Outcome::Delivered);
        };
        if error == super::NOT_PUBLIC {
            return Some(failure(&error));
        }
        if hook.attempts >= limit {
            tracing::warn!(subscription = %target.id, attempts = hook.attempts, "rest-hook notification given up on");
            return Some(failure(&format!(
                "notification not delivered after {} attempts: {error}",
                hook.attempts
            )));
        }
        if hook.attempts >= until {
            hook.due = Instant::now() + relay.retry.wait(hook.attempts);
            return None;
        }
        std::thread::sleep(Duration::from_millis(40 * u64::from(hook.attempts)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_doubles_after_the_quick_attempts_up_to_the_most() {
        let retry = HookRetry {
            attempts: 10,
            backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(5),
        };
        let waits: Vec<u64> = (3..9).map(|made| retry.wait(made).as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 5, 5, 5]);
    }
}
