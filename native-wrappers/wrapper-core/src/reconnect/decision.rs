//! One asynchronous host decision per eligible classified failure.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::handle::Shared;
use crate::{Error, ErrorCode, ErrorKind, Result, RetryBudget};

use super::{RetryStep, State};

/// Bounded scalar observations only. No peer text, credentials or source chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryContext {
    pub protocol: crate::ProtocolVersion,
    pub phase: crate::ConnectionPhase,
    pub code: ErrorCode,
    pub native_failure: Option<crate::NativeFailureDetails>,
    pub broker_reason: Option<u8>,
    pub cycles_started: u64,
    pub retries_since_reset: u64,
    pub budget: RetryBudget,
    pub reset_count: u64,
    pub remaining_backoff: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryDecision {
    Stop,
    /// Permit a retry under the existing schedule.
    Retry,
    /// Also require this much time to elapse after the reply, even for a requested attempt.
    Delay(Duration),
}

/// Return promptly. Complete inline or move the responder to another task.
/// Nonblocking scheduling and observation are permitted during invocation.
#[derive(Clone)]
pub struct RetryDecisionConfig {
    pub timeout: Duration,
    pub decide: Arc<dyn Fn(RetryContext, Arc<RetryResponder>) + Send + Sync>,
}

impl PartialEq for RetryDecisionConfig {
    fn eq(&self, other: &Self) -> bool {
        self.timeout == other.timeout && Arc::ptr_eq(&self.decide, &other.decide)
    }
}
impl Eq for RetryDecisionConfig {}

/// One shared reply slot. Dropping the last unanswered reference stops retries.
/// Retaining this handle does not keep the client or callback owner alive.
pub struct RetryResponder {
    shared: Weak<Shared>,
    // Retain the original allocation's identity even after Arc::into_inner.
    identity: Weak<Self>,
    // Avoid locking the schedule on Drop after successful completion.
    answered: AtomicBool,
}

impl RetryResponder {
    /// # Errors
    /// Returns `InvalidState` after cancellation, expiry or the first accepted reply.
    /// An unrepresentable delay is rejected without consuming the slot.
    pub fn complete(&self, decision: RetryDecision) -> Result<()> {
        let shared = self.shared.upgrade().ok_or_else(stale)?;
        // Payload destruction may call complete while admission is locked.
        // Serialize with competing replies and cycle start on the schedule
        // alone. Check committed shutdown while the slot cannot change.
        let mut state = shared.reconnect.state.lock();
        let pending = state.decisions.as_deref_mut().ok_or_else(stale)?;
        if !shared.retry_reply_allowed() {
            return Err(stale());
        }
        pending.reply(self, decision)?;
        self.answered.store(true, Ordering::Relaxed);
        drop(state);
        shared.notify_progress();
        Ok(())
    }
}

impl Drop for RetryResponder {
    fn drop(&mut self) {
        // A rejected command can drop its payload owner under the admission
        // gate. Only mark this slot abandoned. The driver arbitrates shutdown.
        if !*self.answered.get_mut()
            && let Some(shared) = self.shared.upgrade()
            && shared.reconnect.abandon(self)
        {
            shared.notify_progress();
        }
    }
}

fn stale() -> Error {
    Error::new(ErrorKind::Admission, "retry decision is no longer pending")
        .with_code(ErrorCode::InvalidState)
}

pub(super) enum Decisions {
    Idle,
    Needed,
    Pending {
        token: Weak<RetryResponder>,
        deadline: Instant,
    },
    Delayed(Instant),
    Stopped,
    Abandoned,
}

impl Decisions {
    pub(super) fn stopped(&self) -> bool {
        matches!(self, Self::Stopped | Self::Abandoned)
            || matches!(self, Self::Pending { deadline, .. } if *deadline <= Instant::now())
    }

    pub(super) const fn minimum(&self) -> Option<Instant> {
        match *self {
            Self::Delayed(deadline) => Some(deadline),
            _ => None,
        }
    }

    pub(super) fn check(&mut self, now: Instant) -> Result<Option<RetryStep>> {
        let (kind, code, message) = match *self {
            Self::Needed => return Ok(Some(RetryStep::Decide)),
            Self::Pending { deadline, .. } | Self::Delayed(deadline) if deadline > now => {
                return Ok(Some(RetryStep::Wait(Some(deadline))));
            }
            Self::Pending { .. } => (
                ErrorKind::Timeout,
                ErrorCode::RetryDecisionTimeout,
                "retry decision timed out",
            ),
            Self::Stopped => (
                ErrorKind::Network,
                ErrorCode::RetryStopped,
                "application stopped retries",
            ),
            Self::Abandoned => (
                ErrorKind::Internal,
                ErrorCode::RetryDecisionAbandoned,
                "retry decision abandoned",
            ),
            Self::Delayed(_) | Self::Idle => {
                *self = Self::Idle;
                return Ok(None);
            }
        };
        Err(Error::new(kind, message)
            .with_code(code)
            .with_retryable(false))
    }

    fn pending_for(&self, token: &RetryResponder, now: Instant) -> bool {
        matches!(self, Self::Pending { token: current, deadline }
            if current.ptr_eq(&token.identity) && now < *deadline)
    }

    fn reply(&mut self, token: &RetryResponder, decision: RetryDecision) -> Result<()> {
        let now = Instant::now();
        if !self.pending_for(token, now) {
            return Err(stale());
        }
        *self = match decision {
            RetryDecision::Stop => Self::Stopped,
            RetryDecision::Retry => Self::Idle,
            RetryDecision::Delay(delay) => {
                Self::Delayed(now.checked_add(delay).ok_or_else(|| {
                    Error::configuration("retry delay exceeds platform timer range")
                })?)
            }
        };
        Ok(())
    }
}

impl State {
    fn retry_context(&self, now: Instant) -> RetryContext {
        let error = self.last.as_ref().expect("eligible failure");
        let context = error.context();
        RetryContext {
            protocol: context.protocol.expect("driver protocol"),
            phase: context.phase.expect("driver phase"),
            code: error.code(),
            native_failure: error.native_failure().copied(),
            broker_reason: error.broker_reason(),
            cycles_started: self.cycles,
            retries_since_reset: self.retries,
            budget: self.budget(),
            reset_count: self.resets,
            remaining_backoff: self
                .due
                .map_or(Duration::ZERO, |due| due.saturating_duration_since(now)),
        }
    }
}

impl RetryDecisionConfig {
    pub(crate) fn dispatch(&self, shared: &Arc<Shared>) {
        let mut state = shared.reconnect.state.lock();
        let now = Instant::now();
        let context = state.retry_context(now);
        let decisions = state.decisions.as_deref_mut().expect("registered decision");
        let deadline = now.checked_add(self.timeout).unwrap_or(now);
        let token = Arc::new_cyclic(|identity| RetryResponder {
            shared: Arc::downgrade(shared),
            identity: identity.clone(),
            answered: AtomicBool::new(false),
        });
        *decisions = Decisions::Pending {
            token: Arc::downgrade(&token),
            deadline,
        };
        drop(state);
        // The driver panic boundary also covers host panics. Never run host
        // code with the admission gate or schedule lock held.
        crate::runtime::with_host_callback(|| (self.decide)(context, token));
    }
}

impl super::Controller {
    fn abandon(&self, token: &RetryResponder) -> bool {
        if let Some(decisions) = self.state.lock().decisions.as_deref_mut()
            && decisions.pending_for(token, Instant::now())
        {
            *decisions = Decisions::Abandoned;
            return true;
        }
        false
    }

    #[cfg(test)]
    pub(crate) fn expire_pending_decision(&self) {
        match self.state.lock().decisions.as_deref_mut() {
            Some(Decisions::Pending { deadline, .. }) => *deadline = Instant::now(),
            _ => panic!("expected a pending decision"),
        }
    }
}
