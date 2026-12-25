//! Pure-Rust state machine governing Session 0 worker lifecycle and console-session switches.

/// Decision returned by [`ServiceSupervisorState`] after a lifecycle event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorAction {
    /// Leave the current worker untouched.
    KeepRunning,
    /// Spawn a new worker inside `session_id`.
    SpawnWorker {
        /// Target Windows console session identifier.
        session_id: u32,
    },
    /// Terminate the worker in `old_session_id` and start one in `new_session_id`.
    RestartWorker {
        /// Previous session identifier.
        old_session_id: u32,
        /// Newly active console session identifier.
        new_session_id: u32,
    },
    /// Stop the active worker cleanly for service shutdown.
    StopWorker,
}

/// Tracks the active console session worker and crash-restart backoff.
#[derive(Debug, Clone)]
pub struct ServiceSupervisorState {
    active_session_id: Option<u32>,
    stopping: bool,
    consecutive_exits: u32,
}

impl Default for ServiceSupervisorState {
    fn default() -> Self {
        Self::new()
    }
}

impl ServiceSupervisorState {
    /// Creates an idle supervisor state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active_session_id: None,
            stopping: false,
            consecutive_exits: 0,
        }
    }

    /// Reacts to a change in the active Windows console session ID.
    pub fn on_console_session_changed(&mut self, new_session_id: u32) -> SupervisorAction {
        if self.stopping || new_session_id == u32::MAX {
            return SupervisorAction::KeepRunning;
        }
        match self.active_session_id {
            None => {
                self.active_session_id = Some(new_session_id);
                self.consecutive_exits = 0;
                SupervisorAction::SpawnWorker {
                    session_id: new_session_id,
                }
            }
            Some(old_id) if old_id != new_session_id => {
                self.active_session_id = Some(new_session_id);
                self.consecutive_exits = 0;
                SupervisorAction::RestartWorker {
                    old_session_id: old_id,
                    new_session_id,
                }
            }
            Some(_) => SupervisorAction::KeepRunning,
        }
    }

    /// Reacts to an unexpected worker exit, returning `(action, backoff_ms)`.
    pub fn on_worker_exited(&mut self, fallback_session_id: u32) -> (SupervisorAction, u64) {
        if self.stopping {
            self.active_session_id = None;
            return (SupervisorAction::StopWorker, 0);
        }
        let target = if fallback_session_id != u32::MAX {
            fallback_session_id
        } else {
            self.active_session_id.unwrap_or(fallback_session_id)
        };
        if target == u32::MAX {
            self.active_session_id = None;
            return (SupervisorAction::KeepRunning, 500);
        }
        self.consecutive_exits = self.consecutive_exits.saturating_add(1);
        let backoff_ms = (250u64 << self.consecutive_exits.min(4)).min(5_000);
        self.active_session_id = Some(target);
        (
            SupervisorAction::SpawnWorker { session_id: target },
            backoff_ms,
        )
    }

    /// Marks the supervisor as shutting down.
    pub const fn on_stop_requested(&mut self) -> SupervisorAction {
        self.stopping = true;
        self.active_session_id = None;
        SupervisorAction::StopWorker
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supervisor_handles_console_switches_backoff_and_stop() {
        let mut sup = ServiceSupervisorState::new();
        assert_eq!(
            sup.on_console_session_changed(1),
            SupervisorAction::SpawnWorker { session_id: 1 }
        );
        assert_eq!(
            sup.on_console_session_changed(1),
            SupervisorAction::KeepRunning
        );
        assert_eq!(
            sup.on_console_session_changed(2),
            SupervisorAction::RestartWorker {
                old_session_id: 1,
                new_session_id: 2,
            }
        );

        let (act, backoff) = sup.on_worker_exited(2);
        assert_eq!(act, SupervisorAction::SpawnWorker { session_id: 2 });
        assert!(backoff >= 500);

        assert_eq!(sup.on_stop_requested(), SupervisorAction::StopWorker);
        let (stopped, _) = sup.on_worker_exited(2);
        assert_eq!(stopped, SupervisorAction::StopWorker);
    }
}
