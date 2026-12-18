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
    use super::*;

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
