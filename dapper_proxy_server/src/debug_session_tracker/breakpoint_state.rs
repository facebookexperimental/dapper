// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use dapper_dap_protocol::data_types::Breakpoint;
use dapper_dap_protocol::data_types::BreakpointId;
use dapper_dap_protocol::data_types::Seq;
use dapper_dap_protocol::data_types::Source;
use dapper_dap_protocol::data_types::SourceBreakpoint;
use dapper_dap_protocol::enums::BreakpointEventReason;
use dapper_dap_protocol::events::BreakpointEventBody;
use dapper_dap_protocol::events::EventKind;
use dapper_dap_protocol::protocol::Event;
use dapper_dap_protocol::protocol::Response;
use dapper_dap_protocol::responses::ResponseBody;
use dapper_session::BreakpointInfo;

use super::ClientType;

/// Represents the difference between old and new breakpoints
#[derive(Debug)]
pub struct BreakpointDiff {
    pub to_add: Vec<BreakpointInfo>,
    pub to_remove: Vec<BreakpointInfo>,
}

impl BreakpointDiff {
    pub(super) fn between(
        old_breakpoints: &[BreakpointInfo],
        new_breakpoints: &[BreakpointInfo],
    ) -> Self {
        let mut old_matched = vec![false; old_breakpoints.len()];
        let mut to_add = Vec::new();

        for new_bp in new_breakpoints {
            if let Some(old_idx) = old_breakpoints
                .iter()
                .enumerate()
                .position(|(i, old_bp)| !old_matched[i] && old_bp == new_bp)
            {
                old_matched[old_idx] = true;
            } else {
                to_add.push(new_bp.clone());
            }
        }

        let to_remove: Vec<_> = old_breakpoints
            .iter()
            .enumerate()
            .filter(|&(i, _)| !old_matched[i])
            .map(|(_, old_bp)| old_bp.clone())
            .collect();

        tracing::debug!(
            to_add_count = to_add.len(),
            to_add_lines = ?to_add.iter().map(|bp| (bp.line, bp.id)).collect::<Vec<_>>(),
            to_remove_count = to_remove.len(),
            to_remove_lines = ?to_remove.iter().map(|bp| (bp.line, bp.id)).collect::<Vec<_>>(),
            "Breakpoint diff computed"
        );

        Self { to_add, to_remove }
    }

    pub(crate) fn events(&self, path: &str) -> impl Iterator<Item = Event> {
        let name = Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path);
        [
            (BreakpointEventReason::Removed, &self.to_remove),
            (BreakpointEventReason::New, &self.to_add),
        ]
        .into_iter()
        .flat_map(move |(reason, breakpoints)| {
            breakpoints
                .iter()
                .filter(|bp| bp.log_message.is_none() && bp.id.is_some())
                .map(move |bp| {
                    Event::new(EventKind::Breakpoint(BreakpointEventBody {
                        reason: reason.clone(),
                        breakpoint: bp.to_dap_breakpoint(path, name),
                        ..Default::default()
                    }))
                })
        })
    }
}

pub(super) fn is_virtual(source: &Source) -> bool {
    source
        .source_reference
        .is_some_and(|reference| reference > 0)
}

/// Tracks setBreakpoints requests to match with responses
#[derive(Debug, Clone)]
struct PendingBreakpointRequest {
    client: ClientType,
    source_path: String,
    specs: Vec<SourceBreakpoint>,
}

/// Encapsulates all breakpoint-related state
#[derive(Debug, Default)]
pub(super) struct BreakpointState {
    pub breakpoints: HashMap<String, Vec<BreakpointInfo>>,
    pending_requests: HashMap<Seq, PendingBreakpointRequest>,
    /// Maps original request paths to resolved paths when the debug adapter
    /// returns a different source path in the response. Used as a fallback
    /// in `get_breakpoints` when the exact path lookup returns no results.
    path_aliases: HashMap<String, String>,
}

impl BreakpointState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Track a setBreakpoints request
    pub fn track_request(
        &mut self,
        seq: Seq,
        client: ClientType,
        source_path: String,
        specs: Vec<SourceBreakpoint>,
    ) {
        self.pending_requests.insert(
            seq,
            PendingBreakpointRequest {
                client,
                source_path,
                specs,
            },
        );
    }

    /// Complete the pending request a `setBreakpoints` response answers. Only a
    /// successful response replaces the source's breakpoints.
    pub fn complete_response(&mut self, response: &Response) -> Option<(String, BreakpointDiff)> {
        match &response.body {
            ResponseBody::SetBreakpoints(body) if response.success => {
                self.update_breakpoints_from_response(response.request_seq, &body.breakpoints)
            }
            _ => {
                self.pending_requests.remove(&response.request_seq);
                None
            }
        }
    }

    fn update_breakpoints_from_response(
        &mut self,
        request_seq: Seq,
        response_breakpoints: &[Breakpoint],
    ) -> Option<(String, BreakpointDiff)> {
        let request = self.pending_requests.remove(&request_seq)?;
        let breakpoints = breakpoints_with_fallback(response_breakpoints, &request.specs);
        let resolved = resolved_source_path(response_breakpoints);
        match request.client {
            ClientType::Main => {
                self.replace_source(&request.source_path, resolved, breakpoints);
                None
            }
            ClientType::Secondary => {
                let diff = self.replace_with_diff(&request.source_path, resolved, breakpoints);
                Some((
                    resolved.map(str::to_owned).unwrap_or(request.source_path),
                    diff,
                ))
            }
        }
    }

    pub(super) fn replace_with_diff(
        &mut self,
        requested: &str,
        resolved: Option<&str>,
        breakpoints: Vec<BreakpointInfo>,
    ) -> BreakpointDiff {
        let displaced = self.replace_source(requested, resolved, breakpoints);
        let installed = self
            .breakpoints
            .get(self.resolve_alias(requested))
            .map(Vec::as_slice)
            .unwrap_or_default();
        BreakpointDiff::between(&displaced, installed)
    }

    /// Replace all of a source's breakpoints, as a `setBreakpoints` response does,
    /// keyed by the adapter's resolved path (`resolved`, else a recorded alias).
    /// Return only entries actually displaced, never a target another alias kept.
    fn replace_source(
        &mut self,
        requested: &str,
        resolved: Option<&str>,
        breakpoints: Vec<BreakpointInfo>,
    ) -> Vec<BreakpointInfo> {
        let previous = self.path_aliases.remove(requested);
        let key = resolved
            .filter(|path| !path.is_empty())
            .or(previous.as_deref())
            .unwrap_or(requested)
            .to_owned();
        let mut displaced = previous
            .filter(|previous| *previous != key)
            .and_then(|previous| self.remove_unless_aliased(&previous))
            .unwrap_or_default();
        if key != requested {
            // Dropped even if another source aliases it: a surviving direct
            // entry would shadow this source's alias in `get_breakpoints`.
            if let Some(direct) = self.breakpoints.remove(requested) {
                displaced.extend(direct);
            }
            self.path_aliases.retain(|alias, target| {
                if target == requested {
                    if alias == &key {
                        return false;
                    }
                    *target = key.clone();
                }
                true
            });
        }
        let old = if breakpoints.is_empty() {
            if requested == key {
                self.path_aliases.retain(|_, target| target != &key);
                self.breakpoints.remove(&key)
            } else {
                let removed = self.remove_unless_aliased(&key);
                if !self.breakpoints.contains_key(&key) {
                    self.path_aliases.retain(|_, target| target != &key);
                }
                removed
            }
        } else {
            if key != requested {
                self.record_path_alias(requested, &key);
            }
            self.path_aliases.remove(&key);
            self.breakpoints.insert(key, breakpoints)
        };
        if let Some(mut old) = old {
            old.append(&mut displaced);
            return old;
        }
        displaced
    }

    fn remove_unless_aliased(&mut self, key: &str) -> Option<Vec<BreakpointInfo>> {
        if self.path_aliases.values().any(|target| target == key) {
            return None;
        }
        self.breakpoints.remove(key)
    }

    #[cfg(test)]
    /// Update breakpoints for a source file directly (for explicit source path)
    fn update_breakpoints(&mut self, source_path: &str, breakpoints: Vec<BreakpointInfo>) {
        self.breakpoints
            .insert(source_path.to_string(), breakpoints);
    }

    /// Get current breakpoints for a source file. Falls back to checking
    /// path aliases if no breakpoints are found under the exact path.
    pub fn get_breakpoints(&self, source_path: &str) -> Vec<BreakpointInfo> {
        if let Some(bps) = self.breakpoints.get(source_path) {
            return bps.clone();
        }
        if let Some(resolved) = self.path_aliases.get(source_path)
            && let Some(bps) = self.breakpoints.get(resolved.as_str())
        {
            return bps.clone();
        }
        Vec::new()
    }

    fn record_path_alias(&mut self, original_path: &str, resolved_path: &str) {
        self.path_aliases
            .insert(original_path.to_string(), resolved_path.to_string());
    }

    fn resolve_alias<'a>(&'a self, path: &'a str) -> &'a str {
        if self.breakpoints.contains_key(path) {
            path
        } else {
            self.path_aliases
                .get(path)
                .map(String::as_str)
                .unwrap_or(path)
        }
    }

    fn event_column(bp_id: BreakpointId, column: Option<i64>) -> Option<i64> {
        match column {
            Some(column) if column >= 0 => Some(column),
            Some(column) => {
                tracing::debug!(bp_id = ?bp_id, column, "Ignoring negative column in breakpoint event");
                None
            }
            None => None,
        }
    }

    fn event_line(bp_id: BreakpointId, line: Option<i64>) -> Option<i64> {
        match line {
            Some(line) if line >= 0 => Some(line),
            Some(line) => {
                tracing::debug!(bp_id = ?bp_id, line, "Ignoring negative line in breakpoint event");
                None
            }
            None => None,
        }
    }

    fn apply_changed_fields(existing: &mut BreakpointInfo, bp_id: BreakpointId, bp: &Breakpoint) {
        existing.verified = bp.verified;
        if let Some(source) = &bp.source {
            existing.adapter_source = Some(Arc::new(source.clone()));
        }
        if bp.message.is_some() || bp.verified {
            existing.message = bp.message.clone();
        }
        if let Some(line) = Self::event_line(bp_id, bp.line) {
            existing.line = line;
        }
        if let Some(column) = Self::event_column(bp_id, bp.column) {
            existing.column = Some(column);
        }
    }

    fn find_by_id(
        &mut self,
        bp_id: BreakpointId,
    ) -> Option<(&str, &mut Vec<BreakpointInfo>, usize)> {
        self.breakpoints.iter_mut().find_map(|(file_path, bps)| {
            let pos = bps.iter().position(|b| b.id == Some(bp_id))?;
            Some((file_path.as_str(), bps, pos))
        })
    }

    fn prune_empty_sources(&mut self) {
        self.breakpoints.retain(|_, bps| !bps.is_empty());
        self.path_aliases
            .retain(|_, resolved| self.breakpoints.contains_key(resolved));
    }

    /// Apply a breakpoint event from the debug adapter to update tracked state.
    /// The DAP spec says the `id` field identifies the target breakpoint, and
    /// other attributes provide new values.
    pub fn apply_breakpoint_event(&mut self, reason: &BreakpointEventReason, bp: &Breakpoint) {
        let Some(bp_id) = bp.id else {
            tracing::warn!("Ignoring breakpoint event with no id");
            return;
        };

        match reason {
            BreakpointEventReason::Changed => {
                let target_path = disk_path(bp).map(|p| self.resolve_alias(p).to_owned());
                let Some((file_path, breakpoints, pos)) = self.find_by_id(bp_id) else {
                    tracing::debug!(
                        bp_id = ?bp_id,
                        "Breakpoint changed event for unknown breakpoint id"
                    );
                    return;
                };
                Self::apply_changed_fields(&mut breakpoints[pos], bp_id, bp);

                if let Some(new_path) = target_path
                    && new_path != file_path
                {
                    let moved = breakpoints.remove(pos);
                    self.breakpoints.entry(new_path).or_default().push(moved);
                    self.prune_empty_sources();
                }
            }
            BreakpointEventReason::Removed => {
                if let Some((_, breakpoints, pos)) = self.find_by_id(bp_id) {
                    breakpoints.remove(pos);
                }
                self.prune_empty_sources();
            }
            BreakpointEventReason::New => {
                let Some(source_path) = disk_path(bp) else {
                    tracing::warn!(
                        bp_id = ?bp_id,
                        "Ignoring new breakpoint event with no disk path"
                    );
                    return;
                };
                let Some(line) = bp.line else {
                    tracing::warn!(
                        bp_id = ?bp_id,
                        "Ignoring new breakpoint event with no line"
                    );
                    return;
                };
                if line < 0 {
                    tracing::debug!(
                        bp_id = ?bp_id,
                        line = line,
                        "Ignoring new breakpoint event with negative line"
                    );
                    return;
                }
                if self.find_by_id(bp_id).is_some() {
                    tracing::debug!(
                        bp_id = ?bp_id,
                        "Ignoring new breakpoint event for already-tracked id"
                    );
                    return;
                }
                let target_path = self.resolve_alias(source_path).to_owned();
                let info = BreakpointInfo {
                    line,
                    verified: bp.verified,
                    id: Some(bp_id),
                    adapter_source: bp.source.clone().map(Arc::new),
                    column: Self::event_column(bp_id, bp.column),
                    message: bp.message.clone(),
                    condition: None,
                    log_message: None,
                    ..Default::default()
                };
                self.breakpoints.entry(target_path).or_default().push(info);
            }
            _ => {
                tracing::debug!(
                    reason = ?reason,
                    "Ignoring breakpoint event with unknown reason"
                );
            }
        }
    }
}

/// Build BreakpointInfo entries from DAP response breakpoints, falling back to
/// the positionally-matched request spec's line when the response omits `line`.
/// The DAP spec guarantees the response array is 1:1 with the request array.
pub(crate) fn breakpoints_with_fallback(
    response_breakpoints: &[Breakpoint],
    request_specs: &[SourceBreakpoint],
) -> Vec<BreakpointInfo> {
    response_breakpoints
        .iter()
        .enumerate()
        .filter_map(|(i, bp)| {
            let spec = request_specs.get(i);
            let line = bp
                .line
                .filter(|&line| line >= 0)
                .or_else(|| spec.map(|s| s.line).filter(|&line| line >= 0));
            let Some(line) = line else {
                tracing::warn!(
                    index = i,
                    "Breakpoint response missing valid line and no matching request spec"
                );
                return None;
            };
            let column = bp
                .column
                .filter(|&col| col >= 0)
                .or_else(|| spec.and_then(|s| s.column).filter(|&col| col >= 0));
            Some(BreakpointInfo {
                line,
                verified: bp.verified,
                id: bp.id,
                message: bp.message.clone(),
                column,
                condition: spec.and_then(|s| s.condition.clone()),
                hit_condition: spec.and_then(|s| s.hit_condition.clone()),
                log_message: spec.and_then(|s| s.log_message.clone()),
                mode: spec.and_then(|s| s.mode.clone()),
                requested: spec.cloned(),
                adapter_source: bp.source.clone().map(Arc::new),
                ..Default::default()
            })
        })
        .collect()
}

fn disk_path(bp: &Breakpoint) -> Option<&str> {
    bp.source
        .as_ref()
        .filter(|source| !is_virtual(source))
        .and_then(|source| source.path.as_deref())
        .filter(|path| !path.is_empty())
}

pub(crate) fn resolved_source_path(response_breakpoints: &[Breakpoint]) -> Option<&str> {
    response_breakpoints.iter().find_map(disk_path)
}

#[cfg(test)]
mod tests {
    use dapper_dap_protocol::data_types::BreakpointId;

    use super::*;

    #[test]
    fn test_from_breakpoint_info_to_source_breakpoint() {
        let info = BreakpointInfo {
            line: 42,
            verified: true,
            id: Some(BreakpointId(5)),
            column: Some(7),
            condition: Some("x > 0".into()),
            hit_condition: Some("3".into()),
            log_message: Some("hit".into()),
            mode: Some("hardware".into()),
            ..Default::default()
        };

        let sbp = SourceBreakpoint::from(&info);
        assert_eq!(
            sbp,
            SourceBreakpoint {
                line: 42,
                column: Some(7),
                condition: Some("x > 0".into()),
                hit_condition: Some("3".into()),
                log_message: Some("hit".into()),
                mode: Some("hardware".into()),
            }
        );
    }

    #[test]
    fn test_breakpoints_preserve_resolved_coordinates_and_request_metadata() {
        let spec = SourceBreakpoint {
            line: 42,
            column: Some(7),
            condition: Some("x > 0".into()),
            hit_condition: Some("3".into()),
            log_message: Some("hit".into()),
            mode: Some("hardware".into()),
        };
        let breakpoints = breakpoints_with_fallback(
            &[Breakpoint {
                verified: true,
                line: Some(43),
                column: Some(9),
                ..Default::default()
            }],
            std::slice::from_ref(&spec),
        );

        assert_eq!(breakpoints.len(), 1);
        let breakpoint = &breakpoints[0];
        assert_eq!(breakpoint.line, 43);
        assert_eq!(breakpoint.column, Some(9));
        assert_eq!(breakpoint.condition, spec.condition);
        assert_eq!(breakpoint.hit_condition, spec.hit_condition);
        assert_eq!(breakpoint.log_message, spec.log_message);
        assert_eq!(breakpoint.mode, spec.mode);
        assert_eq!(SourceBreakpoint::from(breakpoint), spec);

        let round_tripped: BreakpointInfo = serde_json::from_value(
            serde_json::to_value(breakpoint).expect("breakpoint metadata should serialize"),
        )
        .expect("breakpoint metadata should deserialize");
        assert_eq!(round_tripped.condition, breakpoint.condition);
        assert_eq!(round_tripped.hit_condition, breakpoint.hit_condition);
        assert_eq!(round_tripped.log_message, breakpoint.log_message);
        assert_eq!(round_tripped.mode, breakpoint.mode);
        assert_eq!(round_tripped.requested, None);
        assert_eq!(
            SourceBreakpoint::from(&round_tripped),
            SourceBreakpoint {
                line: 43,
                column: Some(9),
                condition: spec.condition,
                hit_condition: spec.hit_condition,
                log_message: spec.log_message,
                mode: spec.mode,
            }
        );
    }

    #[test]
    fn test_breakpoints_fall_back_to_requested_coordinates() {
        let spec = SourceBreakpoint {
            line: 42,
            column: Some(7),
            ..Default::default()
        };
        let breakpoints = breakpoints_with_fallback(
            &[Breakpoint {
                verified: true,
                ..Default::default()
            }],
            std::slice::from_ref(&spec),
        );

        assert_eq!(breakpoints.len(), 1);
        assert_eq!(breakpoints[0].line, 42);
        assert_eq!(breakpoints[0].column, Some(7));
        assert_eq!(breakpoints[0].requested, Some(spec));
    }

    #[test]
    fn test_breakpoints_keep_the_adapter_reason_for_an_unverified_breakpoint() {
        let breakpoints = breakpoints_with_fallback(
            &[Breakpoint {
                verified: false,
                message: Some("Breakpoint in file excluded by filters.".into()),
                ..Default::default()
            }],
            &[SourceBreakpoint {
                line: 42,
                ..Default::default()
            }],
        );

        assert_eq!(
            breakpoints[0].message.as_deref(),
            Some("Breakpoint in file excluded by filters.")
        );
        assert_eq!(
            serde_json::to_value(&breakpoints[0]).expect("breakpoint should serialize")["message"],
            "Breakpoint in file excluded by filters.",
            "the reason should reach JSON output"
        );
    }

    #[test]
    fn test_breakpoint_state_track_and_update() {
        let mut state = BreakpointState::new();
        state.track_request(
            Seq(1),
            ClientType::Secondary,
            "/test.rs".into(),
            vec![SourceBreakpoint {
                line: 10,
                ..Default::default()
            }],
        );

        let updated = state.update_breakpoints_from_response(
            Seq(1),
            &[Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(10),
                ..Default::default()
            }],
        );
        assert!(updated.is_some());

        let breakpoints = state.get_breakpoints("/test.rs");
        assert_eq!(breakpoints.len(), 1);
        assert_eq!(breakpoints[0].line, 10);
        assert!(breakpoints[0].verified);
        assert_eq!(breakpoints[0].id, Some(BreakpointId(1)));
    }

    #[test]
    fn test_breakpoint_state_unmatched_response() {
        let mut state = BreakpointState::new();

        let updated = state.update_breakpoints_from_response(Seq(999), &[]);
        assert!(updated.is_none());

        let breakpoints = state.get_breakpoints("/any.rs");
        assert!(breakpoints.is_empty());
    }

    #[test]
    fn test_failed_response_drops_its_pending_request() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/test.rs",
            vec![BreakpointInfo {
                line: 10,
                verified: true,
                ..Default::default()
            }],
        );
        state.track_request(Seq(1), ClientType::Main, "/test.rs".into(), vec![]);
        let response: Response = serde_json::from_value(serde_json::json!({
            "seq": 2,
            "request_seq": 1,
            "success": false,
            "command": "setBreakpoints",
            "message": "rejected",
            "body": {"error": {"id": 1, "format": "rejected"}},
        }))
        .unwrap();
        assert!(matches!(response.body, ResponseBody::Unknown(_)));

        state.complete_response(&response);

        assert!(state.pending_requests.is_empty());
        assert_eq!(
            state.get_breakpoints("/test.rs").len(),
            1,
            "a rejected request should leave the tracked breakpoints alone"
        );
    }

    #[test]
    fn test_to_dap_breakpoint() {
        let info = BreakpointInfo {
            line: 42,
            verified: true,
            id: Some(BreakpointId(5)),
            column: Some(7),
            condition: None,
            log_message: None,
            ..Default::default()
        };

        let bp = info.to_dap_breakpoint("/src/main.rs", "main.rs");
        assert_eq!(bp.line, Some(42));
        assert_eq!(bp.column, Some(7));
        assert!(bp.verified);
        assert_eq!(bp.id, Some(BreakpointId(5)));
        let source = bp.source.unwrap();
        assert_eq!(source.path, Some("/src/main.rs".into()));
        assert_eq!(source.name, Some("main.rs".into()));
    }

    #[test]
    fn disk_replacement_keeps_specs_when_a_breakpoint_resolves_to_a_virtual_source() {
        let mut state = BreakpointState::new();
        state.replace_source("/disk", None, vec![resolved_breakpoint(10)]);
        let specs = [30, 20].map(|line| SourceBreakpoint {
            line,
            condition: Some(format!("x == {line}")),
            ..Default::default()
        });
        state.track_request(
            Seq(1),
            ClientType::Secondary,
            "/disk".into(),
            specs.to_vec(),
        );
        let reply = [("/virtual", 42), ("/real", 0)].map(|(path, reference)| Breakpoint {
            source: Some(Source {
                path: Some(path.into()),
                source_reference: Some(reference),
                ..Default::default()
            }),
            ..Default::default()
        });
        let (path, diff) = state
            .update_breakpoints_from_response(Seq(1), &reply)
            .unwrap();
        assert_eq!(path, "/real");
        assert_eq!(diff.to_remove, [resolved_breakpoint(10)]);
        assert!(state.get_breakpoints("/virtual").is_empty());
        let disk = state.get_breakpoints("/disk");
        for (tracked, resolved) in disk.iter().zip(&reply) {
            assert_eq!(tracked.adapter_source.as_deref(), resolved.source.as_ref());
            assert!(
                serde_json::to_value(tracked)
                    .unwrap()
                    .get("adapterSource")
                    .is_none()
            );
        }
        assert_eq!(
            disk.iter().map(SourceBreakpoint::from).collect::<Vec<_>>(),
            specs
        );
    }

    #[test]
    fn virtual_source_metadata_does_not_override_a_breakpoint_id() {
        let mut state = BreakpointState::new();
        let mut bp = Breakpoint {
            id: Some(BreakpointId(1)),
            line: Some(10),
            source: Some(Source {
                path: Some("/test.rs".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        state.apply_breakpoint_event(&BreakpointEventReason::New, &bp);
        bp.source.as_mut().unwrap().source_reference = Some(42);
        bp.line = Some(20);
        bp.source.as_mut().unwrap().path = Some("/other.rs".into());
        state.apply_breakpoint_event(&BreakpointEventReason::Changed, &bp);
        let disk = state.get_breakpoints("/test.rs");
        assert_eq!(disk[0].line, 20);
        assert_eq!(disk[0].adapter_source.as_deref(), bp.source.as_ref());
        state.apply_breakpoint_event(&BreakpointEventReason::Removed, &bp);
        assert!(state.get_breakpoints("/test.rs").is_empty());
        bp.id = Some(BreakpointId(2));
        state.apply_breakpoint_event(&BreakpointEventReason::New, &bp);
        assert!(state.breakpoints.is_empty());
    }

    #[test]
    fn test_apply_breakpoint_event_changed() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/test.rs",
            vec![
                BreakpointInfo {
                    line: 10,
                    verified: false,
                    id: Some(BreakpointId(1)),
                    ..Default::default()
                },
                BreakpointInfo {
                    line: 20,
                    verified: true,
                    id: Some(BreakpointId(2)),
                    ..Default::default()
                },
            ],
        );

        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(12),
                column: Some(4),
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.rs");
        assert_eq!(bps.len(), 2);
        assert_eq!(bps[0].line, 12);
        assert_eq!(bps[0].column, Some(4));
        assert!(bps[0].verified);
        assert_eq!(bps[1].line, 20);
    }

    #[test]
    fn test_apply_breakpoint_event_changed_replaces_the_adapter_reason() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/test.py",
            vec![BreakpointInfo {
                line: 10,
                verified: false,
                id: Some(BreakpointId(1)),
                message: Some("Waiting for code to be loaded to verify breakpoint.".into()),
                ..Default::default()
            }],
        );

        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.py");
        assert!(bps[0].verified);
        assert_eq!(
            bps[0].message, None,
            "a verified breakpoint must not keep the old unverified reason"
        );
    }

    #[test]
    fn test_apply_breakpoint_event_changed_keeps_the_reason_when_still_unverified() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/test.py",
            vec![BreakpointInfo {
                line: 10,
                verified: false,
                id: Some(BreakpointId(1)),
                message: Some("Breakpoint in file excluded by filters.".into()),
                ..Default::default()
            }],
        );

        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: false,
                line: Some(11),
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.py");
        assert_eq!(bps[0].line, 11);
        assert_eq!(
            bps[0].message.as_deref(),
            Some("Breakpoint in file excluded by filters."),
            "an event that omits the reason should not erase it"
        );
    }

    #[test]
    fn test_apply_breakpoint_event_changed_preserves_omitted_or_negative_coordinates() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/test.rs",
            vec![BreakpointInfo {
                line: 10,
                column: Some(5),
                verified: false,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );

        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: None,
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 10);
        assert_eq!(bps[0].column, Some(5));
        assert!(bps[0].verified);

        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(-1),
                column: Some(-1),
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.rs");
        assert_eq!(bps[0].line, 10);
        assert_eq!(bps[0].column, Some(5));
    }

    #[test]
    fn test_apply_breakpoint_event_removed() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/test.rs",
            vec![
                BreakpointInfo {
                    line: 10,
                    verified: true,
                    id: Some(BreakpointId(1)),
                    ..Default::default()
                },
                BreakpointInfo {
                    line: 20,
                    verified: true,
                    id: Some(BreakpointId(2)),
                    ..Default::default()
                },
            ],
        );

        state.apply_breakpoint_event(
            &BreakpointEventReason::Removed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: false,
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 20);
        assert_eq!(bps[0].id, Some(BreakpointId(2)));
    }

    #[test]
    fn test_apply_breakpoint_event_new() {
        let mut state = BreakpointState::new();

        state.apply_breakpoint_event(
            &BreakpointEventReason::New,
            &Breakpoint {
                id: Some(BreakpointId(5)),
                verified: true,
                line: Some(42),
                column: Some(7),
                source: Some(Source {
                    path: Some("/test.rs".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 42);
        assert_eq!(bps[0].column, Some(7));
        assert!(bps[0].verified);
        assert_eq!(bps[0].id, Some(BreakpointId(5)));
    }

    #[test]
    fn test_apply_breakpoint_event_new_ignores_negative_column() {
        let mut state = BreakpointState::new();

        state.apply_breakpoint_event(
            &BreakpointEventReason::New,
            &Breakpoint {
                id: Some(BreakpointId(5)),
                verified: true,
                line: Some(42),
                column: Some(-1),
                source: Some(Source {
                    path: Some("/test.rs".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].column, None);
    }

    #[test]
    fn test_apply_breakpoint_event_no_id_ignored() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/test.rs",
            vec![BreakpointInfo {
                line: 10,
                verified: true,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );

        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: None,
                verified: false,
                line: Some(99),
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 10);
        assert!(bps[0].verified);
    }

    #[test]
    fn test_apply_breakpoint_event_changed_moves_source() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/old/path.rs",
            vec![BreakpointInfo {
                line: 10,
                verified: true,
                id: Some(BreakpointId(1)),
                condition: Some("x > 5".to_string()),
                ..Default::default()
            }],
        );

        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(12),
                column: Some(6),
                source: Some(Source {
                    path: Some("/new/path.rs".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        assert!(state.get_breakpoints("/old/path.rs").is_empty());
        assert!(!state.breakpoints.contains_key("/old/path.rs"));

        let bps = state.get_breakpoints("/new/path.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 12);
        assert_eq!(bps[0].column, Some(6));
        assert_eq!(bps[0].id, Some(BreakpointId(1)));
        assert_eq!(bps[0].condition, Some("x > 5".to_string()));
    }

    #[test]
    fn test_apply_breakpoint_event_changed_move_ignores_negative_coordinates() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/old/path.rs",
            vec![BreakpointInfo {
                line: 10,
                column: Some(5),
                verified: true,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );

        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(-1),
                column: Some(-1),
                source: Some(Source {
                    path: Some("/new/path.rs".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/new/path.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 10);
        assert_eq!(bps[0].column, Some(5));
    }

    #[test]
    fn test_apply_breakpoint_event_removed_cleans_up_empty_entry() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/test.rs",
            vec![BreakpointInfo {
                line: 10,
                verified: true,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );

        state.apply_breakpoint_event(
            &BreakpointEventReason::Removed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                ..Default::default()
            },
        );

        assert!(!state.breakpoints.contains_key("/test.rs"));
    }

    #[test]
    fn test_apply_breakpoint_event_new_duplicate_id_ignored() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/test.rs",
            vec![BreakpointInfo {
                line: 10,
                verified: true,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );

        state.apply_breakpoint_event(
            &BreakpointEventReason::New,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(99),
                source: Some(Source {
                    path: Some("/other.rs".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 10);
        assert!(state.get_breakpoints("/other.rs").is_empty());
    }

    #[test]
    fn test_update_breakpoints_from_response_with_resolved_source() {
        let mut state = BreakpointState::new();
        state.track_request(
            Seq(1),
            ClientType::Secondary,
            "/requested/path.rs".into(),
            vec![SourceBreakpoint {
                line: 10,
                ..Default::default()
            }],
        );

        let updated = state.update_breakpoints_from_response(
            Seq(1),
            &[Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(10),
                source: Some(Source {
                    path: Some("/resolved/path.rs".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }],
        );
        assert!(updated.is_some());

        let bps_by_resolved = state.get_breakpoints("/resolved/path.rs");
        assert_eq!(bps_by_resolved.len(), 1);
        assert_eq!(bps_by_resolved[0].line, 10);

        let bps_by_original = state.get_breakpoints("/requested/path.rs");
        assert_eq!(
            bps_by_original.len(),
            1,
            "alias fallback should find breakpoints via original path"
        );
        assert_eq!(bps_by_original[0].line, 10);
    }

    #[test]
    fn test_clearing_a_resolved_source_leaves_no_breakpoints() {
        let mut state = BreakpointState::new();
        state.track_request(
            Seq(1),
            ClientType::Secondary,
            "/requested/path.rs".into(),
            vec![SourceBreakpoint {
                line: 10,
                ..Default::default()
            }],
        );
        state.update_breakpoints_from_response(
            Seq(1),
            &[Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(10),
                source: Some(Source {
                    path: Some("/resolved/path.rs".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }],
        );

        state.track_request(
            Seq(2),
            ClientType::Secondary,
            "/requested/path.rs".into(),
            vec![],
        );
        state.update_breakpoints_from_response(Seq(2), &[]);

        assert!(
            state.breakpoints.is_empty(),
            "the clear should remove the resolved path's breakpoints: {:?}",
            state.breakpoints
        );
        assert!(state.path_aliases.is_empty());
    }

    #[test]
    fn test_replace_source_moves_a_direct_entry_to_the_resolved_path() {
        let breakpoint = |line| BreakpointInfo {
            line,
            verified: true,
            ..Default::default()
        };
        let mut state = BreakpointState::new();
        state.replace_source("/requested/path.rs", None, vec![breakpoint(10)]);

        state.replace_source(
            "/requested/path.rs",
            Some("/resolved/path.rs"),
            vec![breakpoint(10), breakpoint(20)],
        );

        assert_eq!(
            state.breakpoints.keys().collect::<Vec<_>>(),
            ["/resolved/path.rs"]
        );
        assert_eq!(state.get_breakpoints("/requested/path.rs").len(), 2);
    }

    fn resolved_breakpoint(line: i64) -> BreakpointInfo {
        BreakpointInfo {
            line,
            verified: true,
            ..Default::default()
        }
    }

    #[test]
    fn test_replace_source_drops_the_old_entry_when_resolution_changes() {
        let mut state = BreakpointState::new();
        state.replace_source(
            "/requested.rs",
            Some("/first.rs"),
            vec![resolved_breakpoint(10)],
        );
        state.replace_source(
            "/requested.rs",
            Some("/second.rs"),
            vec![resolved_breakpoint(20)],
        );

        assert_eq!(state.breakpoints.keys().collect::<Vec<_>>(), ["/second.rs"]);
        assert_eq!(state.get_breakpoints("/requested.rs")[0].line, 20);
    }

    #[test]
    fn test_replace_source_drops_the_alias_when_resolution_returns_to_the_requested_path() {
        let mut state = BreakpointState::new();
        state.replace_source(
            "/requested.rs",
            Some("/resolved.rs"),
            vec![resolved_breakpoint(10)],
        );
        state.replace_source(
            "/requested.rs",
            Some("/requested.rs"),
            vec![resolved_breakpoint(20)],
        );

        assert_eq!(
            state.breakpoints.keys().collect::<Vec<_>>(),
            ["/requested.rs"]
        );
        assert!(state.path_aliases.is_empty());
    }

    #[test]
    fn test_replace_source_keeps_a_target_another_source_still_aliases() {
        let mut state = BreakpointState::new();
        state.replace_source("/a.rs", Some("/shared.rs"), vec![resolved_breakpoint(10)]);
        state.replace_source("/b.rs", Some("/shared.rs"), vec![resolved_breakpoint(10)]);
        let diff = state.replace_with_diff(
            "/a.rs",
            Some("/elsewhere.rs"),
            vec![resolved_breakpoint(20)],
        );
        assert!(diff.to_remove.is_empty());
        assert_eq!(diff.to_add, [resolved_breakpoint(20)]);
        assert_eq!(state.get_breakpoints("/b.rs")[0].line, 10);
        assert_eq!(state.get_breakpoints("/a.rs")[0].line, 20);
    }

    #[test]
    fn test_clearing_a_source_keeps_a_target_another_source_still_aliases() {
        let mut state = BreakpointState::new();
        state.replace_source("/a.rs", Some("/shared.rs"), vec![resolved_breakpoint(10)]);
        state.replace_source("/b.rs", Some("/shared.rs"), vec![resolved_breakpoint(10)]);
        let diff = state.replace_with_diff("/a.rs", None, vec![]);
        assert!(diff.to_remove.is_empty());
        assert!(diff.to_add.is_empty());

        assert_eq!(
            state.get_breakpoints("/b.rs")[0].line,
            10,
            "/b.rs still resolves to /shared.rs"
        );
        assert!(
            state.get_breakpoints("/a.rs").is_empty(),
            "/a.rs was cleared"
        );
        let last = state.replace_with_diff("/b.rs", None, vec![]);
        assert_eq!(last.to_remove, [resolved_breakpoint(10)]);
    }

    #[test]
    fn retargeting_an_alias_diffs_both_displaced_sets() {
        let mut state = BreakpointState::new();
        state.replace_source("/a", Some("/first"), vec![resolved_breakpoint(10)]);
        state.replace_source("/second", None, vec![resolved_breakpoint(20)]);
        let diff = state.replace_with_diff("/a", Some("/second"), vec![resolved_breakpoint(20)]);
        assert_eq!(diff.to_remove, [resolved_breakpoint(10)]);
        assert!(diff.to_add.is_empty());
    }

    #[test]
    fn test_empty_source_path_is_not_a_resolution() {
        let with_path = |path: &str| Breakpoint {
            source: Some(Source {
                path: Some(path.to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            resolved_source_path(&[with_path("")]),
            None,
            "an empty path resolves nothing"
        );
        assert_eq!(
            resolved_source_path(&[with_path(""), with_path("/real.rs")]),
            Some("/real.rs"),
            "an empty path must not hide a later breakpoint's path"
        );

        let mut state = BreakpointState::new();
        state.replace_source("/requested.rs", Some(""), vec![resolved_breakpoint(10)]);
        assert_eq!(
            state.breakpoints.keys().collect::<Vec<_>>(),
            ["/requested.rs"],
            "an empty resolution keys the source by its requested path"
        );
    }

    #[test]
    fn test_path_alias_direct() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/resolved/path.rs",
            vec![BreakpointInfo {
                line: 10,
                verified: true,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );
        state.record_path_alias("/original/path.rs", "/resolved/path.rs");

        let bps = state.get_breakpoints("/original/path.rs");
        assert_eq!(bps.len(), 1, "alias should resolve to breakpoints");
        assert_eq!(bps[0].line, 10);

        let bps_direct = state.get_breakpoints("/resolved/path.rs");
        assert_eq!(bps_direct.len(), 1, "direct lookup should still work");
    }

    #[test]
    fn test_apply_breakpoint_event_changed_ignores_negative_line() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/test.rs",
            vec![BreakpointInfo {
                line: 15,
                verified: false,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );

        // Simulate HHVM sending a negative line in a changed event
        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(-98),
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(
            bps[0].line, 15,
            "original line should be preserved when event has negative line"
        );
        assert!(bps[0].verified, "verified should still be updated");
    }

    #[test]
    fn test_apply_breakpoint_event_changed_accepts_zero_line() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/test.rs",
            vec![BreakpointInfo {
                line: 10,
                verified: false,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );

        // Line 0 is valid when linesStartAt1 is false (0-based indexing)
        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(0),
                ..Default::default()
            },
        );

        let bps = state.get_breakpoints("/test.rs");
        assert_eq!(bps[0].line, 0, "line 0 is valid for 0-based line numbering");
    }

    #[test]
    fn test_apply_breakpoint_event_changed_move_ignores_negative_line() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/old.rs",
            vec![BreakpointInfo {
                line: 15,
                verified: true,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );

        // Changed event that moves to a new file but has a negative line
        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(-98),
                source: Some(Source {
                    path: Some("/new.rs".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        // Breakpoint should move to new file but keep original line
        assert!(state.get_breakpoints("/old.rs").is_empty());
        let bps = state.get_breakpoints("/new.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(
            bps[0].line, 15,
            "original line should be preserved when move event has negative line"
        );
    }

    #[test]
    fn test_apply_breakpoint_event_new_ignores_negative_line() {
        let mut state = BreakpointState::new();

        state.apply_breakpoint_event(
            &BreakpointEventReason::New,
            &Breakpoint {
                id: Some(BreakpointId(5)),
                verified: true,
                line: Some(-98),
                source: Some(Source {
                    path: Some("/test.rs".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );

        assert!(
            state.get_breakpoints("/test.rs").is_empty(),
            "new breakpoint with negative line should be rejected"
        );
    }

    #[test]
    fn test_path_alias_not_used_when_direct_match_exists() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/path_a.rs",
            vec![BreakpointInfo {
                line: 10,
                verified: true,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );
        state.update_breakpoints(
            "/path_b.rs",
            vec![BreakpointInfo {
                line: 20,
                verified: true,
                id: Some(BreakpointId(2)),
                ..Default::default()
            }],
        );
        state.record_path_alias("/path_a.rs", "/path_b.rs");

        let bps = state.get_breakpoints("/path_a.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(
            bps[0].line, 10,
            "direct match should take priority over alias"
        );
    }

    #[test]
    fn test_clearing_canonical_source_removes_entry_and_prunes_aliases() {
        let mut state = BreakpointState::new();
        state.replace_source(
            "/symlink.rs",
            Some("/real.rs"),
            vec![resolved_breakpoint(10)],
        );
        state.replace_source("/real.rs", None, vec![]);

        assert!(state.breakpoints.is_empty());
        assert!(state.path_aliases.is_empty());
        assert!(state.get_breakpoints("/real.rs").is_empty());
        assert!(state.get_breakpoints("/symlink.rs").is_empty());
    }

    #[test]
    fn test_replace_source_retargets_existing_aliases_on_move() {
        let mut state = BreakpointState::new();
        state.replace_source("/alias.rs", Some("/mid.rs"), vec![resolved_breakpoint(10)]);
        state.replace_source("/mid.rs", Some("/final.rs"), vec![resolved_breakpoint(20)]);

        assert_eq!(state.breakpoints.keys().collect::<Vec<_>>(), ["/final.rs"]);
        assert_eq!(
            state.path_aliases.get("/alias.rs").map(String::as_str),
            Some("/final.rs")
        );
        assert_eq!(
            state.path_aliases.get("/mid.rs").map(String::as_str),
            Some("/final.rs")
        );
        assert_eq!(state.get_breakpoints("/alias.rs")[0].line, 20);
        assert_eq!(state.get_breakpoints("/mid.rs")[0].line, 20);
        assert_eq!(state.get_breakpoints("/final.rs")[0].line, 20);

        state.replace_source(
            "/final.rs",
            Some("/alias.rs"),
            vec![resolved_breakpoint(30)],
        );
        assert_eq!(state.breakpoints.keys().collect::<Vec<_>>(), ["/alias.rs"]);
        assert!(!state.path_aliases.contains_key("/alias.rs"));
        assert_eq!(
            state.path_aliases.get("/mid.rs").map(String::as_str),
            Some("/alias.rs")
        );
        assert_eq!(
            state.path_aliases.get("/final.rs").map(String::as_str),
            Some("/alias.rs")
        );
        assert_eq!(state.get_breakpoints("/mid.rs")[0].line, 30);
    }

    #[test]
    fn test_apply_breakpoint_event_rejects_empty_path() {
        let mut state = BreakpointState::new();
        state.apply_breakpoint_event(
            &BreakpointEventReason::New,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(10),
                source: Some(Source {
                    path: Some(String::new()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(state.breakpoints.is_empty());

        state.update_breakpoints(
            "/real.rs",
            vec![BreakpointInfo {
                line: 10,
                verified: false,
                id: Some(BreakpointId(2)),
                ..Default::default()
            }],
        );
        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(2)),
                verified: true,
                line: Some(12),
                source: Some(Source {
                    path: Some(String::new()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert!(!state.breakpoints.contains_key(""));
        let bps = state.get_breakpoints("/real.rs");
        assert_eq!(bps.len(), 1);
        assert_eq!(bps[0].line, 12);
        assert!(bps[0].verified);
    }

    #[test]
    fn test_apply_breakpoint_event_resolves_path_through_aliases() {
        let mut state = BreakpointState::new();
        state.replace_source(
            "/symlink.rs",
            Some("/real.rs"),
            vec![BreakpointInfo {
                line: 10,
                verified: true,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );

        state.apply_breakpoint_event(
            &BreakpointEventReason::New,
            &Breakpoint {
                id: Some(BreakpointId(2)),
                verified: true,
                line: Some(20),
                source: Some(Source {
                    path: Some("/symlink.rs".to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert_eq!(state.breakpoints.keys().collect::<Vec<_>>(), ["/real.rs"]);
        assert_eq!(state.get_breakpoints("/real.rs").len(), 2);
        assert_eq!(state.get_breakpoints("/symlink.rs").len(), 2);

        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(15),
                source: Some(Source {
                    path: Some("/symlink.rs".to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert_eq!(state.breakpoints.keys().collect::<Vec<_>>(), ["/real.rs"]);
        assert_eq!(state.get_breakpoints("/real.rs")[0].line, 15);
    }

    #[test]
    fn test_apply_breakpoint_event_prefers_direct_entry_over_alias() {
        let mut state = BreakpointState::new();
        state.update_breakpoints(
            "/q",
            vec![BreakpointInfo {
                line: 10,
                verified: true,
                id: Some(BreakpointId(1)),
                ..Default::default()
            }],
        );
        state.update_breakpoints(
            "/p",
            vec![BreakpointInfo {
                line: 20,
                verified: true,
                id: Some(BreakpointId(2)),
                ..Default::default()
            }],
        );
        state.record_path_alias("/p", "/q");
        state.record_path_alias("/x", "/p");

        // `/p` has both a direct entry and an alias to `/q`; direct entry wins.
        state.apply_breakpoint_event(
            &BreakpointEventReason::New,
            &Breakpoint {
                id: Some(BreakpointId(3)),
                verified: true,
                line: Some(30),
                source: Some(Source {
                    path: Some("/p".to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert_eq!(state.get_breakpoints("/p").len(), 2);
        assert_eq!(state.get_breakpoints("/x").len(), 2);
        assert_eq!(state.get_breakpoints("/q").len(), 1);

        // A Changed event for id 2 reporting `/p` must keep it in `/p`.
        state.apply_breakpoint_event(
            &BreakpointEventReason::Changed,
            &Breakpoint {
                id: Some(BreakpointId(2)),
                verified: true,
                line: Some(25),
                source: Some(Source {
                    path: Some("/p".to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        assert_eq!(state.get_breakpoints("/p").len(), 2);
        assert_eq!(state.get_breakpoints("/p")[0].line, 25);
        assert_eq!(state.get_breakpoints("/q").len(), 1);
    }

    #[test]
    fn test_breakpoints_with_fallback_guards_negative_coordinates() {
        let specs = [
            SourceBreakpoint {
                line: 10,
                column: Some(4),
                ..Default::default()
            },
            SourceBreakpoint {
                line: -5,
                column: Some(-2),
                ..Default::default()
            },
            SourceBreakpoint {
                line: 0,
                column: Some(0),
                ..Default::default()
            },
        ];
        let response_bps = [
            Breakpoint {
                id: Some(BreakpointId(1)),
                verified: true,
                line: Some(-1),
                column: Some(-3),
                ..Default::default()
            },
            Breakpoint {
                id: Some(BreakpointId(2)),
                verified: true,
                line: Some(-1),
                column: Some(-1),
                ..Default::default()
            },
            Breakpoint {
                id: Some(BreakpointId(3)),
                verified: true,
                line: Some(0),
                column: Some(0),
                ..Default::default()
            },
        ];

        let resolved = breakpoints_with_fallback(&response_bps, &specs);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].id, Some(BreakpointId(1)));
        assert_eq!(resolved[0].line, 10);
        assert_eq!(resolved[0].column, Some(4));
        assert_eq!(resolved[1].id, Some(BreakpointId(3)));
        assert_eq!(resolved[1].line, 0);
        assert_eq!(resolved[1].column, Some(0));
    }

    #[test]
    fn test_replace_source_drops_shadowed_alias_on_canonical_target() {
        let make_state = || {
            let mut state = BreakpointState::new();
            state.replace_source(
                "/p",
                Some("/q"),
                vec![BreakpointInfo {
                    line: 10,
                    verified: true,
                    id: Some(BreakpointId(1)),
                    ..Default::default()
                }],
            );
            state.replace_source(
                "/x",
                Some("/p"),
                vec![BreakpointInfo {
                    line: 20,
                    verified: true,
                    id: Some(BreakpointId(2)),
                    ..Default::default()
                }],
            );
            state
        };

        let mut clear_state = make_state();
        assert!(!clear_state.path_aliases.contains_key("/p"));
        clear_state.replace_source("/p", None, vec![]);
        assert!(clear_state.get_breakpoints("/p").is_empty());
        assert!(clear_state.get_breakpoints("/x").is_empty());
        assert_eq!(clear_state.get_breakpoints("/q").len(), 1);
        assert_eq!(clear_state.get_breakpoints("/q")[0].line, 10);

        let mut update_state = make_state();
        update_state.replace_source("/p", None, vec![resolved_breakpoint(99)]);
        assert_eq!(update_state.get_breakpoints("/p")[0].line, 99);
        assert_eq!(update_state.get_breakpoints("/x")[0].line, 99);
        assert_eq!(update_state.get_breakpoints("/q")[0].line, 10);

        let mut event_state = make_state();
        event_state.apply_breakpoint_event(
            &BreakpointEventReason::Removed,
            &Breakpoint {
                id: Some(BreakpointId(2)),
                ..Default::default()
            },
        );
        assert!(event_state.get_breakpoints("/p").is_empty());
        assert!(event_state.get_breakpoints("/x").is_empty());
        assert_eq!(event_state.get_breakpoints("/q")[0].line, 10);

        let mut dangling_state = BreakpointState::new();
        dangling_state.replace_source("/a", Some("/b"), vec![resolved_breakpoint(10)]);
        dangling_state.replace_source("/b", Some("/c"), vec![]);
        assert!(dangling_state.breakpoints.is_empty());
        assert!(dangling_state.path_aliases.is_empty());
    }
}
