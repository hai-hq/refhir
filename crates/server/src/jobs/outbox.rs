//! Rest-hook notifications on their way out.
//!
//! Each Subscription has a lane of its own, which is sent in order by one thread at a time. A few
//! threads take turns at the lanes, so an endpoint that is slow or does not answer holds up only
//! its own notifications: not those of others, and not the matching of what is committed next.
//!
//! A lane holds a limited number of notifications. Past that it remembers only which commits the
//! rest came from, and they are matched again, as of those commits, once the lane gets to them. So
//! a receiver can fall any distance behind and is still told of everything.

use std::collections::{BTreeMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use refhir_types::Timestamp;

use super::{
    failure, http_post, notifications_of, Outcome, Relay, Target, DELIVERY_STEP, HOOK_ATTEMPTS,
    HOOK_QUICK_ATTEMPTS, HOOK_RETRY_GAP,
};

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
    waiting: VecDeque<Arc<str>>,
    /// Newer than all of `waiting`. While there is any, what is new is added to it.
    behind: Option<Behind>,
    /// Notifications that failed and wait for another attempt.
    retries: VecDeque<Hook>,
    failing: bool,
    /// In `ready` or `failing`, or having its turn.
    listed: bool,
}

/// The commits after `after` and up to `to`, whose notifications are still to be matched.
#[derive(Clone, Copy)]
struct Behind {
    after: Timestamp,
    to: Timestamp,
}

/// One notification, and how sending it has gone.
struct Hook {
    body: Arc<str>,
    attempts: u8,
    /// Where it was sent when it failed.
    endpoint: String,
    /// Not sent again before this.
    due: Instant,
}

/// What a thread takes from a lane for a turn, and gives back what is left of.
#[derive(Default)]
struct Turn {
    waiting: VecDeque<Arc<str>>,
    behind: Option<Behind>,
    due: VecDeque<Hook>,
    /// Failed this turn, and to be tried again.
    again: Vec<Hook>,
    /// How far into `behind` this turn has got.
    reached: Option<Timestamp>,
    /// Whether the last notification sent got through.
    delivered: Option<bool>,
    /// The database could not be read, so the lane waits for the next commit or tick.
    unreadable: bool,
}

impl Lane {
    fn is_empty(&self) -> bool {
        self.waiting.is_empty() && self.behind.is_none() && self.retries.is_empty()
    }

    fn has_work(&self, now: Instant) -> bool {
        !self.waiting.is_empty()
            || self.behind.is_some()
            || self.retries.iter().any(|hook| hook.due <= now)
    }
}

impl Lanes {
    /// Gives the lane `id` a turn when its time comes, unless it is already waiting for one.
    fn list(&mut self, id: &str) {
        let Some(lane) = self.lanes.get_mut(id) else {
            return;
        };
        if !std::mem::replace(&mut lane.listed, true) {
            let queue = if lane.failing {
                &mut self.failing
            } else {
                &mut self.ready
            };
            queue.push_back(id.to_string());
        }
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
        bodies: Vec<Arc<str>>,
        after: Timestamp,
        to: Timestamp,
    ) {
        let mut lanes = self.0.lock().expect("outbox");
        let lane = lanes.lanes.entry(id.to_string()).or_insert_with(|| Lane {
            failing: in_error,
            ..Lane::default()
        });
        match &mut lane.behind {
            Some(behind) => behind.to = to,
            None if lane.waiting.len() < LANE => lane.waiting.extend(bodies),
            None => lane.behind = Some(Behind { after, to }),
        }
        lanes.list(id);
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
            let (due, later) = std::mem::take(&mut lane.retries)
                .into_iter()
                .partition(|hook| hook.due <= now);
            lane.retries = later;
            turn.due = due;
            turn.waiting = std::mem::take(&mut lane.waiting);
            turn.behind = lane.behind;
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
        lane.retries.extend(turn.due);
        lane.retries.extend(turn.again);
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
        lanes
            .lanes
            .values()
            .all(|lane| !lane.listed && lane.waiting.is_empty() && lane.behind.is_none())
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

/// Sends the notifications of the Subscription `id` until one fails, there are no more, or others
/// should have a turn. Retries that are due go first.
fn take_turn(relay: &Relay, id: &str, turn: &mut Turn) {
    // Where notifications go, and whether they still do, is decided on the Subscription as it is
    // now.
    let mut target = match relay.current(id) {
        Ok(Some(target)) => target,
        Ok(None) => {
            turn.waiting.clear();
            turn.due.clear();
            turn.reached = turn.behind.map(|behind| behind.to);
            return;
        }
        Err(error) => {
            tracing::warn!(subscription = %id, %error, "could not read a Subscription; trying again");
            turn.unreadable = true;
            return;
        }
    };
    if let Some(behind) = turn.behind.filter(|_| turn.waiting.is_empty()) {
        let step = Timestamp::from_u64(behind.after.as_u64().saturating_add(DELIVERY_STEP))
            .map_or(behind.to, |step| step.min(behind.to));
        // Set before it is done, so that a step that panics is not run again for ever.
        turn.reached = Some(step);
        match notifications_of(relay, id, behind.after, step) {
            Ok(bodies) => turn.waiting.extend(bodies),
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
        let retry = turn.due.pop_front();
        let Some(mut hook) = retry.or_else(|| {
            turn.waiting.pop_front().map(|body| Hook {
                body,
                attempts: 0,
                endpoint: String::new(),
                due: started,
            })
        }) else {
            return;
        };
        // One that failed is not sent somewhere else than it was.
        if hook.attempts > 0 && hook.endpoint != target.endpoint {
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
                turn.again.push(hook);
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
    let until = HOOK_QUICK_ATTEMPTS.max(hook.attempts + 1);
    loop {
        hook.attempts += 1;
        let Err(error) = http_post(&relay.hooks, &target.endpoint, headers, &hook.body) else {
            return Some(Outcome::Delivered);
        };
        if hook.attempts >= HOOK_ATTEMPTS {
            tracing::warn!(subscription = %target.id, attempts = hook.attempts, "rest-hook notification given up on");
            return Some(failure(&format!(
                "notification not delivered after {} attempts: {error}",
                hook.attempts
            )));
        }
        if hook.attempts >= until {
            hook.due = Instant::now() + HOOK_RETRY_GAP;
            return None;
        }
        std::thread::sleep(Duration::from_millis(40 * u64::from(hook.attempts)));
    }
}
