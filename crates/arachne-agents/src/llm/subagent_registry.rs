//! The subagents that run in this process.
//!
//! What outlives the process (who started them, how they ended, what they
//! reported) is in the database, see `SessionService::subagents`. Here is what
//! only makes sense while they run: how to stop them, messages on their way to
//! them, and who waits for whom.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::Notify;

use crate::domain::is_subagent_id;
use crate::llm::session::SessionCancelToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    /// A subagent cannot start subagents of its own.
    DepthExceeded,
    SelfTarget,
}

struct Live {
    parent: String,
    is_background: bool,
    cancellation: SessionCancelToken,
    /// Messages that the subagent reads at its next step.
    inbox: Vec<String>,
    /// It has read its last message and is writing down its result.
    is_closing: bool,
}

#[derive(Default)]
struct State {
    live: HashMap<String, Live>,
    /// Subagents without a slot, the longest waiting first.
    queue: VecDeque<String>,
    running: usize,
    /// Sessions that have answered and only wait for their subagents.
    waiting: HashSet<String>,
}

#[derive(Default)]
pub struct SubagentRegistry {
    state: Mutex<State>,
    changed: Notify,
}

/// What happened to a message for a subagent.
#[derive(Debug, PartialEq, Eq)]
pub enum Posted {
    /// It reads the message at its next step.
    Queued,
    /// It is about to end. Ask again after a change.
    Closing,
    NotRunning,
}

impl SubagentRegistry {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// Whether `parent` may start a subagent, or reach the session `target`.
    pub fn check_spawn(&self, parent: &str, target: Option<&str>) -> Result<(), DenyReason> {
        if is_subagent_id(parent) {
            return Err(DenyReason::DepthExceeded);
        }
        if target == Some(parent) {
            return Err(DenyReason::SelfTarget);
        }
        Ok(())
    }

    /// Enters a subagent. It counts as live until the returned entry goes,
    /// however its run ends. `None` when it is live already.
    pub fn register(
        self: &Arc<Self>,
        parent: &str,
        id: &str,
        is_background: bool,
        cancellation: SessionCancelToken,
    ) -> Option<LiveSubagent> {
        let mut state = self.state.lock();
        if state.live.contains_key(id) {
            return None;
        }
        state.live.insert(
            id.to_string(),
            Live {
                parent: parent.to_string(),
                is_background,
                cancellation,
                inbox: Vec::new(),
                is_closing: false,
            },
        );
        Some(LiveSubagent { registry: Arc::clone(self), id: id.to_string() })
    }

    pub fn is_live(&self, id: &str) -> bool {
        self.state.lock().live.contains_key(id)
    }

    pub fn live_children(&self, parent: &str) -> Vec<String> {
        let state = self.state.lock();
        let children = state.live.iter().filter(|(_, live)| live.parent == parent);
        children.map(|(id, _)| id.clone()).collect()
    }

    fn has_background(&self, parent: &str) -> bool {
        self.state
            .lock()
            .live
            .values()
            .any(|live| live.parent == parent && live.is_background)
    }

    pub fn cancel(&self, id: &str) -> bool {
        let state = self.state.lock();
        let Some(live) = state.live.get(id) else {
            return false;
        };
        live.cancellation.cancel();
        true
    }

    /// Stops every subagent of a session. Returns how many there were.
    pub fn cancel_children(&self, parent: &str) -> usize {
        let state = self.state.lock();
        let children = state.live.values().filter(|live| live.parent == parent);
        children.map(|live| live.cancellation.cancel()).count()
    }

    pub fn post(&self, id: &str, message: &str) -> Posted {
        let mut state = self.state.lock();
        match state.live.get_mut(id) {
            None => Posted::NotRunning,
            Some(live) if live.is_closing => Posted::Closing,
            Some(live) => {
                live.inbox.push(message.to_string());
                Posted::Queued
            }
        }
    }

    pub fn take_messages(&self, id: &str) -> Vec<String> {
        let mut state = self.state.lock();
        state.live.get_mut(id).map(|live| std::mem::take(&mut live.inbox)).unwrap_or_default()
    }

    /// Ends the inbox of a subagent, unless there is a message in it.
    pub fn close_if_idle(&self, id: &str) -> bool {
        let mut state = self.state.lock();
        let Some(live) = state.live.get_mut(id) else {
            return true;
        };
        live.is_closing = live.inbox.is_empty();
        live.is_closing
    }

    /// Waits until fewer than `limit` subagents run and it is this one's turn.
    pub async fn slot(self: &Arc<Self>, id: &str, limit: usize) -> Slot {
        self.state.lock().queue.push_back(id.to_string());
        let mut slot = Slot { registry: Arc::clone(self), id: id.to_string(), is_running: false };
        self.until(|state| {
            if state.running >= limit.max(1) || state.queue.front().map(String::as_str) != Some(id)
            {
                return None;
            }
            state.queue.pop_front();
            state.running += 1;
            Some(())
        })
        .await;
        slot.is_running = true;
        // The next in the queue may have room as well.
        self.wake();
        slot
    }

    /// Waits while subagents of `session` work in the background, until
    /// `has_news`. False when there are none left, or when the user says
    /// something new, which goes first.
    pub async fn wait_for_children(&self, session: &str, has_news: impl Fn() -> bool) -> bool {
        let mut waiting = None;
        loop {
            // Registered first, so that no end between the check and the wait is missed.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if waiting.is_some() && !self.is_waiting(session) {
                return false;
            }
            if has_news() {
                return true;
            }
            if !self.has_background(session) {
                // The last one may have ended after the line above.
                return has_news();
            }
            if waiting.is_none() {
                self.state.lock().waiting.insert(session.to_string());
                waiting = Some(Waiting { registry: self, session });
            }
            changed.await;
        }
    }

    /// Whether the session has answered and only waits for its subagents.
    pub fn is_waiting(&self, session: &str) -> bool {
        self.state.lock().waiting.contains(session)
    }

    /// Ends the wait of a session, because the user goes on. False when it was
    /// not waiting.
    pub fn release(&self, session: &str) -> bool {
        let was_waiting = self.state.lock().waiting.remove(session);
        if was_waiting {
            self.wake();
        }
        was_waiting
    }

    pub fn wake(&self) {
        self.changed.notify_waiters();
    }

    /// Waits until a subagent has ended.
    pub async fn ended(&self, id: &str) {
        self.until(|state| (!state.live.contains_key(id)).then_some(())).await;
    }

    /// Waits until `is_free`. Whoever makes it so calls `wake`.
    pub async fn until_free(&self, is_free: impl Fn() -> bool) {
        self.until(|_| is_free().then_some(())).await;
    }

    async fn until<T>(&self, mut ready: impl FnMut(&mut State) -> Option<T>) -> T {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(value) = ready(&mut self.state.lock()) {
                return value;
            }
            changed.await;
        }
    }
}

/// A subagent that runs or waits for a slot.
pub struct LiveSubagent {
    registry: Arc<SubagentRegistry>,
    id: String,
}

impl Drop for LiveSubagent {
    fn drop(&mut self) {
        self.registry.state.lock().live.remove(&self.id);
        self.registry.wake();
    }
}

/// The right to run, or a place in the queue for it.
pub struct Slot {
    registry: Arc<SubagentRegistry>,
    id: String,
    is_running: bool,
}

impl Drop for Slot {
    fn drop(&mut self) {
        {
            let mut state = self.registry.state.lock();
            if self.is_running {
                state.running -= 1;
            } else {
                state.queue.retain(|id| *id != self.id);
            }
        }
        self.registry.wake();
    }
}

struct Waiting<'a> {
    registry: &'a SubagentRegistry,
    session: &'a str,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.registry.state.lock().waiting.remove(self.session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enter(registry: &Arc<SubagentRegistry>, id: &str) -> LiveSubagent {
        registry.register("parent", id, true, SessionCancelToken::new()).unwrap()
    }

    #[tokio::test]
    async fn a_run_that_is_cut_off_leaves_nothing_behind() {
        let registry = SubagentRegistry::new();
        let task = tokio::spawn({
            let registry = Arc::clone(&registry);
            async move {
                let _live = enter(&registry, "task-1");
                let _slot = registry.slot("task-1", 1).await;
                std::future::pending::<()>().await;
            }
        });
        while registry.state.lock().running == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(registry.live_children("parent"), ["task-1"]);
        task.abort();
        let _ = task.await;

        assert!(registry.live_children("parent").is_empty());
        assert!(!registry.cancel("task-1"));
        enter(&registry, "task-1");
        assert_eq!(registry.state.lock().running, 0);
    }

    #[tokio::test]
    async fn subagents_over_the_limit_run_in_order() {
        let registry = SubagentRegistry::new();
        let first = registry.slot("a", 1).await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut waiting = Vec::new();
        for id in ["b", "c", "d"] {
            let (registry, order) = (Arc::clone(&registry), Arc::clone(&order));
            let before = registry.state.lock().queue.len();
            let entered = Arc::clone(&registry);
            waiting.push(tokio::spawn(async move {
                let _slot = registry.slot(id, 1).await;
                order.lock().push(id);
            }));
            while entered.state.lock().queue.len() == before {
                tokio::task::yield_now().await;
            }
        }
        // One that gives up does not hold up the others.
        waiting.remove(1).abort();
        assert!(order.lock().is_empty());
        drop(first);
        for task in waiting {
            task.await.unwrap();
        }
        assert_eq!(*order.lock(), ["b", "d"]);
    }

    #[test]
    fn no_message_gets_lost_when_a_subagent_ends() {
        let registry = SubagentRegistry::new();
        let live = enter(&registry, "task-1");
        assert_eq!(registry.post("task-1", "also this"), Posted::Queued);
        assert!(!registry.close_if_idle("task-1"));
        assert_eq!(registry.take_messages("task-1"), ["also this"]);
        assert!(registry.close_if_idle("task-1"));
        assert_eq!(registry.post("task-1", "too late"), Posted::Closing);
        drop(live);
        assert_eq!(registry.post("task-1", "too late"), Posted::NotRunning);
    }

    #[test]
    fn subagents_cannot_start_subagents() {
        let registry = SubagentRegistry::new();
        assert_eq!(registry.check_spawn("chat", None), Ok(()));
        assert_eq!(registry.check_spawn("chat", Some("chat")), Err(DenyReason::SelfTarget));
        assert_eq!(registry.check_spawn("task-1", None), Err(DenyReason::DepthExceeded));
    }
}
