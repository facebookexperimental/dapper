// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::BTreeMap;
use std::collections::VecDeque;

use super::Boundary;
use super::Command;
use super::MAX_PENDING;
use super::Overflow;
use super::ResponseBody;
use super::Seq;
use super::dap;

pub(super) enum Reply {
    Other,
    Answered,
    Boundary(Boundary),
}

#[derive(Debug, Default)]
pub(super) struct Movements {
    pending: BTreeMap<i64, Movement>,
    overflow: Overflow,
    spilled_start: Option<i64>,
    // Each full stop can explain one successful request dispatched by this
    // cutoff. Rejections neither consume a stop nor change who was eligible.
    stops: VecDeque<i64>,
    awaiting_state: Option<i64>,
    // A stop for an acknowledged resume cannot also explain an unanswered step.
    acknowledged: Option<i64>,
}

#[derive(Debug)]
struct Movement {
    command: Command,
    boundary: Option<Boundary>,
    stop: EarlyStop,
}

impl Movement {
    fn starts_debuggee(&self) -> bool {
        matches!(self.boundary, Some(Boundary::Start | Boundary::Restart))
    }
}

#[derive(Debug, PartialEq)]
enum EarlyStop {
    None,
    Full,
    // A partial stop can establish a new debuggee but cannot finish a raw move.
    StartOnly,
}

impl Movements {
    pub(super) fn dispatch(
        &mut self,
        seq: Seq,
        movement: Option<Command>,
        boundary: Option<Boundary>,
    ) {
        if boundary.is_some() {
            self.overflow.seal();
        }
        // Ordinary moves cannot spend the slots needed to recognize a new
        // lifetime. Even beyond that budget, protect later writes on exit.
        let spill = movement.is_some()
            && self.pending.len() >= MAX_PENDING
            && (boundary.is_none()
                || self
                    .pending
                    .values()
                    .filter(|m| m.boundary.is_some())
                    .count()
                    >= MAX_PENDING);
        self.overflow.dispatch(seq, spill);
        if spill && matches!(boundary, Some(Boundary::Start | Boundary::Restart)) {
            self.spilled_start.get_or_insert(seq.as_i64());
        }
        if !spill && let Some(command) = movement {
            self.pending.insert(
                seq.as_i64(),
                Movement {
                    command,
                    boundary,
                    stop: EarlyStop::None,
                },
            );
        }
    }

    pub(super) fn is_clear(&self) -> bool {
        self.pending.is_empty() && self.overflow.is_clear() && self.awaiting_state.is_none()
    }

    pub(super) fn uncertain(&self) -> bool {
        self.awaiting_state.is_some()
            || !self.overflow.is_clear()
            || self.pending.values().any(|m| m.command == Command::Unknown)
    }

    pub(super) fn dropped_reply(&mut self, seq: Seq) {
        if self.pending.contains_key(&seq.as_i64()) {
            // The synthetic rejection cannot give this move's stop to another move.
            self.consume_stop(seq.as_i64());
            self.lost_state(seq.as_i64());
        }
    }

    pub(super) fn lost_state(&mut self, through: i64) {
        self.awaiting_state = self.awaiting_state.max(Some(through));
    }

    fn retire_through(&mut self, seq: i64) {
        self.pending.retain(|id, _| *id > seq);
        self.stops.retain(|id| *id > seq);
        self.awaiting_state = self.awaiting_state.filter(|id| *id > seq);
        self.acknowledged = self.acknowledged.filter(|id| *id > seq);
        self.overflow.retire_through(seq);
        if self.overflow.is_clear() {
            self.spilled_start = None;
        }
    }

    pub(super) fn end(&mut self, last_dispatch: i64) -> i64 {
        let start = self
            .pending
            .iter()
            .find_map(|(&seq, m)| m.starts_debuggee().then_some(seq));
        let through = start
            .into_iter()
            .chain(self.spilled_start)
            .min()
            .map_or(last_dispatch, |seq| seq - 1);
        self.retire_through(through);
        through
    }

    pub(super) fn continued(&mut self) {
        // Continued and the following Stopped can describe the same move.
        self.acknowledged = self.acknowledged.max(self.awaiting_state.take());
    }

    pub(super) fn stopped(&mut self, all_threads: bool) {
        if !all_threads {
            for movement in self.pending.values_mut().filter(|m| m.starts_debuggee()) {
                if movement.stop == EarlyStop::None {
                    movement.stop = EarlyStop::StartOnly;
                }
            }
            return;
        }
        let claimed = self.acknowledged.take().max(self.awaiting_state.take());
        if claimed.is_none()
            && self.overflow.is_clear()
            && let Some((&through, _)) = self.pending.last_key_value()
        {
            // Later stops cover a superset of the still-pending requests.
            while self.stops.len() >= self.pending.len() {
                self.stops.pop_front();
            }
            self.stops.push_back(through);
        }
        for (&seq, movement) in &mut self.pending {
            if movement.stop == EarlyStop::None {
                movement.stop = if movement.starts_debuggee() && claimed.is_some_and(|id| id <= seq)
                {
                    EarlyStop::StartOnly
                } else {
                    EarlyStop::Full
                };
            }
        }
    }

    fn consume_stop(&mut self, seq: i64) -> bool {
        // Spend the least flexible stop first, independent of reply order.
        let Some(i) = self.stops.iter().position(|&through| through >= seq) else {
            return false;
        };
        self.stops.remove(i);
        true
    }

    pub(super) fn reply(&mut self, response: &dap::Response) -> Reply {
        let seq = response.request_seq.as_i64();
        if let Some(through) = self.overflow.answered(response.request_seq) {
            if self.overflow.is_clear() {
                self.spilled_start = None;
            }
            self.lost_state(through);
        }
        let Some(movement) = self.pending.remove(&seq) else {
            return Reply::Other;
        };
        if !response.success {
            return Reply::Answered;
        }
        let confirmed = !matches!(response.body, ResponseBody::Unknown(_))
            && response.command_name().parse() == Ok(movement.command);
        let boundary = movement.boundary.filter(|_| confirmed);
        if boundary.is_some() {
            self.retire_through(seq - 1);
        }
        match movement.stop {
            _ if matches!(boundary, Some(Boundary::Disconnect)) => self.lost_state(seq),
            EarlyStop::StartOnly if boundary.is_some() => {}
            EarlyStop::Full if self.consume_stop(seq) => {}
            EarlyStop::None if confirmed && movement.command != Command::Unknown => {
                self.acknowledged = self.acknowledged.max(Some(seq));
            }
            _ => self.lost_state(seq),
        }
        boundary.map_or(Reply::Answered, Reply::Boundary)
    }
}
