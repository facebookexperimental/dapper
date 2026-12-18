// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Passive observations of one debug session. These are not debugger commands.

use dapper_access::Operation;
use dapper_access::Policy;

pub mod inspection;

/// One control-plane invocation, not a DAP sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallKind {
    Evaluate,
    Stop,
    Threads,
    StackTrace,
    Scopes,
    Variables,
    Navigate,
    SetVariable,
    SetBreakpoints,
    SetExceptionBreakpoints,
    Raw,
    Capabilities,
    Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallOutcome {
    Returned,
    Rejected,
    TimedOut,
    Failed,
    /// The caller went away. The adapter may still be working.
    Abandoned,
}

/// Completes one observed call, including when its future is dropped before it returns.
#[must_use]
pub struct CallGuard {
    finish: Option<Box<dyn FnOnce(CallOutcome) + Send + Sync>>,
    is_timeout: fn(&anyhow::Error) -> bool,
}

impl CallGuard {
    /// `finish` runs once, synchronously, with no request or error payload.
    pub fn new(finish: impl FnOnce(CallOutcome) + Send + Sync + 'static) -> Self {
        Self {
            finish: Some(Box::new(finish)),
            is_timeout: |_| false,
        }
    }

    /// Recognize the implementation's timeout type without exposing errors to the observer.
    pub fn with_timeout_error<E: std::error::Error + Send + Sync + 'static>(mut self) -> Self {
        self.is_timeout = |error| error.is::<E>() || error.chain().any(|cause| cause.is::<E>());
        self
    }

    pub fn is_timeout(&self, error: &anyhow::Error) -> bool {
        (self.is_timeout)(error)
    }

    /// Report the result instead of the `Abandoned` outcome of an unfinished call.
    pub fn finish(mut self, outcome: CallOutcome) {
        if let Some(finish) = self.finish.take() {
            finish(outcome);
        }
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if let Some(finish) = self.finish.take() {
            finish(CallOutcome::Abandoned);
        }
    }
}

/// A bounded UTF-8 prefix, including for producers outside the metadata decoder.
#[derive(Debug, Clone, PartialEq, Eq, derive_more::Deref)]
pub struct Label(#[deref(forward)] Box<str>);

impl Label {
    pub const MAX_BYTES: usize = 800;
}

impl From<&str> for Label {
    fn from(text: &str) -> Self {
        Self(text[..text.floor_char_boundary(Self::MAX_BYTES)].into())
    }
}

/// Free text is self-reported, never an authenticated identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Labels {
    Withheld,
    Visible {
        caller: Option<Label>,
        reason: Option<Label>,
    },
}

impl CallKind {
    /// Check before decoding untrusted call metadata.
    pub fn allows_labels(self, policy: Policy, overridden: bool) -> bool {
        let allowed = policy.allowed();
        if overridden
            || !allowed.contains(Operation::Inspect)
            || !allowed.contains(Operation::ReadValues)
        {
            return false;
        }
        match self {
            Self::Evaluate => allowed.contains(Operation::Evaluate),
            Self::Stop => allowed.contains(Operation::Stop),
            Self::Navigate => allowed.contains(Operation::Navigate),
            Self::SetVariable => allowed.contains(Operation::SetVariable),
            Self::SetBreakpoints | Self::SetExceptionBreakpoints => {
                allowed.contains(Operation::Breakpoints)
            }
            Self::Raw => policy == Policy::UNRESTRICTED,
            Self::Threads
            | Self::StackTrace
            | Self::Scopes
            | Self::Variables
            | Self::Capabilities
            | Self::Status => true,
        }
    }

    /// Apply the ordinary session policy before retaining either label.
    pub fn labels(
        self,
        policy: Policy,
        overridden: bool,
        caller: Option<&str>,
        reason: Option<&str>,
    ) -> Labels {
        if !self.allows_labels(policy, overridden) {
            return Labels::Withheld;
        }
        Labels::Visible {
            caller: caller.map(Label::from),
            reason: reason.map(Label::from),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn a_timeout_is_identified_by_type_not_text() {
        let guard = CallGuard::new(|_| {}).with_timeout_error::<mpsc::RecvTimeoutError>();
        let timeout = anyhow::Error::new(mpsc::RecvTimeoutError::Timeout).context("waiting");
        assert!(guard.is_timeout(&timeout));
        let same_text = anyhow::Error::msg(format!("{timeout:#}"));
        assert!(!guard.is_timeout(&same_text));
    }

    #[test]
    fn a_timeout_wrapped_as_an_error_source_is_still_a_timeout() {
        #[derive(Debug, thiserror::Error)]
        #[error("request failed")]
        struct RequestFailed(#[source] mpsc::RecvTimeoutError);

        let guard = CallGuard::new(|_| {}).with_timeout_error::<mpsc::RecvTimeoutError>();
        let wrapped = anyhow::Error::new(RequestFailed(mpsc::RecvTimeoutError::Timeout));
        assert!(guard.is_timeout(&wrapped));
    }

    #[test]
    fn only_unfinished_calls_are_abandoned() {
        let (tx, rx) = mpsc::channel();
        let guard = || {
            let tx = tx.clone();
            CallGuard::new(move |outcome| tx.send(outcome).unwrap())
        };
        guard().finish(CallOutcome::Returned);
        drop(guard());
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [CallOutcome::Returned, CallOutcome::Abandoned]
        );
    }

    #[test]
    fn unwinding_abandons_the_call_once() {
        let (tx, rx) = mpsc::channel();
        let result = std::panic::catch_unwind(move || {
            let _guard = CallGuard::new(move |outcome| tx.send(outcome).unwrap());
            panic!("dispatch panicked");
        });
        assert!(result.is_err());
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [CallOutcome::Abandoned]);
    }

    #[test]
    fn labels_never_inherit_an_override_or_a_denied_operation() {
        let limited = Policy::try_new(Operation::Inspect | Operation::ReadValues).unwrap();
        for (kind, policy, overridden) in [
            (CallKind::Threads, Policy::UNRESTRICTED, true),
            (CallKind::Evaluate, limited, false),
            (CallKind::Raw, limited, false),
            (
                CallKind::Threads,
                Policy::from_grants(["inspect".parse().unwrap()]),
                false,
            ),
        ] {
            assert_eq!(
                kind.labels(policy, overridden, Some("agent"), Some("secret")),
                Labels::Withheld
            );
        }
        assert_eq!(
            CallKind::Threads.labels(limited, false, None, None),
            Labels::Visible {
                caller: None,
                reason: None
            }
        );
    }

    #[test]
    fn a_label_is_cut_only_at_a_character_boundary() {
        let text = "界".repeat(300);
        let caller = "a".repeat(801);
        let Labels::Visible { caller, reason } =
            CallKind::Threads.labels(Policy::UNRESTRICTED, false, Some(&caller), Some(&text))
        else {
            panic!("expected visible labels");
        };
        assert_eq!(caller.unwrap().len(), 800);
        assert_eq!(&*reason.unwrap(), "界".repeat(266));
    }
}
