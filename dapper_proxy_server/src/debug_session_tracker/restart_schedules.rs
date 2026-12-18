// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Step {
    Dispatch(i64),
    Reply(i64),
    Stop(i64),
}

// Dispatches are ordered and every reply follows its request. The two stop
// events have no request ID, so they can occur anywhere relative to either.
pub(super) fn schedules(visit: impl Fn(&[Step])) {
    fn extend(steps: &mut Vec<Step>, visit: &impl Fn(&[Step])) {
        if steps.len() == 8 {
            visit(steps);
            return;
        }
        for seq in 1..=3 {
            let step = if !steps.contains(&Step::Dispatch(seq)) {
                if seq > 1 && !steps.contains(&Step::Dispatch(seq - 1)) {
                    continue;
                }
                Step::Dispatch(seq)
            } else if !steps.contains(&Step::Reply(seq)) {
                Step::Reply(seq)
            } else {
                continue;
            };
            steps.push(step);
            extend(steps, visit);
            steps.pop();
        }
        if !steps.contains(&Step::Stop(2)) {
            let tid = if steps.contains(&Step::Stop(1)) { 2 } else { 1 };
            steps.push(Step::Stop(tid));
            extend(steps, visit);
            steps.pop();
        }
    }
    extend(&mut Vec::new(), &visit);
}
