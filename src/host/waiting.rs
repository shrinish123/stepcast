//! CLI requests waiting for the extension to act on a command: `start`
//! waits for the session it asked for to begin, `stop` for the sessions it
//! ended to be saved.

use super::NOTHING_RECORDED;
use crate::protocol::{ControlResponse, RequestId};
use std::sync::mpsc::Sender;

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
    /// Asked while nothing was recorded: the sessions that start while it
    /// waits are added to `sessions`, since the extension may have been
    /// starting a tab as `stop` reached it, and then ends that tab too.
    adopts: bool,
    /// Report files saved while it waits, in order.
    saved: Vec<String>,
    /// Sessions that ended without a report while it waits, one line each.
    failed: Vec<String>,
}

impl StopWaiter {
    /// The reply: the reports saved, with the failures beside them; an error
    /// when no session that ended has a report; `None` when none ended.
    fn reply(mut self) -> Option<ControlResponse> {
        match self.saved.pop() {
            Some(path) => Some(ControlResponse::Report {
                path,
                others: self.saved,
                failed: self.failed,
            }),
            None if self.failed.is_empty() => None,
            None => Some(ControlResponse::Error {
                message: self.failed.join("; "),
            }),
        }
    }

    fn answer(self, otherwise: &ControlResponse) {
        let reply = self.reply.clone();
        let response = self.reply().unwrap_or_else(|| otherwise.clone());
        // A request whose CLI has given up is skipped.
        let _ = reply.send(response);
    }
}

#[derive(Default)]
pub(super) struct Waiting {
    last_id: WaitId,
    start: Vec<StartWaiter>,
    stop: Vec<StopWaiter>,
    /// Whether the extension has echoed a `request`: from then on, a
    /// `session-start` or `error` without one answers no `start`.
    echoes_requests: bool,
}

impl Waiting {
    pub fn next_id(&mut self) -> WaitId {
        self.last_id += 1;
        self.last_id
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

    /// Tells every waiting `stop` about a report that was saved.
    pub fn stop_saved(&mut self, path: &str) {
        for waiter in &mut self.stop {
            waiter.saved.push(path.to_string());
        }
    }

    /// Tells every waiting `stop` about a session that ended without a report.
    pub fn stop_failed(&mut self, failure: &str) {
        for waiter in &mut self.stop {
            waiter.failed.push(failure.to_string());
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
        waiting.answer_start(Some(ids[1]), &ControlResponse::Ok);
        assert_eq!(second.try_recv().unwrap(), ControlResponse::Ok);
        assert!(first.try_recv().is_err());
        // A late answer for a start that gave up, and one without an ID, answer nobody.
        waiting.answer_start(Some(99), &ControlResponse::Ok);
        waiting.answer_start(None, &ControlResponse::Ok);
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
        waiting.answer_start(None, &ControlResponse::Ok);
        assert_eq!(first.try_recv().unwrap(), ControlResponse::Ok);
        assert_eq!(second.try_recv().unwrap(), ControlResponse::Ok);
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
        waiting.stop_failed("session b: no");
        waiting.answer_stops(|_| true);
        assert_eq!(
            first.try_recv().unwrap(),
            ControlResponse::Report {
                path: "/s/a".into(),
                others: Vec::new(),
                failed: vec!["session b: no".into()],
            }
        );
        assert_eq!(
            second.try_recv().unwrap(),
            ControlResponse::Error {
                message: "session b: no".into()
            }
        );
    }
}
