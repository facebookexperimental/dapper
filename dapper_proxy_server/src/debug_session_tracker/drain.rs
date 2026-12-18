// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::hash::BuildHasher;
use std::hash::RandomState;
use std::sync::LazyLock;

use dapper_dap_protocol::data_types::Seq;

// DAP requires one reply per request. Beyond the exact ID budget, drain all
// requests through the last spill, not subsequent traffic. The fingerprint
// prevents a repeated response alone from paying off a different request.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Drain {
    first: i64,
    last: i64,
    pub(super) through: i64,
    all: Balance,
    barrier: Balance,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Balance {
    count: u64,
    checksum: u64,
}

impl Balance {
    fn answer(&mut self, hash: u64) {
        self.count = self.count.saturating_sub(1);
        self.checksum = self.checksum.wrapping_sub(hash);
    }
}

fn fingerprint(seq: Seq) -> u64 {
    static HASH: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    HASH.hash_one(seq)
}

impl Drain {
    pub(super) fn new(seq: Seq) -> Self {
        Self {
            first: seq.as_i64(),
            last: seq.as_i64(),
            through: seq.as_i64(),
            all: Balance::default(),
            barrier: Balance::default(),
        }
    }

    pub(super) fn dispatch(&mut self, seq: Seq, spill: bool) {
        self.last = seq.as_i64();
        self.all.count += 1;
        self.all.checksum = self.all.checksum.wrapping_add(fingerprint(seq));
        if spill {
            self.through = self.last;
            self.barrier = self.all;
        }
    }

    pub(super) fn answered(&mut self, seq: Seq) -> bool {
        if !(self.first..=self.last).contains(&seq.as_i64()) {
            return false;
        }
        let hash = fingerprint(seq);
        self.all.answer(hash);
        if seq.as_i64() <= self.through {
            self.barrier.answer(hash);
        }
        self.barrier == Balance::default()
    }
}
