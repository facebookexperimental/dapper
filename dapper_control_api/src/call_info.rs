// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Who makes a control-plane call and why. Clients send it with each call,
//! so the proxy can record it next to what the call did. Callers are not
//! authenticated: this is what a caller says about itself.

use dapper_tracing::normalize_reason;
use tonic::metadata::BinaryMetadataValue;
use tonic::metadata::MetadataMap;

/// UTF-8, so binary metadata: tonic base64-encodes it on the wire.
const REASON_KEY: &str = "dapper-reason-bin";
const CALLER_KEY: &str = "dapper-caller-bin";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallInfo {
    /// The caller's name for itself, such as `--caller-to-log` or an MCP
    /// client's name.
    pub caller: Option<String>,
    /// Why the call is made, as the caller put it.
    pub reason: Option<String>,
}

impl CallInfo {
    /// What a call's metadata says, normalized like a logged reason: one
    /// line, no control characters, at most 200 characters.
    pub fn from_metadata(metadata: &MetadataMap) -> Self {
        let read = |key| {
            let bytes = metadata.get_bin(key)?.to_bytes().ok()?;
            normalize_reason(&String::from_utf8_lossy(&bytes))
        };
        Self {
            caller: read(CALLER_KEY),
            reason: read(REASON_KEY),
        }
    }

    /// Add to a call's metadata, normalized before sending too: a label
    /// past the transport's header limit would fail the call itself.
    pub(crate) fn attach(&self, metadata: &mut MetadataMap) {
        let entries = [(CALLER_KEY, &self.caller), (REASON_KEY, &self.reason)];
        for (key, value) in entries {
            if let Some(value) = value.as_deref().and_then(normalize_reason) {
                metadata.insert_bin(key, BinaryMetadataValue::from_bytes(value.as_bytes()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(info: CallInfo) -> CallInfo {
        let mut metadata = MetadataMap::new();
        info.attach(&mut metadata);
        CallInfo::from_metadata(&metadata)
    }

    #[test]
    fn call_info_survives_the_round_trip_in_any_script() {
        let info = CallInfo {
            caller: Some("claude-code".to_owned()),
            reason: Some("pourquoi le total est faux? 合計が違う".to_owned()),
        };
        assert_eq!(round_trip(info.clone()), info);
    }

    #[test]
    fn a_reason_is_normalized_like_a_logged_one() {
        let received = round_trip(CallInfo {
            caller: None,
            reason: Some(format!("line one\nline\ttwo {}", "x".repeat(400))),
        });
        let reason = received.reason.expect("the reason arrives");
        assert!(reason.starts_with("line one line two "), "got {reason}");
        assert!(
            reason.chars().count() <= 200,
            "a reason is capped at 200 characters, got {}",
            reason.chars().count()
        );
    }

    #[test]
    fn an_oversized_label_is_cut_before_it_is_sent() {
        let info = CallInfo {
            caller: Some("c".repeat(20 * 1024)),
            reason: None,
        };
        let mut metadata = MetadataMap::new();
        info.attach(&mut metadata);
        let sent = metadata.get_bin(CALLER_KEY).unwrap().to_bytes().unwrap();
        assert!(sent.len() <= 200, "sent {} bytes", sent.len());
    }

    #[test]
    fn empty_call_info_attaches_nothing() {
        let mut metadata = MetadataMap::new();
        CallInfo::default().attach(&mut metadata);
        assert!(metadata.is_empty());
        assert_eq!(CallInfo::from_metadata(&metadata), CallInfo::default());
    }
}
