// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Read-only evidence from a debug session. No adapter or control-plane handles.

mod current;
mod feed;
mod history;

pub use current::Current;
pub use dapper_observation::Evidence;
pub use dapper_observation::Execution;
pub use dapper_observation::Observation;
pub use dapper_observation::Origin;
pub use dapper_observation::Read;
pub use dapper_observation::StopReason;
pub(crate) use feed::Publisher;
pub use feed::Reader;
pub use feed::Snapshot;
pub use history::Cursor;
pub use history::Entry;
pub use history::ReadError;
