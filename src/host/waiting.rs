//! CLI requests waiting for the extension to act on a command: `start`
//! waits for the session it asked for to begin, `stop` for the sessions it
//! ended to be saved.

use crate::protocol::{ControlResponse, FailedSession, RequestId};
use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

/// Set by a `start` request as it gives up waiting. The request sets it and
/// takes any answer that came under the lock; the host checks it and sends
/// an answer under the lock too: an answer is either taken, or known to be
/// late (see `Host::late_start`), never lost between the two.
pub(crate) type GaveUp = Arc<Mutex<bool>>;

/// Request IDs stay below this, JavaScript's largest exact integer, so the
/// extension echoes them unchanged.
const MAX_ID: WaitId = (1 << 53) - 1;
/// The most abandoned `start`s remembered; one the extension never answers
/// stays until newer ones push it out.
const MAX_ABANDONED: usize = 16;

/// Identifies a CLI request waiting for the extension, so that one which
/// gives up can be forgotten. A `start`'s ID is also the `request` sent to
/// the extension with it.
pub(crate) type WaitId = RequestId;

struct StartWaiter {
    id: WaitId,
    reply: Sender<ControlResponse>,
    /// Whether the CLI request gave up waiting (see [`GaveUp`]); `None` for
    /// one that waits until answered.
    gave_up: Option<GaveUp>,
}

impl StartWaiter {
    fn is_alive(&self) -> bool {
        self.gave_up.as_ref().is_none_or(|gave_up| !*lock(gave_up))
    }

    /// Answers it, unless its request gave up: whether the answer came too late.
    fn answer(self, response: &ControlResponse) -> bool {
        let gave_up = self.gave_up.as_ref().map(|gave_up| lock(gave_up));
        if gave_up.as_deref() == Some(&true) {
            return true;
        }
        // Sent under the lock, so the request takes it if it is giving up now.
        self.reply.send(response.clone()).is_err()
    }
}

fn lock(gave_up: &Mutex<bool>) -> std::sync::MutexGuard<'_, bool> {
    gave_up.lock().unwrap_or_else(PoisonError::into_inner)
}

struct StopWaiter {
    id: WaitId,
    reply: Sender<ControlResponse>,
    /// The sessions this `stop` waits to end: those open when it was asked.
    sessions: Vec<String>,
    /// The sessions that had ended, their reports still being built, when
    /// it was asked: they are not this `stop`'s, and nothing about them is
    /// listed for it.
    earlier: Vec<String>,
    /// Asked while nothing was recorded: until its grace is over (see
    /// [`Waiting::end_adoption`]), the sessions that start are added to
    /// `sessions`, since the extension may have been starting a tab as
    /// `stop` reached it, and then ends that tab too.
    adopts: bool,
    /// Report files saved while it waits, in order.
    saved: Vec<String>,
    /// Sessions that ended without a report while it waits, in order.
    failed: Vec<FailedSession>,
}

impl StopWaiter {
    fn ended_before(&self, session: &str) -> bool {
        self.earlier.iter().any(|s| s == session)
    }

    /// The reply: the reports saved and the sessions that failed; `None`
    /// when no session ended.
    fn reply(self) -> Option<ControlResponse> {
        if self.saved.is_empty() && self.failed.is_empty() {
            return None;
        }
        Some(ControlResponse::Stopped {
            details: false,
            reports: self.saved,
            failed: self.failed,
        })
    }

    fn answer(self, otherwise: &ControlResponse) {
        let reply = self.reply.clone();
        let response = self.reply().unwrap_or_else(|| otherwise.clone());
        // A request whose CLI has given up is skipped.
        let _ = reply.send(response);
    }
}

pub(super) struct Waiting {
    /// The last ID given out. It starts from the time and the process ID,
    /// so that a late answer to an earlier host's `start` matches no
    /// request of this one.
    last_id: WaitId,
    start: Vec<StartWaiter>,
    stop: Vec<StopWaiter>,
    /// The `start` requests that gave up before the extension answered,
    /// the latest [`MAX_ABANDONED`] of them.
    abandoned: VecDeque<WaitId>,
    /// Whether the extension has echoed a `request`: from then on, a
    /// `session-start` or `error` without one answers no `start`.
    echoes_requests: bool,
}

impl Default for Waiting {
    fn default() -> Self {
        Self::starting_after(first_id())
    }
}

/// Where this process's request IDs start: milliseconds since the epoch
/// times 1024, plus the low bits of the process ID. Below [`MAX_ID`] until
/// the 23rd century.
fn first_id() -> WaitId {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let pid = u64::from(std::process::id()) % 1024;
    millis.saturating_mul(1024).saturating_add(pid) % (MAX_ID / 2)
}

impl Waiting {
    /// Requests waiting for nothing yet, whose IDs start after `last_id`.
    fn starting_after(last_id: WaitId) -> Self {
        Self {
            last_id,
            start: Vec::new(),
            stop: Vec::new(),
            abandoned: VecDeque::new(),
            echoes_requests: false,
        }
    }

    pub fn next_id(&mut self) -> WaitId {
        self.last_id = if self.last_id >= MAX_ID {
            1
        } else {
            self.last_id + 1
        };
        self.last_id
    }

    /// Notes that the extension echoes request IDs (its `hello` said so):
    /// answers without one answer no `start`, from the first one on.
    pub fn expect_echoes(&mut self) {
        self.echoes_requests = true;
    }

    /// Registers a `start` waiting for its answer, until `gave_up` is set:
    /// its request thread sets it as it returns, so an answer that comes
    /// later is known to be too late.
    pub fn wait_for_start(&mut self, id: WaitId, reply: Sender<ControlResponse>, gave_up: Option<GaveUp>) {
        self.abandon_given_up();
        self.start.push(StartWaiter { id, reply, gave_up });
    }

    /// Abandons the `start` requests that gave up without the host hearing
    /// of it (they returned while it was stuck under its lock), as
    /// [`Waiting::abandon_start`] would have: they count for nothing, and an
    /// answer that comes for one later is known to be late.
    fn abandon_given_up(&mut self) {
        let gone: Vec<WaitId> = self
            .start
            .iter()
            .filter(|w| !w.is_alive())
            .map(|w| w.id)
            .collect();
        for id in gone {
            self.abandon_start(id);
        }
    }

    /// Forgets the `start` request `id`, which gave up, but remembers it, so
    /// that a session-start which answers it late is known for one (see
    /// [`Waiting::take_abandoned`]). Nothing when it was answered already.
    pub fn abandon_start(&mut self, id: WaitId) {
        let Some(at) = self.start.iter().position(|w| w.id == id) else {
            return;
        };
        self.start.remove(at);
        if self.abandoned.len() == MAX_ABANDONED {
            self.abandoned.pop_front();
        }
        self.abandoned.push_back(id);
    }

    /// Whether `request` is a `start` that gave up; only once for each.
    pub fn take_abandoned(&mut self, request: WaitId) -> bool {
        let found = self.abandoned.iter().position(|id| *id == request);
        found.and_then(|at| self.abandoned.remove(at)).is_some()
    }

    /// Whether a `start` is waiting for the extension.
    pub fn has_starts(&self) -> bool {
        self.start.iter().any(StartWaiter::is_alive)
    }

    /// Registers a `stop` that waits for the sessions `open` now, while the
    /// reports of the sessions `earlier` are being built.
    pub fn wait_for_stop(
        &mut self,
        id: WaitId,
        reply: Sender<ControlResponse>,
        open: Vec<String>,
        earlier: Vec<String>,
    ) {
        self.stop.push(StopWaiter {
            id,
            reply,
            adopts: open.is_empty(),
            sessions: open,
            earlier,
            saved: Vec::new(),
            failed: Vec::new(),
        });
    }

    /// Answers the `start` the extension's answer is for: the one whose ID
    /// it echoes, or, from an extension that echoes none, every one waiting.
    ///
    /// `true` when the `start` it echoes is still registered but its request
    /// gave up as this answer came (it set its [`GaveUp`] flag after the
    /// prune below), or its receiver is gone: the answer is too late, as one
    /// to an abandoned `start` is. Requests that had given up before are
    /// abandoned first (see [`Waiting::abandon_given_up`]), so an answer to
    /// one of those is `false` here and found with
    /// [`Waiting::take_abandoned`].
    pub fn answer_start(&mut self, request: Option<WaitId>, response: &ControlResponse) -> bool {
        self.abandon_given_up();
        match request {
            Some(id) => {
                self.echoes_requests = true;
                match self.start.iter().position(|w| w.id == id) {
                    Some(at) => self.start.remove(at).answer(response),
                    None => false,
                }
            }
            // A recording started from the popup, or an error about something else.
            None if self.echoes_requests => false,
            None => {
                self.answer_every_start(response);
                false
            }
        }
    }

    pub fn answer_every_start(&mut self, response: &ControlResponse) {
        for waiter in self.start.drain(..) {
            waiter.answer(response);
        }
    }

    /// Notes a session that started, for the `stop` requests that adopt it.
    pub fn session_started(&mut self, session: &str) {
        for waiter in self.stop.iter_mut().filter(|w| w.adopts) {
            waiter.sessions.push(session.to_string());
        }
    }

    /// Ends the grace of the `stop` request `id`: sessions that start from
    /// now on (from the popup, say) no longer keep it waiting.
    pub fn end_adoption(&mut self, id: WaitId) {
        if let Some(waiter) = self.stop.iter_mut().find(|w| w.id == id) {
            waiter.adopts = false;
        }
    }

    /// Tells the waiting `stop` requests about the report saved for
    /// `session`, unless it had ended before they were asked.
    pub fn stop_saved(&mut self, session: &str, path: &str) {
        for waiter in self.stop.iter_mut().filter(|w| !w.ended_before(session)) {
            waiter.saved.push(path.to_string());
        }
    }

    /// Tells the waiting `stop` requests about a session that ended without
    /// a report, unless it had ended before they were asked.
    pub fn stop_failed(&mut self, failure: &FailedSession) {
        for waiter in self.stop.iter_mut().filter(|w| !w.ended_before(&failure.session)) {
            waiter.failed.push(failure.clone());
        }
    }

    /// The sessions the `stop` request `id` waits for, while it waits.
    pub fn stop_sessions(&self, id: WaitId) -> Option<&[String]> {
        self.stop
            .iter()
            .find(|w| w.id == id)
            .map(|w| w.sessions.as_slice())
    }

    /// Answers each waiting `stop` for which `done` says its sessions have
    /// all ended; one with nothing to list is told `nothing`.
    /// `ended` is the session whose end asks: it answers no `stop` that was
    /// asked after it.
    pub fn answer_stops(&mut self, ended: &str, nothing: &str, done: impl Fn(&[String]) -> bool) {
        let (ready, waiting) = std::mem::take(&mut self.stop)
            .into_iter()
            .partition(|w| !w.ended_before(ended) && done(&w.sessions));
        self.stop = waiting;
        let nothing = ControlResponse::Error {
            message: nothing.into(),
        };
        for waiter in ready {
            waiter.answer(&nothing);
        }
    }

    /// Answers every waiting `stop`; one with nothing to list gets `otherwise`.
    pub fn answer_every_stop(&mut self, otherwise: &ControlResponse) {
        for waiter in self.stop.drain(..) {
            waiter.answer(otherwise);
        }
    }

    /// Ends the wait of the `stop` request `id` with what ended while it
    /// waited, plus `unfinished` of the sessions it still waits for and of
    /// those in `unbuilt`, whose reports are being built. A session still
    /// recording is listed even when nothing ended, so the CLI is told what
    /// to do about it, and an agent sees `stopped: false` rather than an
    /// error. `None`, leaving nothing to answer it with, when it was
    /// answered already or there is nothing to list.
    pub fn take_partial(
        &mut self,
        id: WaitId,
        unbuilt: &[String],
        unfinished: impl Fn(&str) -> Option<FailedSession>,
    ) -> Option<ControlResponse> {
        let at = self.stop.iter().position(|w| w.id == id)?;
        let mut waiter = self.stop.remove(at);
        let ended: Vec<&String> = unbuilt.iter().filter(|s| !waiter.ended_before(s)).collect();
        // Those that started after it was asked are not in its sessions.
        let later = ended.into_iter().filter(|s| !waiter.sessions.contains(s));
        let listed: Vec<_> = waiter
            .sessions
            .iter()
            .chain(later)
            .filter_map(|s| unfinished(s))
            .collect();
        waiter.failed.extend(listed);
        waiter.reply()
    }

    /// Forgets a request that stopped waiting.
    pub fn forget(&mut self, id: WaitId) {
        self.start.retain(|w| w.id != id);
        self.stop.retain(|w| w.id != id);
    }

    /// Whether no request is waiting.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.start.is_empty() && self.stop.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn an_echoed_request_answers_only_its_start() {
        let mut waiting = Waiting::default();
        let (one, first) = mpsc::channel();
        let (two, second) = mpsc::channel();
        let ids = [waiting.next_id(), waiting.next_id()];
        waiting.wait_for_start(ids[0], one, None);
        waiting.wait_for_start(ids[1], two, None);
        waiting.answer_start(Some(ids[1]), &ControlResponse::ok());
        assert_eq!(second.try_recv().unwrap(), ControlResponse::ok());
        assert!(first.try_recv().is_err());
        // A late answer for a start that gave up, and one without an ID, answer nobody.
        waiting.answer_start(Some(99), &ControlResponse::ok());
        waiting.answer_start(None, &ControlResponse::ok());
        assert!(first.try_recv().is_err());
        let error = ControlResponse::Error {
            message: "no tab".into(),
        };
        waiting.answer_start(Some(ids[0]), &error);
        assert_eq!(first.try_recv().unwrap(), error);
    }

    #[test]
    fn an_answer_to_a_start_that_gave_up_is_late_and_not_sent() {
        let (reply, answer) = mpsc::channel();
        let gave_up: GaveUp = Arc::new(Mutex::new(true));
        let waiter = StartWaiter {
            id: 1,
            reply,
            gave_up: Some(gave_up),
        };
        assert!(waiter.answer(&ControlResponse::ok()));
        assert!(answer.try_recv().is_err());
    }

    #[test]
    fn a_start_that_gave_up_is_abandoned_when_the_next_one_waits() {
        let mut waiting = Waiting::default();
        let (reply, _answer) = mpsc::channel();
        let old = waiting.next_id();
        let gave_up: GaveUp = Arc::default();
        waiting.wait_for_start(old, reply, Some(gave_up.clone()));
        *gave_up.lock().unwrap() = true;
        let (reply, _answer) = mpsc::channel();
        let new = waiting.next_id();
        waiting.wait_for_start(new, reply, None);
        assert!(waiting.start.iter().all(|w| w.id != old));
        assert!(waiting.take_abandoned(old));
        assert!(waiting.has_starts());
    }

    #[test]
    fn without_echoes_any_answer_answers_every_start() {
        let mut waiting = Waiting::default();
        let (one, first) = mpsc::channel();
        let (two, second) = mpsc::channel();
        let id = waiting.next_id();
        waiting.wait_for_start(id, one, None);
        let id = waiting.next_id();
        waiting.wait_for_start(id, two, None);
        waiting.answer_start(None, &ControlResponse::ok());
        assert_eq!(first.try_recv().unwrap(), ControlResponse::ok());
        assert_eq!(second.try_recv().unwrap(), ControlResponse::ok());
    }

    fn failed(session: &str) -> FailedSession {
        FailedSession {
            session: session.into(),
            dir: format!("/s/{session}"),
            reason: format!("session {session}: no"),
        }
    }

    #[test]
    fn each_stop_lists_what_ended_while_it_waited() {
        let mut waiting = Waiting::default();
        let (one, first) = mpsc::channel();
        let id = waiting.next_id();
        waiting.wait_for_stop(id, one, vec!["a".into(), "b".into()], Vec::new());
        waiting.stop_saved("a", "/s/a");
        let (two, second) = mpsc::channel();
        let id = waiting.next_id();
        waiting.wait_for_stop(id, two, vec!["b".into()], vec!["a".into()]);
        waiting.stop_failed(&failed("b"));
        waiting.answer_stops("b", "nothing", |_| true);
        assert_eq!(
            first.try_recv().unwrap(),
            ControlResponse::Stopped {
                details: false,
                reports: vec!["/s/a".into()],
                failed: vec![failed("b")],
            }
        );
        // No session got a report: still the list, never a flat error.
        assert_eq!(
            second.try_recv().unwrap(),
            ControlResponse::Stopped {
                details: false,
                reports: Vec::new(),
                failed: vec![failed("b")],
            }
        );
    }

    #[test]
    fn a_stop_adopts_sessions_only_during_its_grace() {
        let mut waiting = Waiting::default();
        let (reply, _answer) = mpsc::channel();
        let id = waiting.next_id();
        waiting.wait_for_stop(id, reply, Vec::new(), Vec::new());
        waiting.session_started("racing");
        waiting.end_adoption(id);
        waiting.session_started("popup");
        assert_eq!(waiting.stop_sessions(id).unwrap(), ["racing"]);
    }

    #[test]
    fn request_ids_differ_between_hosts_and_stay_exact_in_javascript() {
        let first = first_id();
        assert!(first > 1_000_000 && first < MAX_ID, "{first}");
        let mut waiting = Waiting::starting_after(MAX_ID - 1);
        assert_eq!(waiting.next_id(), MAX_ID);
        assert_eq!(waiting.next_id(), 1);
        // A host started a millisecond later gives out IDs far from this one's.
        let mut earlier = Waiting::starting_after(first);
        let mut later = Waiting::starting_after(first + 1024);
        let earlier: Vec<_> = (0..100).map(|_| earlier.next_id()).collect();
        assert!(!earlier.contains(&later.next_id()));
    }

    #[test]
    fn a_hello_that_promises_echoes_protects_the_first_start() {
        let mut waiting = Waiting::default();
        waiting.expect_echoes();
        let (reply, answer) = mpsc::channel();
        let id = waiting.next_id();
        waiting.wait_for_start(id, reply, None);
        // A recording started from the popup before any echo.
        waiting.answer_start(None, &ControlResponse::ok());
        assert!(answer.try_recv().is_err());
        waiting.answer_start(Some(id), &ControlResponse::ok());
        assert_eq!(answer.try_recv().unwrap(), ControlResponse::ok());
    }
}
