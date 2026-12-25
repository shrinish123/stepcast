//! CLI requests waiting for the extension to act on a command: `start`
//! waits for the session it asked for to begin, `stop` for the sessions it
//! ended to be saved.

use super::NOTHING_RECORDED;
use crate::protocol::{ControlResponse, FailedSession, RequestId};
use std::sync::mpsc::Sender;
use std::time::{SystemTime, UNIX_EPOCH};

/// Request IDs stay below this, JavaScript's largest exact integer, so the
/// extension echoes them unchanged.
const MAX_ID: WaitId = (1 << 53) - 1;

/// Identifies a CLI request waiting for the extension, so that one which
/// gives up can be forgotten. A `start`'s ID is also the `request` sent to
/// the extension with it.
pub(crate) type WaitId = RequestId;

struct StartWaiter {
    id: WaitId,
    reply: Sender<ControlResponse>,
}

struct StopWaiter {
    id: WaitId,
    reply: Sender<ControlResponse>,
    /// The sessions this `stop` waits to end: those open when it was asked.
    sessions: Vec<String>,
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
    /// The reply: the reports saved and the sessions that failed; `None`
    /// when no session ended.
    fn reply(self) -> Option<ControlResponse> {
        if self.saved.is_empty() && self.failed.is_empty() {
            return None;
        }
        Some(ControlResponse::Stopped {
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

    pub fn wait_for_start(&mut self, id: WaitId, reply: Sender<ControlResponse>) {
        self.start.push(StartWaiter { id, reply });
    }

    /// Registers a `stop` that waits for the sessions `open` now.
    pub fn wait_for_stop(&mut self, id: WaitId, reply: Sender<ControlResponse>, open: Vec<String>) {
        self.stop.push(StopWaiter {
            id,
            reply,
            adopts: open.is_empty(),
            sessions: open,
            saved: Vec::new(),
            failed: Vec::new(),
        });
    }

    /// Answers the `start` the extension's answer is for: the one whose ID
    /// it echoes, or, from an extension that echoes none, every one waiting.
    pub fn answer_start(&mut self, request: Option<WaitId>, response: &ControlResponse) {
        match request {
            Some(id) => {
                self.echoes_requests = true;
                if let Some(at) = self.start.iter().position(|w| w.id == id) {
                    let _ = self.start.remove(at).reply.send(response.clone());
                }
            }
            // A recording started from the popup, or an error about something else.
            None if self.echoes_requests => {}
            None => self.answer_every_start(response),
        }
    }

    pub fn answer_every_start(&mut self, response: &ControlResponse) {
        for waiter in self.start.drain(..) {
            let _ = waiter.reply.send(response.clone());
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

    /// Tells every waiting `stop` about a report that was saved.
    pub fn stop_saved(&mut self, path: &str) {
        for waiter in &mut self.stop {
            waiter.saved.push(path.to_string());
        }
    }

    /// Tells every waiting `stop` about a session that ended without a report.
    pub fn stop_failed(&mut self, failure: &FailedSession) {
        for waiter in &mut self.stop {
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
    /// all ended; one with nothing to list is told nothing was recorded.
    pub fn answer_stops(&mut self, done: impl Fn(&[String]) -> bool) {
        let (ready, waiting) = std::mem::take(&mut self.stop)
            .into_iter()
            .partition(|w| done(&w.sessions));
        self.stop = waiting;
        let nothing = ControlResponse::Error {
            message: NOTHING_RECORDED.into(),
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
        waiting.wait_for_start(ids[0], one);
        waiting.wait_for_start(ids[1], two);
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
    fn without_echoes_any_answer_answers_every_start() {
        let mut waiting = Waiting::default();
        let (one, first) = mpsc::channel();
        let (two, second) = mpsc::channel();
        let id = waiting.next_id();
        waiting.wait_for_start(id, one);
        let id = waiting.next_id();
        waiting.wait_for_start(id, two);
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
        waiting.wait_for_stop(id, one, vec!["a".into(), "b".into()]);
        waiting.stop_saved("/s/a");
        let (two, second) = mpsc::channel();
        let id = waiting.next_id();
        waiting.wait_for_stop(id, two, vec!["b".into()]);
        waiting.stop_failed(&failed("b"));
        waiting.answer_stops(|_| true);
        assert_eq!(
            first.try_recv().unwrap(),
            ControlResponse::Stopped {
                reports: vec!["/s/a".into()],
                failed: vec![failed("b")],
            }
        );
        // No session got a report: still the list, never a flat error.
        assert_eq!(
            second.try_recv().unwrap(),
            ControlResponse::Stopped {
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
        waiting.wait_for_stop(id, reply, Vec::new());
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
        waiting.wait_for_start(id, reply);
        // A recording started from the popup before any echo.
        waiting.answer_start(None, &ControlResponse::ok());
        assert!(answer.try_recv().is_err());
        waiting.answer_start(Some(id), &ControlResponse::ok());
        assert_eq!(answer.try_recv().unwrap(), ControlResponse::ok());
    }
}
