// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use dapper_access::Policy;
use dapper_session::SessionId;
use dapper_session::observation::CallId;

use crate::observation::Observation;
use crate::observation::Publisher;
use crate::observation::Reader;

pub(crate) struct Capture {
    pub(crate) policy: Policy,
    next_call: AtomicU64,
    publisher: Publisher,
}

// Never include captured labels or program data in tracker diagnostics.
impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl Capture {
    pub(super) fn start(session: SessionId, policy: Policy) -> Self {
        Self {
            policy,
            next_call: AtomicU64::new(1),
            publisher: Publisher::start(session),
        }
    }

    pub(crate) fn next_call(&self) -> CallId {
        CallId(self.next_call.fetch_add(1, Ordering::Relaxed))
    }

    pub(super) fn reader(&self) -> Reader {
        self.publisher.reader()
    }

    pub(crate) fn publish(&self, observation: Observation) {
        self.publisher.publish(observation);
    }
}
