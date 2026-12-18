// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use std::fmt::Debug;
use std::fmt::Write as _;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use clap::ValueEnum;
use dapper_access::Policy;
use dapper_access::Preset;
use dapper_config::OutputFormat;
use dapper_control_api::ControlPlaneServer;
use dapper_dap_protocol::data_types::FrameId;
use dapper_dap_protocol::data_types::StackFrame;
use dapper_dap_protocol::data_types::Thread;
use dapper_dap_protocol::data_types::ThreadId;
use dapper_dap_protocol::data_types::VariablesReference;
use dapper_dap_protocol::enums::EvaluateContext;
use dapper_dap_protocol::protocol::DapRequestRejected;
use dapper_dap_protocol::responses::ReadMemoryResponseBody;
use dapper_session::CapabilitiesResult;
use dapper_session::NavigateResult;
use dapper_session::NavigationResult;
use dapper_session::NavigationType;
use dapper_session::RawDapResult;
use dapper_session::ScopesResult;
use dapper_session::SetBreakpointsResult;
use dapper_session::SetExceptionBreakpointsResult;
use dapper_session::SetVariableResult;
use dapper_session::StackTraceResult;
use dapper_session::StatusResult;
use dapper_session::ThreadsResult;
use dapper_session::VariablesResult;
use dapper_session::WaitedEvent;
use enumset::EnumSet;
use serde_json::Value;
use serde_json::from_value;
use serde_json::json;
use serde_json::to_value;
use tokio::sync::watch;
use tracing::field::Field;
use tracing::span::Attributes;
use tracing::span::Id;
use tracing::span::Record;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

use super::format::parse_address;
use super::params::BreakpointSpec;
use super::params::MAX_READ_BYTES;
use super::params::MAX_STACK_DEPTH;
use super::params::MAX_THREADS_HARD_CAP;
use super::params::MAX_WRITE_BYTES;
use super::*;
use crate::toolsets::BuiltinToolset;
use crate::toolsets::DebugTool;

#[test]
fn breakpoint_spec_from_object() {
    let spec: BreakpointSpec = from_value(json!({"line": 71})).unwrap();
    assert_eq!(spec.line, 71);
    assert_eq!(spec.condition, None);
    assert_eq!(spec.log_message, None);
}

#[test]
fn breakpoint_spec_from_object_with_options() {
    let spec: BreakpointSpec = from_value(json!({
        "line": 10,
        "condition": "x > 5",
        "logMessage": "val is {x}"
    }))
    .unwrap();
    assert_eq!(spec.line, 10);
    assert_eq!(spec.condition, Some("x > 5".to_string()));
    assert_eq!(spec.log_message, Some("val is {x}".to_string()));
}

#[test]
fn breakpoint_spec_from_stringified_json() {
    let spec: BreakpointSpec = from_value(json!("{\"line\": 71}")).unwrap();
    assert_eq!(spec.line, 71);
    assert_eq!(spec.condition, None);
}

#[test]
fn breakpoint_spec_from_stringified_json_with_condition() {
    let spec: BreakpointSpec =
        from_value(json!("{\"line\": 10, \"condition\": \"x > 5\"}")).unwrap();
    assert_eq!(spec.line, 10);
    assert_eq!(spec.condition, Some("x > 5".to_string()));
}

#[test]
fn breakpoint_spec_from_integer() {
    let spec: BreakpointSpec = from_value(json!(42)).unwrap();
    assert_eq!(spec.line, 42);
    assert_eq!(spec.condition, None);
}

#[test]
fn breakpoint_spec_from_string_integer() {
    let spec: BreakpointSpec = from_value(json!("71")).unwrap();
    assert_eq!(spec.line, 71);
    assert_eq!(spec.condition, None);
}

#[test]
fn breakpoint_spec_vec_mixed_formats() {
    let specs: Vec<BreakpointSpec> = from_value(json!([
        {"line": 10},
        "{\"line\": 20}",
        30,
        "40"
    ]))
    .unwrap();
    assert_eq!(specs.len(), 4);
    assert_eq!(specs[0].line, 10);
    assert_eq!(specs[1].line, 20);
    assert_eq!(specs[2].line, 30);
    assert_eq!(specs[3].line, 40);
}

#[test]
fn breakpoint_spec_rejects_invalid_string() {
    let result: Result<BreakpointSpec, _> = from_value(json!("not_a_number"));
    assert!(result.is_err());
}

#[test]
fn breakpoint_spec_schema_shape() {
    let schema =
        schemars::generate::SchemaGenerator::default().into_root_schema_for::<BreakpointSpec>();
    let json = to_value(&schema).unwrap();
    let props = json["properties"].as_object().unwrap();
    assert!(props.contains_key("line"));
    assert!(props.contains_key("condition"));
    assert!(props.contains_key("logMessage"));
    let required = json["required"].as_array().unwrap();
    assert!(required.contains(&json!("line")));
    assert!(!required.contains(&json!("condition")));
    assert!(!required.contains(&json!("logMessage")));
}

/// A unique empty directory, so tests can never see — let alone mutate —
/// real sessions on the developer's machine. The timestamp keeps a store a
/// test wrote to from being inherited by a later run that recycles this pid.
fn isolated_store_dir() -> PathBuf {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let started_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "dapper-mcp-test-sessions-{}-{}-{}",
        std::process::id(),
        started_at,
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn isolated_store() -> SessionStore {
    SessionStore::at(isolated_store_dir())
}

/// A handler environment that cannot touch the developer's real sessions
/// or configuration.
fn isolated_env() -> McpServerEnv {
    McpServerEnv {
        startup_session_id: None,
        control_port: None,
        scope_id: None,
        sessions: isolated_store(),
        config: DapperConfig::default(),
    }
}

fn full_toolset_handler() -> McpHandler {
    full_toolset_handler_with(isolated_env())
}

fn full_toolset_handler_with(env: McpServerEnv) -> McpHandler {
    McpHandler::new(env, BuiltinToolset::Full.into())
}

// -- render_result: plaintext vs json --

fn text_of(result: &CallToolResult) -> &str {
    match result.content.as_slice() {
        [Content::Text(text)] => &text.text,
        content => panic!("expected exactly one text content block, got {content:?}"),
    }
}

fn config_with_format(output_format: OutputFormat) -> DapperConfig {
    DapperConfig {
        output_format,
        ..DapperConfig::default()
    }
}

#[test]
fn render_result_emits_json_when_configured() {
    let result = ControlPlaneResult {
        result: ThreadsResult::default(),
        context: None,
    };
    let rendered = render_result(&result, &config_with_format(OutputFormat::Json));
    assert_eq!(
        rendered.is_error,
        Some(false),
        "rendering a successful result must not produce a tool error"
    );
    let parsed: Value = serde_json::from_str(text_of(&rendered))
        .expect("the json output format must produce parseable JSON");
    assert_eq!(parsed, json!({"result": {"threads": []}}));
}

#[test]
fn render_result_emits_plaintext_when_configured() {
    let result = ControlPlaneResult {
        result: ThreadsResult::default(),
        context: None,
    };
    let rendered = render_result(&result, &config_with_format(OutputFormat::Plaintext));
    assert_eq!(
        rendered.is_error,
        Some(false),
        "rendering a successful result must not produce a tool error"
    );
    assert_eq!(
        text_of(&rendered),
        ThreadsResult::default().to_string(),
        "plaintext must stay the bare Display rendering"
    );
}

#[test]
fn render_result_reports_serialization_failure_as_tool_error() {
    struct Unserializable;

    impl std::fmt::Display for Unserializable {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "unserializable")
        }
    }

    impl serde::Serialize for Unserializable {
        fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("boom"))
        }
    }

    let result = ControlPlaneResult {
        result: Unserializable,
        context: None,
    };
    let rendered = render_result(&result, &config_with_format(OutputFormat::Json));
    assert_eq!(
        rendered.is_error,
        Some(true),
        "a render failure must surface as a tool error rather than an empty success"
    );
    assert!(
        text_of(&rendered).contains("Error rendering response"),
        "got {}",
        text_of(&rendered)
    );
}

/// The cache-first fast path in `get_client` must return the cached client
/// without a sessions-directory scan when the requested session matches the
/// cached one *and the cached session is still alive* — both for an implicit
/// session (via `last_session_id`) and an explicit matching `session_id`. A
/// dead cached session must fall through to the slow path instead of serving
/// a stale client, so that fallback to another active session still works.
#[test]
fn get_client_fast_path_respects_cached_session_liveness() {
    let handler = full_toolset_handler(); // control_port = None
    let sid = SessionId::from("fast-path-session");
    let client = Arc::new(DapperControlPlaneClient::discover(isolated_store(), None));

    // A live cached session: hold a listener so the port probe reports the
    // port as occupied, and use the current pid (via generate) so the
    // process looks alive -> is_active() == true.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = Port::try_new(listener.local_addr().unwrap().port()).unwrap();
    let live = SessionInfo::generate(sid.clone(), Some(port), None, None, None);
    assert!(
        live.is_active(),
        "precondition: seeded session must look active"
    );
    *handler.cached_client.write().unwrap() = Some(CachedClient {
        client: Arc::clone(&client),
        session: live,
    });
    *handler.last_session_id.lock().unwrap() = Some(sid.clone());

    // Implicit (via last_session_id) and explicit matching id both hit cache
    // and return the exact cached client without touching the filesystem.
    let got = handler
        .get_client(None)
        .expect("implicit live session should hit the cache");
    assert!(
        Arc::ptr_eq(&got, &client),
        "implicit session should return the cached client"
    );
    let got = handler
        .get_client(Some(&sid))
        .expect("explicit live session should hit the cache");
    assert!(
        Arc::ptr_eq(&got, &client),
        "explicit session should return the cached client"
    );

    // A dead cached session (no reachable port -> not active): the fast path
    // must fall through. With an explicit id that resolves to no active
    // session, the slow path errors rather than serving the stale client.
    let dead = SessionInfo::generate(sid.clone(), None, None, None, None);
    assert!(
        !dead.is_active(),
        "precondition: seeded session must look dead"
    );
    *handler.cached_client.write().unwrap() = Some(CachedClient {
        client: Arc::clone(&client),
        session: dead,
    });
    assert!(
        handler.get_client(Some(&sid)).is_err(),
        "dead cached session must not be served from cache"
    );

    drop(listener);
}

/// The session stays active only while the returned listener is held.
fn live_session(id: &str) -> (TcpListener, SessionInfo) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = Port::try_new(listener.local_addr().unwrap().port()).unwrap();
    let session = SessionInfo::generate(id.into(), Some(port), None, None, None);
    (listener, session)
}

#[test]
fn an_explicit_cache_hit_becomes_the_next_implicit_target() {
    let (_listener_a, a) = live_session("a");
    let (_listener_b, b) = live_session("b");
    let handler = full_toolset_handler();
    handler.sessions.save(&a).unwrap();
    handler.sessions.save(&b).unwrap();

    let a_client = handler.get_client(Some(&a.session_id)).unwrap();
    let selected = handler.resolve_session(Some(&b.session_id)).unwrap();
    assert_eq!(selected.session_id, b.session_id);
    let explicit = handler.get_client(Some(&a.session_id)).unwrap();
    let implicit = handler.get_client(None).unwrap();
    handler.sessions.delete(&a).unwrap();
    handler.sessions.delete(&b).unwrap();

    assert!(Arc::ptr_eq(&a_client, &explicit));
    assert!(
        Arc::ptr_eq(&explicit, &implicit),
        "the last explicit target was A"
    );
}

#[test]
fn an_explicit_session_id_overrides_the_control_port() {
    let (_listener_a, a) = live_session("a");
    let (_listener_b, b) = live_session("b");
    let env = McpServerEnv {
        control_port: a.control_plane_port,
        ..isolated_env()
    };
    let store = env.sessions.clone();
    store.save(&a).expect("seed session a");
    store.save(&b).expect("seed session b");
    let handler = full_toolset_handler_with(env);

    let explicit = handler.resolve_session(Some(&b.session_id));
    let implicit = handler.resolve_session(None);
    store.delete(&a).expect("clean up session a");
    store.delete(&b).expect("clean up session b");

    assert_eq!(
        explicit.expect("session b is live").session_id,
        b.session_id,
        "an explicit session_id must win over --control-port"
    );
    assert_eq!(
        implicit.expect("session a is live").session_id,
        a.session_id,
        "a call without a session_id must target the --control-port session"
    );
}

#[test]
fn control_port_lookup_ignores_the_scope() {
    let (_listener, session) = live_session("fdb-session");
    let session = SessionInfo {
        scope_id: Some(ScopeId::new("fdb-1")),
        ..session
    };
    let env = McpServerEnv {
        control_port: session.control_plane_port,
        scope_id: Some(ScopeId::new("other")),
        ..isolated_env()
    };
    let store = env.sessions.clone();
    store.save(&session).expect("seed the session");
    let handler = full_toolset_handler_with(env);

    let resolved = handler.resolve_session(None);
    store.delete(&session).expect("clean up the session");

    assert_eq!(
        resolved
            .expect("--control-port must find its session whatever --scope-id says")
            .session_id,
        session.session_id
    );
}

#[test]
fn startup_session_id_fails_instead_of_retargeting_a_reused_port() {
    let original_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = original_listener.local_addr().unwrap();
    let port = Port::try_new(address.port()).unwrap();
    let expected_scope = ScopeId::new("expected-scope");
    let mut original = SessionInfo::generate(
        "original-session".into(),
        Some(port),
        Some(expected_scope.clone()),
        None,
        None,
    );
    let env = McpServerEnv {
        startup_session_id: Some(original.session_id.clone()),
        scope_id: Some(expected_scope),
        ..isolated_env()
    };
    let store = env.sessions.clone();
    store.save(&original).expect("seed the original session");
    let handler = full_toolset_handler_with(env);

    handler
        .get_client(None)
        .expect("the startup session is initially active");

    drop(original_listener);
    store
        .delete(&original)
        .expect("remove the exited session record");
    original.pid = u32::MAX;
    store
        .save(&original)
        .expect("persist that the original session exited");

    let replacement_listener = TcpListener::bind(address).expect("reuse the released port");
    let replacement = SessionInfo::generate(
        "replacement-session".into(),
        Some(port),
        Some(ScopeId::new("different-scope")),
        None,
        None,
    );
    store
        .save(&replacement)
        .expect("seed a different session on the reused port");

    let Err(error) = handler.get_client(None) else {
        panic!("a missing startup session must not retarget by port");
    };
    assert!(
        error.to_string().contains("original-session"),
        "the error must identify the missing startup session: {error:#}"
    );

    store.delete(&original).expect("clean up original session");
    store
        .delete(&replacement)
        .expect("clean up replacement session");
    drop(replacement_listener);
}

#[cfg(unix)]
#[test]
fn resolve_session_skips_fifos_and_updates_last_session_without_deadlock() {
    use std::fs;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    struct RemoveDirOnDrop(PathBuf);
    impl Drop for RemoveDirOnDrop {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let dir = isolated_store_dir();
    dapper_session::ensure_private_dir(&dir).expect("create the private store directory");
    let _remove_dir = RemoveDirOnDrop(dir.clone());
    // A FIFO matching the session filename pattern must be skipped (regular
    // files only), so scanning the store never blocks on non-regular entries.
    let fifo = dir.join("dapper_proxy_0_1_blocking.json");
    let mkfifo = Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("run mkfifo");
    assert!(mkfifo.success(), "mkfifo failed: {mkfifo}");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind live port");
    let live = SessionInfo::generate(
        "replacement".into(),
        Port::try_new(listener.local_addr().unwrap().port()),
        None,
        None,
        None,
    );
    let store = SessionStore::at(&dir);
    store.save(&live).expect("save replacement session");

    let handler = full_toolset_handler_with(McpServerEnv {
        sessions: store,
        ..isolated_env()
    });
    handler.set_last_session_id(&SessionId::from("remembered"));
    let (scanned_tx, scanned) = mpsc::channel();
    thread::spawn({
        let handler = handler.clone();
        move || {
            let _ = scanned_tx.send(handler.resolve_session(None));
        }
    });

    let resolved = scanned
        .recv_timeout(Duration::from_secs(5))
        .expect("resolve_session must not block on FIFOs or deadlock on last_session_id")
        .expect("stale remembered session should fall back to live replacement");
    assert_eq!(resolved.session_id, SessionId::from("replacement"));
    assert_eq!(
        *handler.last_session(),
        Some(SessionId::from("replacement")),
        "fallback resolution must update last_session_id"
    );
}

/// When a fixed `control_port` is configured, `get_client` must NOT use the
/// cache-first fast path, which keys on session_id. It must fall through to
/// `resolve_session`, which errors here: the explicit id and the port both
/// name sessions missing from the empty store.
#[test]
fn get_client_skips_fast_path_when_control_port_set() {
    // Port 1: no dapper session listens here, so resolve-by-port fails.
    let handler = McpHandler::new(
        McpServerEnv {
            control_port: Some(Port::try_new(1).unwrap()),
            ..isolated_env()
        },
        BuiltinToolset::Full.into(),
    );
    let sid = SessionId::from("control-port-session");
    let client = Arc::new(DapperControlPlaneClient::discover(isolated_store(), None));

    // Seed a *live* matching cached session; if the fast path were taken it
    // would return this client. The control_port gate must prevent that.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = Port::try_new(listener.local_addr().unwrap().port()).unwrap();
    let live = SessionInfo::generate(sid.clone(), Some(port), None, None, None);
    assert!(
        live.is_active(),
        "precondition: seeded session must look active"
    );
    *handler.cached_client.write().unwrap() = Some(CachedClient {
        client: Arc::clone(&client),
        session: live,
    });
    *handler.last_session_id.lock().unwrap() = Some(sid.clone());

    assert!(
        handler.get_client(None).is_err(),
        "control_port handler must bypass the fast path and resolve by port"
    );
    assert!(
        handler.get_client(Some(&sid)).is_err(),
        "control_port handler must bypass the fast path and resolve the explicit id"
    );

    drop(listener);
}

/// `(tool, schema path)` pairs that are intentionally unconstrained:
/// `debug_dap_request`'s `arguments` are adapter-defined, so schemars emits no
/// constraining keyword for them.
const DEGENERATE_SCHEMA_EXEMPTIONS: &[(&str, &str)] =
    &[("debug_dap_request", "root/properties/arguments")];

/// Every registered tool, not a toolset's subset: `debug_dap_request` is
/// `raw`-only.
fn all_tool_routes() -> ToolRouter<McpHandler> {
    let router = McpHandler::tool_router();
    assert!(
        !router.map.is_empty(),
        "the tool router must expose routes; an empty map makes every router guard vacuous"
    );
    router
}

#[test]
fn every_debug_tool_has_a_route() {
    let routed: EnumSet<DebugTool> = all_tool_routes()
        .map
        .keys()
        .map(|name| {
            name.parse::<DebugTool>()
                .unwrap_or_else(|_| panic!("route `{name}` should name a `DebugTool`"))
        })
        .collect();
    assert_eq!(
        routed,
        EnumSet::all(),
        "every `DebugTool` should have a route"
    );
}

#[test]
fn all_tool_schemas_have_properties() {
    let router = all_tool_routes();
    for (name, route) in &router.map {
        let schema = &route.attr.input_schema;
        assert!(
            schema
                .get("properties")
                .and_then(|p| p.as_object())
                .is_some(),
            "tool '{}' schema has no 'properties' object",
            name
        );
    }
}

#[test]
fn no_degenerate_schemas() {
    let router = all_tool_routes();
    let mut found = Vec::new();
    for (name, route) in &router.map {
        let schema = Value::Object(route.attr.input_schema.as_ref().clone());
        collect_degenerate_schemas(&schema, name, "root", &mut found);
    }
    found.sort_by(|(tool_a, path_a, _), (tool_b, path_b, _)| {
        (tool_a, path_a).cmp(&(tool_b, path_b))
    });

    let keys: Vec<(&str, &str)> = found
        .iter()
        .map(|(tool, path, _)| (tool.as_str(), path.as_str()))
        .collect();
    let mut exempt = DEGENERATE_SCHEMA_EXEMPTIONS.to_vec();
    exempt.sort();

    assert_eq!(
        keys, exempt,
        "degenerate schemas must match DEGENERATE_SCHEMA_EXEMPTIONS: an extra one \
         is unconstrained, a missing one is a stale exemption.\nschemas found: {found:#?}"
    );
}

fn collect_degenerate_schemas(
    schema: &Value,
    tool_name: &str,
    path: &str,
    found: &mut Vec<(String, String, Value)>,
) {
    if is_degenerate_schema(schema) {
        found.push((tool_name.to_owned(), path.to_owned(), schema.clone()));
    }

    let Some(obj) = schema.as_object() else {
        return;
    };

    for key in &[
        "$defs",
        "properties",
        "patternProperties",
        "dependentSchemas",
    ] {
        if let Some(map) = obj.get(*key).and_then(|v| v.as_object()) {
            for (entry_name, entry_schema) in map {
                collect_degenerate_schemas(
                    entry_schema,
                    tool_name,
                    &format!("{}/{}/{}", path, key, entry_name),
                    found,
                );
            }
        }
    }

    for key in &[
        "items",
        "not",
        "if",
        "then",
        "else",
        "additionalProperties",
        "propertyNames",
        "contains",
    ] {
        if let Some(sub) = obj.get(*key) {
            if sub.is_boolean() {
                continue;
            }
            collect_degenerate_schemas(sub, tool_name, &format!("{}/{}", path, key), found);
        }
    }

    for key in &["oneOf", "anyOf", "allOf", "prefixItems"] {
        if let Some(items) = obj.get(*key).and_then(|v| v.as_array()) {
            for (i, item) in items.iter().enumerate() {
                collect_degenerate_schemas(
                    item,
                    tool_name,
                    &format!("{}/{}[{}]", path, key, i),
                    found,
                );
            }
        }
    }
}

#[test]
fn no_type_arrays_in_schemas() {
    // The Claude API does not accept "type": ["string", "null"] (the JSON Schema
    // 2020-12 array form for nullable types). It requires the equivalent "anyOf"
    // form instead. This test ensures no tool schema contains type arrays, which
    // would cause HTTP 500 errors from the Claude API.
    let router = all_tool_routes();
    for (name, route) in &router.map {
        let schema = Value::Object(route.attr.input_schema.as_ref().clone());
        assert_no_type_arrays(&schema, name, "root");
    }
}

fn assert_no_type_arrays(schema: &Value, tool_name: &str, path: &str) {
    let Some(obj) = schema.as_object() else {
        return;
    };

    if let Some(type_val) = obj.get("type") {
        assert!(
            !type_val.is_array(),
            "tool '{}' has array-valued 'type' at {}: {} — \
             use anyOf instead for Claude API compatibility",
            tool_name,
            path,
            type_val
        );
    }

    for key in &[
        "$defs",
        "properties",
        "patternProperties",
        "dependentSchemas",
    ] {
        if let Some(map) = obj.get(*key).and_then(|v| v.as_object()) {
            for (entry_name, entry_schema) in map {
                assert_no_type_arrays(
                    entry_schema,
                    tool_name,
                    &format!("{}/{}/{}", path, key, entry_name),
                );
            }
        }
    }

    for key in &["items", "not", "if", "then", "else", "additionalProperties"] {
        if let Some(sub) = obj.get(*key)
            && sub.is_object()
        {
            assert_no_type_arrays(sub, tool_name, &format!("{}/{}", path, key));
        }
    }

    for key in &["oneOf", "anyOf", "allOf", "prefixItems"] {
        if let Some(items) = obj.get(*key).and_then(|v| v.as_array()) {
            for (i, item) in items.iter().enumerate() {
                assert_no_type_arrays(item, tool_name, &format!("{}/{}[{}]", path, key, i));
            }
        }
    }
}

// -- reason: advertised on every tool, required by none --

#[test]
fn every_tool_advertises_an_optional_reason() {
    let router = all_tool_routes();
    for (name, route) in &router.map {
        let schema = &route.attr.input_schema;
        let properties = schema
            .get("properties")
            .and_then(|p| p.as_object())
            .unwrap_or_else(|| panic!("tool '{name}' has no properties object"));
        assert!(
            properties.contains_key("reason"),
            "tool '{name}' does not advertise a reason parameter"
        );

        let required = schema.get("required").and_then(|r| r.as_array());
        assert!(
            !required.is_some_and(|r| r.contains(&json!("reason"))),
            "tool '{name}' makes reason required; it must stay optional so \
             existing MCP clients keep working"
        );
    }
}

/// The only guidance clients that never read `dapper help` receive.
#[test]
fn server_instructions_mention_the_reason_argument() {
    let instructions = full_toolset_handler()
        .get_info()
        .instructions
        .expect("the server must advertise instructions");
    assert!(
        instructions.contains("optional `reason`"),
        "instructions must tell clients about the reason argument; got: {instructions}"
    );
}

#[tokio::test]
async fn session_targeted_tool_accepts_a_reason() {
    let result = call_tool_e2e(
        "debug_threads_command",
        json!({"reason": "enumerate threads to find the stuck one"}),
    )
    .await;
    assert_params_accepted(&result, "reason on a session-targeted tool");
}

#[tokio::test]
async fn session_targeted_tool_still_accepts_no_reason() {
    let result = call_tool_e2e("debug_threads_command", json!({})).await;
    assert_params_accepted(&result, "omitted reason must stay valid");

    let result = call_tool_e2e_raw(full_toolset_handler(), "debug_threads_command", None).await;
    assert_params_accepted(&result, "omitted arguments object must stay valid");
}

#[tokio::test]
async fn a_wrong_typed_reason_does_not_reject_the_call() {
    for reason in [json!(7), json!(["a"])] {
        let result = call_tool_e2e("debug_threads_command", json!({"reason": reason})).await;
        assert_params_accepted(
            &result,
            &format!("a non-string reason ({reason}) must be dropped, not rejected"),
        );
    }
}

#[tokio::test]
async fn sessions_tool_accepts_a_reason() {
    let result = call_tool_e2e(
        "debug_sessions_command",
        json!({"reason": "discover what is running"}),
    )
    .await;
    assert_params_accepted(&result, "reason on the sessions tool");
}

/// A missing `arguments` object is a different deserialization path from an
/// empty one.
#[tokio::test]
async fn sessions_tool_accepts_omitted_arguments() {
    let result = call_tool_e2e_raw(full_toolset_handler(), "debug_sessions_command", None).await;
    assert_params_accepted(&result, "omitted arguments object");
    let result = result.expect("sessions must succeed against an empty isolated store");
    assert_eq!(
        text_of(&result),
        "No active sessions found.",
        "omitting arguments must behave like sending an empty object"
    );
}

// -- reason: extraction for telemetry --

/// Collects rendered event fields for assertion, followed by the fields of
/// every span the event was logged in, as the Scuba layer attaches them.
#[derive(Clone, Default)]
struct CapturedEvents(Arc<Mutex<Vec<String>>>);

impl CapturedEvents {
    fn events(&self) -> Vec<String> {
        self.0
            .lock()
            .expect("capture mutex is never poisoned in tests")
            .clone()
    }
}

struct FieldRenderer<'a>(&'a mut String);

impl tracing::field::Visit for FieldRenderer<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        let _ = write!(self.0, "{}={:?} ", field.name(), value);
    }
}

/// A span's fields rendered so far, kept in the span's extensions.
struct RenderedSpanFields(String);

impl<S> tracing_subscriber::Layer<S> for CapturedEvents
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut rendered = String::new();
        attrs.record(&mut FieldRenderer(&mut rendered));
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(RenderedSpanFields(rendered));
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && let Some(fields) = span.extensions_mut().get_mut::<RenderedSpanFields>()
        {
            values.record(&mut FieldRenderer(&mut fields.0));
        }
    }

    fn on_event(&self, event: &tracing::Event<'_>, ctx: Context<'_, S>) {
        let mut rendered = String::new();
        event.record(&mut FieldRenderer(&mut rendered));
        for span in ctx.event_scope(event).into_iter().flatten() {
            if let Some(fields) = span.extensions().get::<RenderedSpanFields>() {
                rendered.push_str(&fields.0);
            }
        }
        self.0
            .lock()
            .expect("capture mutex is never poisoned in tests")
            .push(rendered);
    }
}

/// `set_default` is thread-local, so callers must pin the current-thread
/// runtime to keep the spawned server task on this thread.
async fn events_from_call(handler: McpHandler, tool_name: &str, arguments: Value) -> Vec<String> {
    use tracing_subscriber::layer::SubscriberExt as _;

    let captured = CapturedEvents::default();
    let guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(captured.clone()));
    let _ = call_tool_e2e_with(handler, tool_name, arguments).await;
    drop(guard);
    captured.events()
}

/// Match the message field exactly. A bare `contains(name)` would let
/// `tool_call` also match `tool_call_error` and `tool_call_failed`.
fn find_event<'a>(events: &'a [String], name: &str) -> &'a str {
    let needle = format!("message={name} ");
    events
        .iter()
        .find(|event| event.contains(&needle))
        .unwrap_or_else(|| panic!("no {name} event; captured: {events:?}"))
}

#[tokio::test(flavor = "current_thread")]
async fn tool_call_event_carries_the_reason() {
    let events = events_from_call(
        full_toolset_handler(),
        "debug_sessions_command",
        json!({"reason": "discover what is running"}),
    )
    .await;

    let event = find_event(&events, "tool_call");
    assert!(
        event.contains(r#"tool_reason="discover what is running""#),
        "the success arm must log the reason; got {event}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn tool_call_error_event_carries_the_reason() {
    let events = events_from_call(
        full_toolset_handler(),
        "debug_threads_command",
        json!({"reason": "inspect the stuck thread"}),
    )
    .await;

    let event = find_event(&events, "tool_call_error");
    assert!(
        event.contains(r#"tool_reason="inspect the stuck thread""#),
        "the application-error arm must log the reason; got {event}"
    );
}

/// An unknown tool never reaches a handler body.
#[tokio::test(flavor = "current_thread")]
async fn tool_call_failed_event_carries_the_reason() {
    let events = events_from_call(
        full_toolset_handler(),
        "debug_no_such_tool",
        json!({"reason": "typo the tool name on purpose"}),
    )
    .await;

    let event = find_event(&events, "tool_call_failed");
    assert!(
        event.contains(r#"tool_reason="typo the tool name on purpose""#),
        "the protocol-error arm must log the reason; got {event}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn tool_call_event_omits_an_absent_reason() {
    let events =
        events_from_call(full_toolset_handler(), "debug_sessions_command", json!({})).await;

    let event = find_event(&events, "tool_call");
    assert!(
        !event.contains("tool_reason"),
        "an absent reason must not emit the field at all; got {event}"
    );
}

/// Telemetry selects outcome events by `dapper_event`, not by message, so each
/// arm must carry its own stable name.
#[tokio::test(flavor = "current_thread")]
async fn each_tool_call_outcome_carries_its_dapper_event() {
    let cases = [
        (
            "debug_sessions_command",
            "tool_call",
            TelemetryEvent::ToolCallSuccess,
        ),
        (
            "debug_threads_command",
            "tool_call_error",
            TelemetryEvent::ToolCallError,
        ),
        (
            "debug_no_such_tool",
            "tool_call_failed",
            TelemetryEvent::ToolCallFailed,
        ),
    ];
    for (tool, message, dapper_event) in cases {
        let captured = events_from_call(full_toolset_handler(), tool, json!({})).await;

        let event = find_event(&captured, message);
        assert_eq!(
            event_field(event, TelemetryEvent::field_name()),
            Some(dapper_event.to_string().as_str()),
            "the {message} arm must log dapper_event={dapper_event}; got {event}"
        );
    }
}

// -- tool_call telemetry: duration and outcome flags --

/// The `tool_call_error` event an evaluate call against `fake` logs.
async fn evaluate_error_event(fake: FakeControlPlane) -> String {
    let fake = FakeSession::start(fake).await;
    let events = events_from_call(
        fake.handler(),
        "debug_evaluate_command",
        json!({"expression": "image lookup --address 0x6874"}),
    )
    .await;
    find_event(&events, "tool_call_error").to_owned()
}

/// The rejection crosses the real gRPC control plane, so this also covers its
/// classification surviving the wire.
#[tokio::test(flavor = "current_thread")]
async fn a_request_the_debugger_rejects_is_flagged_on_its_tool_call_error() {
    let event = evaluate_error_event(FakeControlPlane {
        eval_rejection: Some("error: invalid address".to_owned()),
        ..Default::default()
    })
    .await;

    assert_eq!(
        event_field(&event, TelemetryEvent::field_name()),
        Some(TelemetryEvent::ToolCallError.to_string().as_str()),
        "a rejection is still a tool error; got {event}"
    );
    assert_eq!(
        event_field(&event, "rejected_by_debugger"),
        Some("true"),
        "an adapter `success: false` must be flagged; got {event}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_control_plane_failure_is_not_flagged_as_rejected() {
    let event = evaluate_error_event(FakeControlPlane::default()).await;

    assert_eq!(
        event_field(&event, "rejected_by_debugger"),
        None,
        "a failure that is not the adapter refusing the request leaves the flag unset; got {event}"
    );
    assert_eq!(
        event_field(&event, "denied_by_access_policy"),
        None,
        "a failure under no policy is not a refusal; got {event}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_raw_dap_and_memory_tools_record_rejected_by_debugger() {
    let fake = FakeSession::start(FakeControlPlane {
        dap_rejection: Some("unreadable address".to_owned()),
        ..Default::default()
    })
    .await;

    for (handler, tool, args) in [
        (
            fake.raw_handler(),
            "debug_dap_request",
            json!({"command": "readMemory", "arguments": {"memoryReference": "0x0", "count": 4}}),
        ),
        (
            fake.handler(),
            "debug_read_memory_command",
            json!({"memory_reference": "0x0", "count": 4}),
        ),
        (
            fake.handler(),
            "debug_write_memory_command",
            json!({"memory_reference": "0x0", "data": "DEADBEEF"}),
        ),
    ] {
        let events = events_from_call(handler, tool, args).await;
        let event = find_event(&events, "tool_call_error");
        assert_eq!(
            event_field(event, "rejected_by_debugger"),
            Some("true"),
            "{tool} must record rejected_by_debugger; got {event}"
        );
        assert_eq!(
            event_field(event, "denied_by_access_policy"),
            None,
            "{tool} was rejected by the debugger, not the policy; got {event}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn stop_command_propagates_errors_and_clears_cached_client() {
    let minimal = Policy::try_new(Preset::Minimal.operations()).expect("preset is a whole policy");
    let denied = FakeSession::start_under(
        FakeControlPlane {
            stop_outcome: FakeStopOutcome::Ok,
            ..Default::default()
        },
        minimal,
    )
    .await;
    let denied_handler = denied.handler();
    let denied_result = call_tool_e2e_with(denied_handler.clone(), "debug_stop_command", json!({}))
        .await
        .expect("MCP layer should succeed");
    assert_eq!(denied_result.is_error, Some(true));
    assert!(
        text_of(&denied_result).contains("Error stopping session"),
        "got {}",
        text_of(&denied_result)
    );
    assert!(
        denied_handler.cached().is_some(),
        "a refused stop leaves the session running and should keep the cached client"
    );
    let denied_events = events_from_call(denied.handler(), "debug_stop_command", json!({})).await;
    let denied_event = find_event(&denied_events, "tool_call_error");
    assert_eq!(
        event_field(denied_event, "denied_by_access_policy"),
        Some("true"),
        "policy refusal on stop must be flagged; got {denied_event}"
    );

    let rejected = FakeSession::start(FakeControlPlane {
        stop_outcome: FakeStopOutcome::Rejected("cannot detach".to_owned()),
        ..Default::default()
    })
    .await;
    let rejected_events =
        events_from_call(rejected.handler(), "debug_stop_command", json!({})).await;
    let rejected_event = find_event(&rejected_events, "tool_call_error");
    assert_eq!(
        event_field(rejected_event, "rejected_by_debugger"),
        Some("true"),
        "debugger rejection on stop must be flagged; got {rejected_event}"
    );

    let failed = FakeSession::start(FakeControlPlane {
        stop_outcome: FakeStopOutcome::Error("backend unavailable".to_owned()),
        ..Default::default()
    })
    .await;
    let failed_result = call_tool_e2e_with(failed.handler(), "debug_stop_command", json!({}))
        .await
        .expect("MCP layer should succeed");
    assert_eq!(failed_result.is_error, Some(true));
    assert!(
        text_of(&failed_result).contains("Error stopping session: backend unavailable"),
        "non-disconnect stop error must propagate; got {}",
        text_of(&failed_result)
    );

    let ok_session = FakeSession::start(FakeControlPlane {
        stop_outcome: FakeStopOutcome::Ok,
        ..Default::default()
    })
    .await;
    let handler = ok_session.handler();
    handler.get_client(None).expect("warm cached_client");
    assert!(handler.cached().is_some());
    let ok_result = call_tool_e2e_with(handler.clone(), "debug_stop_command", json!({}))
        .await
        .expect("MCP layer should succeed");
    assert_eq!(ok_result.is_error, Some(false));
    assert_eq!(text_of(&ok_result), "Dapper proxy server stopped.");
    assert!(
        handler.cached().is_none(),
        "stopping a session must clear its cached client"
    );

    // Stopping a session still attributes `proxy_session_id` to its own
    // `tool_call` event, while later calls that fail to resolve another
    // session or do not target a session must not inherit the stopped id.
    let stop_events = events_from_call(handler.clone(), "debug_stop_command", json!({})).await;
    let stop_event = find_event(&stop_events, "tool_call");
    assert_eq!(
        event_field(stop_event, "proxy_session_id"),
        Some("\"fake\""),
        "stop must record its own proxy_session_id; got {stop_event}"
    );
    let missing_events = events_from_call(
        handler.clone(),
        "debug_threads_command",
        json!({"session_id": "missing"}),
    )
    .await;
    let missing_event = find_event(&missing_events, "tool_call_error");
    assert_eq!(
        event_field(missing_event, "proxy_session_id"),
        None,
        "a failed lookup for another session must not inherit the prior session id; got {missing_event}"
    );
    let list_events = events_from_call(handler, "debug_sessions_command", json!({})).await;
    let list_event = find_event(&list_events, "tool_call");
    assert_eq!(
        event_field(list_event, "proxy_session_id"),
        None,
        "non-session tools must not inherit a prior session id; got {list_event}"
    );
}

#[test]
fn stop_command_tolerates_mid_rpc_shutdown_disconnect_and_evicts_cache() {
    let server_runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("server runtime");
    let client_runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("client runtime");

    let entered = Arc::new(tokio::sync::Notify::new());
    let server = server_runtime
        .block_on(dapper_control_api::serve(
            None,
            FakeControlPlane {
                stop_outcome: FakeStopOutcome::DropMidRpc(Arc::clone(&entered)),
                ..Default::default()
            },
            Policy::UNRESTRICTED,
        ))
        .expect("serve fake control plane");
    let store = isolated_store();
    let session = SessionInfo::generate("dropping".into(), Some(server.port), None, None, None);
    store.save(&session).expect("save fake session");

    let handler = full_toolset_handler_with(McpServerEnv {
        sessions: store.clone(),
        ..isolated_env()
    });
    handler.get_client(None).expect("warm cached_client");
    assert!(handler.cached().is_some());

    let handler_for_call = handler.clone();
    let stop_call = client_runtime.spawn(async move {
        call_tool_e2e_with(handler_for_call, "debug_stop_command", json!({})).await
    });

    server_runtime.block_on(entered.notified());
    // Drop the server runtime without replying, simulating a pre-drain proxy
    // exiting while `stop` is in flight.
    drop(server_runtime);

    let result = client_runtime
        .block_on(stop_call)
        .expect("stop call task should not panic")
        .expect("MCP layer should succeed");
    let _ = store.delete(&session);

    assert_eq!(result.is_error, Some(false));
    assert_eq!(text_of(&result), "Dapper proxy server stopped.");
    assert!(
        handler.cached().is_none(),
        "stopping a session that disconnected mid-reply must still evict cached_client"
    );
}

#[test]
fn get_client_slow_path_checks_port_and_pid_and_evicts_dead_entries() {
    let (_listener_a, session_a) = live_session("shared-id");
    let (_listener_b, session_b) = live_session("shared-id");
    let env = McpServerEnv {
        startup_session_id: Some(SessionId::from("shared-id")),
        ..isolated_env()
    };
    let store = env.sessions.clone();
    store
        .save(&session_b)
        .expect("seed active session on port b");
    let handler = full_toolset_handler_with(env);

    let stale_port_client = Arc::new(DapperControlPlaneClient::for_session(
        session_a.control_plane_port.unwrap(),
        &session_a.session_id,
    ));
    *handler.cached_client.write().unwrap() = Some(CachedClient {
        client: Arc::clone(&stale_port_client),
        session: session_a,
    });
    let resolved_after_port_change = handler
        .get_client(None)
        .expect("slow path should resolve session_b");
    assert!(
        !Arc::ptr_eq(&resolved_after_port_change, &stale_port_client),
        "slow path must not reuse a cached client targeting a different port"
    );
    assert_eq!(
        handler
            .cached()
            .as_ref()
            .unwrap()
            .session
            .control_plane_port,
        session_b.control_plane_port
    );

    let mut wrong_pid_session = session_b.clone();
    wrong_pid_session.pid = session_b.pid.wrapping_add(1);
    let stale_pid_client = Arc::new(DapperControlPlaneClient::for_session(
        session_b.control_plane_port.unwrap(),
        &session_b.session_id,
    ));
    *handler.cached_client.write().unwrap() = Some(CachedClient {
        client: Arc::clone(&stale_pid_client),
        session: wrong_pid_session,
    });
    let resolved_after_pid_change = handler
        .get_client(None)
        .expect("slow path should resolve session_b");
    assert!(
        !Arc::ptr_eq(&resolved_after_pid_change, &stale_pid_client),
        "slow path must not reuse a cached client for a different pid"
    );
    assert_eq!(
        handler.cached().as_ref().unwrap().session.pid,
        session_b.pid
    );

    store.delete(&session_b).expect("clean up session_b");

    let fast_handler = full_toolset_handler();
    let dead_sid = SessionId::from("dead-session");
    let dead = SessionInfo::generate(dead_sid.clone(), None, None, None, None);
    assert!(!dead.is_active());
    *fast_handler.cached_client.write().unwrap() = Some(CachedClient {
        client: Arc::new(DapperControlPlaneClient::discover(isolated_store(), None)),
        session: dead.clone(),
    });
    assert!(fast_handler.get_client(Some(&dead_sid)).is_err());
    assert!(
        fast_handler.cached().is_none(),
        "dead cached entry must be evicted on fast-path liveness miss"
    );

    *handler.cached_client.write().unwrap() = Some(CachedClient {
        client: Arc::new(DapperControlPlaneClient::discover(isolated_store(), None)),
        session: dead,
    });
    assert!(handler.get_client(None).is_err());
    assert!(
        handler.cached().is_none(),
        "dead cached entry must be evicted when slow-path resolution fails"
    );
}

/// The refusal crosses the real gRPC control plane, so this also covers its
/// classification surviving the wire.
#[tokio::test(flavor = "current_thread")]
async fn a_call_the_access_policy_refuses_is_flagged_on_its_tool_call_error() {
    let structure =
        Policy::try_new(Preset::Structure.operations()).expect("a preset is a whole policy");
    let fake = FakeSession::start_under(FakeControlPlane::default(), structure).await;
    let events = events_from_call(
        fake.handler(),
        "debug_evaluate_command",
        json!({"expression": "1 + 1"}),
    )
    .await;
    let event = find_event(&events, "tool_call_error");

    assert_eq!(
        event_field(event, "denied_by_access_policy"),
        Some("true"),
        "a refusal must be flagged; got {event}"
    );
    assert_eq!(
        event_field(event, "rejected_by_debugger"),
        None,
        "the debugger was never asked; got {event}"
    );
}

/// The rendered value of `field` in a captured event, e.g. `duration_ms=3`.
fn event_field<'a>(event: &'a str, field: &str) -> Option<&'a str> {
    event
        .split_whitespace()
        .find_map(|pair| pair.strip_prefix(field)?.strip_prefix('='))
}

#[tokio::test(flavor = "current_thread")]
async fn every_tool_call_event_carries_a_duration_and_no_unearned_flags() {
    for (tool, event_name) in [
        ("debug_sessions_command", "tool_call"),
        ("debug_threads_command", "tool_call_error"),
        ("debug_no_such_tool", "tool_call_failed"),
    ] {
        let events = events_from_call(full_toolset_handler(), tool, json!({})).await;
        let event = find_event(&events, event_name);

        assert!(
            event_field(event, "duration_ms").is_some_and(|ms| ms.parse::<u64>().is_ok()),
            "{event_name} must log an integer duration_ms; got {event}"
        );
        assert_eq!(
            event_field(event, "timed_out"),
            None,
            "{event_name}: nothing waited, so the flag stays unset; got {event}"
        );
        assert_eq!(
            event_field(event, "truncated"),
            None,
            "{event_name}: a short response leaves the flag unset; got {event}"
        );
        assert_eq!(
            event_field(event, "rejected_by_debugger"),
            None,
            "{event_name}: no adapter was asked, so nothing was rejected; got {event}"
        );
        assert_eq!(
            event_field(event, "denied_by_access_policy"),
            None,
            "{event_name}: no policy refused anything; got {event}"
        );
    }
}

async fn navigate_event(result: NavigateResult) -> String {
    let fake = FakeSession::start(FakeControlPlane {
        navigate_result: Some(result),
        ..Default::default()
    })
    .await;
    let events = events_from_call(
        fake.handler(),
        "debug_navigate_command",
        json!({"thread_id": 1, "navigation_type": "continue"}),
    )
    .await;
    find_event(&events, "tool_call").to_owned()
}

#[tokio::test(flavor = "current_thread")]
async fn a_navigation_that_times_out_is_logged_as_timed_out() {
    let event = navigate_event(NavigateResult::TimedOut {
        timeout_seconds: Some(60),
    })
    .await;

    assert_eq!(
        event_field(&event, "timed_out"),
        Some("true"),
        "a continue that never stopped renders as a success, so the flag is the only signal; got {event}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_navigation_that_stops_is_not_logged_as_timed_out() {
    let event = navigate_event(NavigateResult::Terminated).await;

    assert_eq!(event_field(&event, "timed_out"), None, "got {event}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_raw_dap_request_whose_event_wait_times_out_is_logged_as_timed_out() {
    let fake = FakeSession::start(FakeControlPlane {
        dap_result: Some(RawDapResult {
            body: ResponseBody::Pause,
            event: Some(WaitedEvent::TimedOut {
                timeout_seconds: 60,
            }),
            extra: Default::default(),
        }),
        ..Default::default()
    })
    .await;

    let events = events_from_call(
        fake.raw_handler(),
        "debug_dap_request",
        json!({"command": "pause", "arguments": {"threadId": 1}, "wait_for_event": true}),
    )
    .await;

    let event = find_event(&events, "tool_call");
    assert_eq!(event_field(event, "timed_out"), Some("true"), "got {event}");
}

/// The outcome flags `body` records on a tool-call span, as read off an event
/// logged inside that span once `body` has run.
async fn flags_recorded_by<F: Future>(body: F) -> (F::Output, String) {
    use tracing_subscriber::layer::SubscriberExt as _;

    let captured = CapturedEvents::default();
    let guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(captured.clone()));
    let span = tool_call_span();
    let output = body.instrument(span.clone()).await;
    span.in_scope(|| tracing::info!("probe"));
    drop(guard);

    let events = captured.events();
    (output, find_event(&events, "probe").to_owned())
}

#[tokio::test(flavor = "current_thread")]
async fn bounding_an_oversized_response_flags_truncation() {
    // Mirrors the private dapper_control_api::rendered_response::MAX_RESPONSE_SIZE.
    const MAX_RESPONSE_SIZE: usize = 100_000;

    let (bounded, event) = flags_recorded_by(McpHandler::bounded_dap_text(
        "x".repeat(2 * MAX_RESPONSE_SIZE),
    ))
    .await;
    if let Some((_, path)) = bounded.rsplit_once("Full response saved to: ")
        && let Some(path) = path.strip_suffix(']')
    {
        let _ = tokio::fs::remove_file(path).await;
    }

    assert_eq!(
        event_field(&event, "truncated"),
        Some("true"),
        "got {event}"
    );
    assert_eq!(event_field(&event, "timed_out"), None, "got {event}");
}

#[tokio::test(flavor = "current_thread")]
async fn bounding_a_short_response_flags_nothing() {
    let (_, event) = flags_recorded_by(McpHandler::bounded_dap_text("short".to_owned())).await;

    assert_eq!(event_field(&event, "truncated"), None, "got {event}");
}

#[test]
fn flagging_outside_a_tool_call_records_nothing() {
    // Tool bodies also run outside `call_tool` (directly, in tests); with no
    // tool-call span current, the record must be a silent no-op.
    flag_tool_call(ToolCallFlag::TimedOut, true);
}

#[tokio::test]
async fn every_tool_call_flag_names_a_declared_span_field() {
    for (flag, field) in [
        (ToolCallFlag::TimedOut, "timed_out"),
        (ToolCallFlag::Truncated, "truncated"),
        (ToolCallFlag::RejectedByDebugger, "rejected_by_debugger"),
        (
            ToolCallFlag::DeniedByAccessPolicy,
            "denied_by_access_policy",
        ),
    ] {
        assert_eq!(flag.as_ref(), field);
        let (_, event) = flags_recorded_by(async {
            flag_tool_call(flag, false);
            flag_tool_call(flag, true);
            flag_tool_call(flag, false);
        })
        .await;

        assert_eq!(event_field(&event, field), Some("true"), "got {event}");
        for other in [
            "timed_out",
            "truncated",
            "rejected_by_debugger",
            "denied_by_access_policy",
        ] {
            if other != field {
                assert_eq!(event_field(&event, other), None, "got {event}");
            }
        }
    }
}

#[tokio::test]
async fn tool_call_flags_can_be_raised_together() {
    let (_, event) = flags_recorded_by(async {
        flag_tool_call(ToolCallFlag::TimedOut, true);
        flag_tool_call(ToolCallFlag::Truncated, true);
        flag_tool_call(ToolCallFlag::RejectedByDebugger, true);
        flag_tool_call(ToolCallFlag::DeniedByAccessPolicy, true);
    })
    .await;

    for field in [
        "timed_out",
        "truncated",
        "rejected_by_debugger",
        "denied_by_access_policy",
    ] {
        assert_eq!(event_field(&event, field), Some("true"), "got {event}");
    }
}

#[test]
fn extract_reason_reads_a_present_reason() {
    let args = json!({"reason": "inspect the deadlock", "thread_id": 1});
    assert_eq!(
        extract_reason(args.as_object()),
        Some("inspect the deadlock".to_owned())
    );
}

#[test]
fn extract_reason_treats_blank_and_missing_alike() {
    for args in [json!({}), json!({"reason": ""}), json!({"reason": "   "})] {
        assert_eq!(
            extract_reason(args.as_object()),
            None,
            "a blank reason must produce no telemetry field, got {args}"
        );
    }
    assert_eq!(extract_reason(None), None, "absent arguments object");
    assert_eq!(
        extract_reason(json!({"reason": 7}).as_object()),
        None,
        "a non-string reason must not be coerced"
    );
}

#[test]
fn extract_reason_trims_surrounding_whitespace() {
    let args = json!({"reason": "  step past the retry loop \n"});
    assert_eq!(
        extract_reason(args.as_object()),
        Some("step past the retry loop".to_owned())
    );
}

#[test]
fn always_available_tools_are_in_every_toolset() {
    let empty = Toolset::Custom(EnumSet::empty());
    let toolsets = BuiltinToolset::value_variants()
        .iter()
        .copied()
        .map(Toolset::from)
        .chain([empty]);
    for toolset in toolsets {
        let handler = McpHandler::new(isolated_env(), toolset);
        for tool in ALWAYS_AVAILABLE {
            assert!(
                handler.tool_router.map.contains_key(tool.as_ref()),
                "{tool} should be available in the {toolset} toolset"
            );
        }
    }

    assert_eq!(
        McpHandler::new(isolated_env(), empty).tool_router.map.len(),
        ALWAYS_AVAILABLE.len(),
        "an empty toolset must expose exactly the always-available tools"
    );
}

#[test]
fn sessions_tool_not_in_any_toolset_definition() {
    // Sessions is always-available, not part of any toolset definition
    for builtin in BuiltinToolset::value_variants() {
        assert!(
            !builtin.tools().contains(DebugTool::Sessions),
            "Sessions should not be in {builtin:?} toolset definition"
        );
    }
}

/// `sessions` needs no live control plane, so it can pin the end-to-end
/// contract an MCP client sees.
#[tokio::test]
async fn sessions_tool_emits_json_when_configured() {
    let handler = full_toolset_handler_with(McpServerEnv {
        config: config_with_format(OutputFormat::Json),
        ..isolated_env()
    });
    let result = call_tool_e2e_with(handler, "debug_sessions_command", json!({}))
        .await
        .expect("sessions must succeed against an empty isolated store");
    let parsed: Value = serde_json::from_str(text_of(&result))
        .expect("the json output format must produce parseable JSON");
    assert_eq!(
        parsed,
        json!({"result": {"sessions": []}}),
        "an empty store must render as an empty list, not prose"
    );
}

#[tokio::test]
async fn sessions_tool_emits_plaintext_by_default() {
    let result = call_tool_e2e("debug_sessions_command", json!({}))
        .await
        .expect("sessions must succeed against an empty isolated store");
    assert_eq!(
        text_of(&result),
        "No active sessions found.",
        "plaintext must match the CLI's SessionsResult rendering"
    );
}

/// A live session for the seeded-store tests. The returned listener must be
/// held for the duration: `is_active()` probes the port. `envValue` sits only
/// inside `debugger_args`, unlike `type` and `program`, which `generate`
/// promotes to fields of their own.
fn seeded_session() -> (TcpListener, SessionInfo) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = Port::try_new(listener.local_addr().unwrap().port()).unwrap();
    let session = SessionInfo::generate(
        "seeded".into(),
        Some(port),
        None,
        None,
        Some(json!({
            "type": "debugpy",
            "program": "/prog.py",
            "env": {"TOKEN": "envValue"},
        })),
    );
    (listener, session)
}

/// Exercises the store-to-`SessionsResult` pass-through, which the empty-store
/// cases above cannot reach.
#[tokio::test]
async fn sessions_tool_lists_the_store_contents() {
    let (listener, session) = seeded_session();

    let env = isolated_env();
    let store = env.sessions.clone();
    store.save(&session).expect("seed the isolated store");
    let handler = full_toolset_handler_with(env);
    let result = call_tool_e2e_with(handler, "debug_sessions_command", json!({}))
        .await
        .expect("sessions must succeed against the seeded store");

    let text = text_of(&result);
    store.delete(&session).expect("clean up the seeded store");
    drop(listener);

    assert!(
        text.contains("Found 1 active session(s)") && text.contains("Session seeded:"),
        "the handler must forward the store's active sessions, got:\n{text}"
    );
}

/// `SessionsResult` drops `debugger_args`, so the launch configuration must not
/// reach an MCP client through the session list.
#[tokio::test]
async fn sessions_tool_json_redacts_debugger_args() {
    let (listener, session) = seeded_session();

    let env = McpServerEnv {
        config: config_with_format(OutputFormat::Json),
        ..isolated_env()
    };
    let store = env.sessions.clone();
    store.save(&session).expect("seed the isolated store");
    let handler = full_toolset_handler_with(env);
    let result = call_tool_e2e_with(handler, "debug_sessions_command", json!({}))
        .await
        .expect("sessions must succeed against the seeded store");

    let text = text_of(&result);
    store.delete(&session).expect("clean up the seeded store");
    drop(listener);

    let parsed: Value =
        serde_json::from_str(text).expect("the json output format must produce parseable JSON");
    assert_eq!(
        parsed["result"]["sessions"][0]["sessionId"],
        json!("seeded"),
        "the seeded session must reach the JSON output, got: {parsed}"
    );
    assert!(
        !text.contains("debuggerArgs") && !text.contains("envValue"),
        "the launch configuration must not reach an MCP client, got:\n{text}"
    );
}

#[tokio::test]
async fn sessions_tool_reports_the_handler_scope() {
    let handler = full_toolset_handler_with(McpServerEnv {
        scope_id: Some(ScopeId::new("my-scope")),
        ..isolated_env()
    });
    let result = call_tool_e2e_with(handler, "debug_sessions_command", json!({}))
        .await
        .expect("sessions must succeed against an empty isolated store");
    assert_eq!(
        text_of(&result),
        "No active sessions found in scope 'my-scope'.",
        "the handler must pass its scope into SessionsResult"
    );
}

fn is_degenerate_schema(schema: &Value) -> bool {
    match schema {
        Value::Bool(b) => *b,
        Value::Object(obj) => {
            let meaningful_keys = [
                "type",
                "properties",
                "patternProperties",
                "additionalProperties",
                "propertyNames",
                "dependentSchemas",
                "$ref",
                "oneOf",
                "anyOf",
                "allOf",
                "not",
                "if",
                "then",
                "else",
                "enum",
                "const",
                "items",
                "prefixItems",
                "contains",
                "$defs",
            ];
            !meaningful_keys.iter().any(|k| obj.contains_key(*k))
        }
        _ => false,
    }
}

// -- err_text: plaintext vs json --

/// An empty isolated store makes every session-backed tool fail.
#[tokio::test]
async fn tool_errors_are_json_objects_when_configured() {
    let handler = full_toolset_handler_with(McpServerEnv {
        config: config_with_format(OutputFormat::Json),
        ..isolated_env()
    });
    let result = call_tool_e2e_with(handler, "debug_threads_command", json!({}))
        .await
        .expect("the call itself must succeed at the MCP layer");
    assert_eq!(
        result.is_error,
        Some(true),
        "an unreachable session must surface as a tool error"
    );
    let parsed: Value = serde_json::from_str(text_of(&result))
        .expect("the json output format must stay parseable on the error path");
    assert!(
        parsed["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("Error connecting to session")),
        "expected the message under an `error` key; got {parsed}"
    );
}

#[tokio::test]
async fn tool_errors_are_bare_text_by_default() {
    let result = call_tool_e2e("debug_threads_command", json!({}))
        .await
        .expect("the call itself must succeed at the MCP layer");
    assert_eq!(
        result.is_error,
        Some(true),
        "an unreachable session must surface as a tool error"
    );
    assert!(
        text_of(&result).starts_with("Error connecting to session"),
        "plaintext errors must stay unwrapped; got {}",
        text_of(&result)
    );
}

/// [`call_tool_e2e_with`] against the default full-toolset handler.
async fn call_tool_e2e(
    tool_name: impl Into<String>,
    arguments: Value,
) -> Result<CallToolResult, rmcp::service::ServiceError> {
    call_tool_e2e_with(full_toolset_handler(), tool_name, arguments).await
}

/// Send a `tools/call` MCP request to `handler` through a full in-process MCP
/// client/server pair (using `tokio::io::duplex`), returning the result or
/// error exactly as a real MCP client would see it.
async fn call_tool_e2e_with(
    handler: McpHandler,
    tool_name: impl Into<String>,
    arguments: Value,
) -> Result<CallToolResult, rmcp::service::ServiceError> {
    let arguments = arguments
        .as_object()
        .expect("test input must be a JSON object")
        .clone();
    call_tool_e2e_raw(handler, tool_name, Some(arguments)).await
}

/// [`call_tool_e2e_with`] that can omit `arguments` entirely, which is a
/// different deserialization path from an empty object.
async fn call_tool_e2e_raw(
    handler: McpHandler,
    tool_name: impl Into<String>,
    arguments: Option<serde_json::Map<String, Value>>,
) -> Result<CallToolResult, rmcp::service::ServiceError> {
    let tool_name: String = tool_name.into();
    use rmcp::ClientHandler;
    use rmcp::ServiceExt;
    use rmcp::model::ClientConfig;

    #[derive(Debug, Clone, Default)]
    struct DummyClientHandler;
    impl ClientHandler for DummyClientHandler {
        fn get_info(&self) -> ClientConfig {
            ClientConfig::default()
        }
    }

    let (server_transport, client_transport) = tokio::io::duplex(4096);

    let server_handle = tokio::spawn(async move {
        handler.serve(server_transport).await?.waiting().await?;
        anyhow::Ok(())
    });

    let client = DummyClientHandler.serve(client_transport).await.unwrap();

    let params = CallToolRequestParams::new(tool_name);
    let params = match arguments {
        Some(arguments) => params.with_arguments(arguments),
        None => params,
    };
    let result = client.call_tool(params).await;

    client.cancel().await.ok();
    server_handle.abort();

    result
}

/// rmcp's prefix for the text of a tool result whose arguments failed to
/// deserialize.
const PARAMS_REJECTED_PREFIX: &str = "failed to deserialize parameters";

/// rmcp reports rejected arguments as an `is_error` tool result, not an MCP
/// error, so only the text tells them apart from allowed application errors.
fn assert_params_accepted(
    result: &Result<CallToolResult, rmcp::service::ServiceError>,
    context: &str,
) {
    let result = result
        .as_ref()
        .unwrap_or_else(|e| panic!("{context}: the call must reach the handler, got {e}"));
    assert!(
        !text_of(result).starts_with(PARAMS_REJECTED_PREFIX),
        "{context}: parameter deserialization failed: {}",
        text_of(result)
    );
}

/// Pins the prefix [`assert_params_accepted`] looks for, without which that
/// helper would pass vacuously.
#[tokio::test]
async fn unparsable_parameters_are_reported_as_rejected() {
    let result = call_tool_e2e("debug_stack_trace_command", json!({"thread_id": "abc"}))
        .await
        .expect("a rejected argument must still produce a tool result");
    assert_eq!(result.is_error, Some(true));
    assert!(
        text_of(&result).starts_with(PARAMS_REJECTED_PREFIX),
        "got {}",
        text_of(&result)
    );
}

// -- fake control plane: tool success paths --

fn unfaked<T>() -> anyhow::Result<T> {
    anyhow::bail!("not implemented by FakeControlPlane")
}

#[derive(Default)]
enum FakeStopOutcome {
    #[default]
    Unfaked,
    Ok,
    DropMidRpc(Arc<tokio::sync::Notify>),
    Rejected(String),
    Error(String),
}

#[derive(Default)]
struct FakeControlPlane {
    threads: Vec<Thread>,
    /// Threads listed here get their stack traces answered in this order,
    /// each only after the one before it has been answered.
    stack_answer_order: Vec<ThreadId>,
    stacks_answered: watch::Sender<usize>,
    /// What `navigate` answers; unfaked when `None`.
    navigate_result: Option<NavigateResult>,
    /// What `send_dap_request` answers; unfaked when `None`.
    dap_result: Option<RawDapResult>,
    /// The error text `send_dap_request` fails with as a rejected DAP request.
    dap_rejection: Option<String>,
    /// The error text `eval_repl` fails with as a rejected `evaluate`
    /// request; unfaked when `None`.
    eval_rejection: Option<String>,
    /// Outcome returned by `stop`.
    stop_outcome: FakeStopOutcome,
    /// The `Expansion` each `threads`/`stack_trace` call received, by call.
    expansions: Arc<Mutex<Vec<(&'static str, Expansion)>>>,
}

impl FakeControlPlane {
    fn record_expansion(&self, call: &'static str, expansion: Expansion) {
        self.expansions
            .lock()
            .expect("expansion recorder mutex should not be poisoned")
            .push((call, expansion));
    }

    async fn stack_trace_result(&self, thread_id: ThreadId) -> anyhow::Result<StackTraceResult> {
        if let Some(turn) = self
            .stack_answer_order
            .iter()
            .position(|id| *id == thread_id)
        {
            self.stacks_answered
                .subscribe()
                .wait_for(|answered| *answered == turn)
                .await?;
        }
        let result = StackTraceResult {
            stack_frames: vec![StackFrame {
                id: thread_id.as_i64().into(),
                name: format!("top of thread {thread_id}"),
                ..Default::default()
            }],
            thread_id,
            ..Default::default()
        };
        self.stacks_answered.send_modify(|answered| *answered += 1);
        Ok(result)
    }
}

#[async_trait::async_trait]
impl DapperControlPlane for FakeControlPlane {
    async fn eval_repl(
        &self,
        _: &str,
        _: Option<FrameId>,
        _: EvaluateContext,
    ) -> anyhow::Result<String> {
        let Some(message) = self.eval_rejection.clone() else {
            return unfaked();
        };
        Err(DapRequestRejected {
            command: "evaluate".to_owned(),
            message,
        }
        .into())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        match &self.stop_outcome {
            FakeStopOutcome::Unfaked => unfaked(),
            FakeStopOutcome::Ok => Ok(()),
            FakeStopOutcome::DropMidRpc(entered) => {
                entered.notify_one();
                std::future::pending::<()>().await;
                Ok(())
            }
            FakeStopOutcome::Rejected(message) => Err(DapRequestRejected {
                command: "disconnect".to_owned(),
                message: message.clone(),
            }
            .into()),
            FakeStopOutcome::Error(message) => anyhow::bail!("{message}"),
        }
    }

    async fn threads(
        &self,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<ThreadsResult>> {
        self.record_expansion("threads", expansion);
        Ok(ControlPlaneResult {
            result: ThreadsResult {
                threads: self.threads.clone(),
                ..Default::default()
            },
            context: None,
        })
    }

    async fn stack_trace(
        &self,
        thread_id: ThreadId,
        _: Option<i64>,
        _: Option<i64>,
        expansion: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<StackTraceResult>> {
        self.record_expansion("stack_trace", expansion);
        Ok(ControlPlaneResult {
            result: self.stack_trace_result(thread_id).await?,
            context: None,
        })
    }

    async fn scopes(
        &self,
        _: FrameId,
        _: Expansion,
    ) -> anyhow::Result<ControlPlaneResult<ScopesResult>> {
        unfaked()
    }

    async fn variables(
        &self,
        _: VariablesReference,
    ) -> anyhow::Result<ControlPlaneResult<VariablesResult>> {
        unfaked()
    }

    async fn navigate(
        &self,
        navigation_type: NavigationType,
        _: ThreadId,
        _: Option<bool>,
    ) -> anyhow::Result<ControlPlaneResult<NavigationResult>> {
        let Some(result) = self.navigate_result.clone() else {
            return unfaked();
        };
        Ok(ControlPlaneResult {
            result: NavigationResult {
                result,
                navigation_type,
                extra: Default::default(),
            },
            context: None,
        })
    }

    async fn set_variable(
        &self,
        _: VariablesReference,
        _: &str,
        _: &str,
    ) -> anyhow::Result<ControlPlaneResult<SetVariableResult>> {
        unfaked()
    }

    async fn set_breakpoints(
        &self,
        _: &str,
        _: bool,
        _: &[SourceBreakpoint],
    ) -> anyhow::Result<ControlPlaneResult<SetBreakpointsResult>> {
        unfaked()
    }

    async fn set_exception_breakpoints(
        &self,
        _: &[String],
        _: bool,
    ) -> anyhow::Result<ControlPlaneResult<SetExceptionBreakpointsResult>> {
        unfaked()
    }

    async fn send_dap_request(
        &self,
        command: RequestCommand,
        _: bool,
        _: u64,
    ) -> anyhow::Result<RawDapResult> {
        if let Some(message) = &self.dap_rejection {
            return Err(DapRequestRejected {
                command: command.command_name().to_owned(),
                message: message.clone(),
            }
            .into());
        }
        match &self.dap_result {
            Some(result) => Ok(result.clone()),
            None => unfaked(),
        }
    }

    async fn capabilities(&self) -> anyhow::Result<ControlPlaneResult<CapabilitiesResult>> {
        unfaked()
    }

    async fn status(&self) -> anyhow::Result<ControlPlaneResult<StatusResult>> {
        unfaked()
    }
}

struct FakeSession {
    store: SessionStore,
    session: SessionInfo,
    server: ControlPlaneServer,
}

impl FakeSession {
    async fn start(fake: FakeControlPlane) -> Self {
        Self::start_under(fake, Policy::UNRESTRICTED).await
    }

    async fn start_under(fake: FakeControlPlane, policy: Policy) -> Self {
        let server = dapper_control_api::serve(None, fake, policy)
            .await
            .expect("serve the fake control plane");
        let session = SessionInfo::generate("fake".into(), Some(server.port), None, None, None);
        let store = isolated_store();
        store.save(&session).expect("save the fake session");
        Self {
            store,
            session,
            server,
        }
    }

    fn handler(&self) -> McpHandler {
        full_toolset_handler_with(self.env())
    }

    fn handler_with(&self, toolset: Toolset) -> McpHandler {
        McpHandler::new(self.env(), toolset)
    }

    /// `debug_dap_request` exists only in the raw toolset.
    fn raw_handler(&self) -> McpHandler {
        McpHandler::new(self.env(), BuiltinToolset::Raw.into())
    }

    fn env(&self) -> McpServerEnv {
        McpServerEnv {
            sessions: self.store.clone(),
            ..isolated_env()
        }
    }
}

impl Drop for FakeSession {
    fn drop(&mut self) {
        self.server.handle.abort();
        let _ = self.store.delete(&self.session);
    }
}

#[tokio::test]
async fn port_and_id_calls_do_not_share_clients_on_a_reused_port() -> anyhow::Result<()> {
    let fake = FakeControlPlane::default();
    let calls = Arc::clone(&fake.expansions);
    let server =
        dapper_control_api::serve_with_session(None, fake, Policy::UNRESTRICTED, Some("b".into()))
            .await?;
    let port = Some(server.port);
    let handler = full_toolset_handler_with(McpServerEnv {
        control_port: port,
        ..isolated_env()
    });
    let b = SessionInfo::generate("b".into(), port, None, None, None);
    let a = SessionInfo {
        session_id: "a".into(),
        started_at: b.started_at - 1,
        ..b.clone()
    };
    handler.sessions.save(&a)?;
    handler.sessions.save(&b)?;
    assert_eq!(handler.resolve_session(None)?.session_id, a.session_id);

    let tool = "debug_threads_command";
    let first = call_tool_e2e_with(handler.clone(), tool, json!({})).await?;
    assert_eq!(first.is_error, Some(false), "{}", text_of(&first));
    let explicit = call_tool_e2e_with(handler.clone(), tool, json!({"session_id": "a"})).await?;
    assert_eq!(explicit.is_error, Some(true));
    assert!(text_of(&explicit).contains("different debug session"));
    assert_eq!(handler.last_session().as_ref(), Some(&a.session_id));

    handler.get_client(Some(&a.session_id))?;
    let next = call_tool_e2e_with(handler.clone(), tool, json!({})).await?;
    assert_eq!(next.is_error, Some(false), "{}", text_of(&next));
    let pinned = full_toolset_handler_with(McpServerEnv {
        startup_session_id: Some(a.session_id.clone()),
        control_port: port,
        sessions: handler.sessions.clone(),
        ..isolated_env()
    });
    let rejected = call_tool_e2e_with(pinned.clone(), tool, json!({})).await?;
    assert_eq!(rejected.is_error, Some(true));
    assert!(text_of(&rejected).contains("different debug session"));
    let overridden = call_tool_e2e_with(pinned, tool, json!({"session_id": "b"})).await?;
    assert_eq!(overridden.is_error, Some(false), "{}", text_of(&overridden));
    assert_eq!(*calls.lock().unwrap(), [("threads", Expansion::ALL); 3]);
    handler.sessions.delete(&a)?;
    handler.sessions.delete(&b)?;
    Ok(())
}

#[tokio::test]
async fn config_uses_the_requested_record_even_with_a_cached_port_client() -> anyhow::Result<()> {
    let (_listener, mut a) = live_session("a");
    a.debugger_args = Some(json!({"program": "first"}));
    let b = SessionInfo {
        session_id: "b".into(),
        debugger_args: Some(json!({"program": "second"})),
        ..a.clone()
    };
    let handler = full_toolset_handler_with(McpServerEnv {
        control_port: a.control_plane_port,
        ..isolated_env()
    });
    handler.sessions.save(&a)?;
    handler.sessions.save(&b)?;
    handler.get_client(None)?;
    for (args, expected) in [(json!({"session_id": "b"}), "second"), (json!({}), "first")] {
        let result = call_tool_e2e_with(handler.clone(), "debug_config_command", args).await?;
        let config: Value = serde_json::from_str(text_of(&result))?;
        assert_eq!(config["debugger_args"]["program"], expected);
    }
    handler.sessions.delete(&a)?;
    handler.sessions.delete(&b)?;
    Ok(())
}

#[tokio::test]
async fn a_port_only_call_still_obeys_the_proxy_policy() -> anyhow::Result<()> {
    let fake = FakeSession::start_under(
        FakeControlPlane {
            stop_outcome: FakeStopOutcome::Ok,
            ..Default::default()
        },
        Policy::try_new(Preset::Minimal.operations())?,
    )
    .await;
    let handler = full_toolset_handler_with(McpServerEnv {
        control_port: Some(fake.server.port),
        ..fake.env()
    });
    let client = handler.get_client(None)?;
    assert!(client.is_port_only());
    let error = client.stop().await.unwrap_err();
    assert!(error.is::<DeniedByAccessPolicy>());
    Ok(())
}

#[tokio::test]
async fn a_session_mismatch_evicts_the_client_without_replaying_the_call() -> anyhow::Result<()> {
    let fake = FakeControlPlane::default();
    let calls = Arc::clone(&fake.expansions);
    let server =
        dapper_control_api::serve_with_session(None, fake, Policy::UNRESTRICTED, Some("b".into()))
            .await?;
    let handler = full_toolset_handler();
    let a = SessionInfo::generate("a".into(), Some(server.port), None, None, None);
    let b = SessionInfo::generate("b".into(), Some(server.port), None, None, None);
    handler.sessions.save(&a)?;
    let pinned = full_toolset_handler_with(McpServerEnv {
        startup_session_id: Some(a.session_id.clone()),
        sessions: handler.sessions.clone(),
        ..isolated_env()
    });
    for (target, tool) in [
        (&handler, "debug_status_command"),
        (&handler, "debug_stop_command"),
        (&handler, "debug_thread_snapshot"),
        (&pinned, "debug_threads_command"),
    ] {
        let result = call_tool_e2e_with(target.clone(), tool, json!({})).await?;
        assert_eq!(result.is_error, Some(true), "{tool}: {}", text_of(&result));
        assert!(
            text_of(&result).contains("different debug session"),
            "{tool}: {}",
            text_of(&result)
        );
        assert!(target.cached().is_none(), "{tool} kept the stale client");
    }

    let stale = full_toolset_handler_with(McpServerEnv {
        sessions: handler.sessions.clone(),
        ..isolated_env()
    });
    stale.get_client(None)?;
    handler.sessions.delete(&a)?;
    handler.sessions.save(&b)?;
    let tool = "debug_threads_command";
    let rejected = call_tool_e2e_with(stale.clone(), tool, json!({})).await?;
    assert_eq!(rejected.is_error, Some(true));
    assert!(stale.cached().is_none());
    assert_eq!(stale.last_session().as_ref(), Some(&a.session_id));
    let missing = call_tool_e2e_with(pinned, tool, json!({})).await?;
    assert_eq!(missing.is_error, Some(true));
    let explicit = call_tool_e2e_with(stale, tool, json!({"session_id": "a"})).await?;
    assert_eq!(explicit.is_error, Some(true));
    assert!(calls.lock().unwrap().is_empty());

    let next = call_tool_e2e_with(handler.clone(), tool, json!({})).await?;
    assert_eq!(next.is_error, Some(false), "{}", text_of(&next));
    assert_eq!(handler.last_session().as_ref(), Some(&b.session_id));
    assert_eq!(*calls.lock().unwrap(), [("threads", Expansion::ALL)]);
    handler.sessions.delete(&b)?;
    Ok(())
}

#[tokio::test]
async fn a_late_mismatch_does_not_evict_a_replacement_client() -> anyhow::Result<()> {
    let server = dapper_control_api::serve_with_session(
        None,
        FakeControlPlane::default(),
        Policy::UNRESTRICTED,
        Some("b".into()),
    )
    .await?;
    let handler = full_toolset_handler();
    let a = SessionInfo::generate("a".into(), Some(server.port), None, None, None);
    let b = SessionInfo::generate("b".into(), Some(server.port), None, None, None);
    handler.sessions.save(&a)?;
    let (cached, client) = handler.client_for(None, None).unwrap();
    handler.sessions.delete(&a)?;
    handler.sessions.save(&b)?;
    let replacement = handler.get_client(Some(&b.session_id))?;
    let error = client.stop().await.unwrap_err();
    assert!(is_session_mismatch(&error));
    handler.client_err(&cached, "Error stopping session", &error);
    assert!(Arc::ptr_eq(&handler.get_client(None)?, &replacement));
    handler.sessions.delete(&b)?;
    Ok(())
}

#[tokio::test]
async fn threads_tool_renders_the_control_plane_threads() {
    let threads = vec![
        Thread {
            id: 1.into(),
            name: "main".to_owned(),
        },
        Thread {
            id: 2.into(),
            name: "worker".to_owned(),
        },
    ];
    let fake = FakeSession::start(FakeControlPlane {
        threads: threads.clone(),
        ..Default::default()
    })
    .await;

    let result = call_tool_e2e_with(fake.handler(), "debug_threads_command", json!({}))
        .await
        .expect("the call itself must succeed at the MCP layer");

    assert_eq!(result.is_error, Some(false), "got {}", text_of(&result));
    assert_eq!(
        text_of(&result),
        ThreadsResult {
            threads,
            ..Default::default()
        }
        .to_string()
    );
}

#[tokio::test]
async fn thread_snapshot_keeps_thread_order_when_stacks_arrive_out_of_order() {
    let threads: Vec<Thread> = (1..=3)
        .map(|id| Thread {
            id: id.into(),
            name: format!("thread-{id}"),
        })
        .collect();
    let fake = FakeSession::start(FakeControlPlane {
        stack_answer_order: threads.iter().rev().map(|thread| thread.id).collect(),
        threads,
        ..Default::default()
    })
    .await;

    let result = call_tool_e2e_with(fake.handler(), "debug_thread_snapshot", json!({}))
        .await
        .expect("the call itself must succeed at the MCP layer");

    let snapshot: Value =
        serde_json::from_str(text_of(&result)).expect("the snapshot must be JSON");
    let ids: Vec<Option<i64>> = snapshot["threads"]
        .as_array()
        .expect("the snapshot must list threads")
        .iter()
        .map(|thread| thread["id"].as_i64())
        .collect();
    assert_eq!(ids, [Some(1), Some(2), Some(3)], "got {snapshot:#}");
}

/// Call `threads` then `stack_trace` through a handler built from `toolset`
/// and return the expansions the control plane received.
async fn expansions_requested_by(toolset: Toolset) -> Vec<(&'static str, Expansion)> {
    let fake = FakeControlPlane {
        threads: vec![Thread {
            id: 1.into(),
            name: "main".to_owned(),
        }],
        ..Default::default()
    };
    let recorded = Arc::clone(&fake.expansions);
    let fake = FakeSession::start(fake).await;

    for (tool, arguments) in [
        ("debug_threads_command", json!({})),
        ("debug_stack_trace_command", json!({"thread_id": 1})),
    ] {
        let result = call_tool_e2e_with(fake.handler_with(toolset), tool, arguments)
            .await
            .expect("the call itself must succeed at the MCP layer");
        assert_eq!(result.is_error, Some(false), "{tool}: {}", text_of(&result));
    }

    recorded
        .lock()
        .expect("expansion recorder mutex should not be poisoned")
        .clone()
}

#[tokio::test]
async fn inspection_tools_request_the_expansion_their_toolset_can_use() {
    assert_eq!(
        expansions_requested_by(BuiltinToolset::Full.into()).await,
        [("threads", Expansion::ALL), ("stack_trace", Expansion::ALL)],
        "a toolset with every inspection tool should leave expansion to the proxy"
    );

    let without_scopes = Expansion {
        stack_trace: true,
        scopes: false,
        locals: false,
    };
    assert_eq!(
        expansions_requested_by(Toolset::Custom(DebugTool::Threads | DebugTool::StackTrace)).await,
        [("threads", without_scopes), ("stack_trace", without_scopes)],
        "without the scopes and variables tools, neither should be inlined"
    );
}

#[tokio::test]
async fn thread_snapshot_requests_no_expansion() {
    let fake = FakeControlPlane {
        threads: vec![Thread {
            id: 1.into(),
            name: "main".to_owned(),
        }],
        ..Default::default()
    };
    let recorded = Arc::clone(&fake.expansions);
    let fake = FakeSession::start(fake).await;

    let result = call_tool_e2e_with(fake.handler(), "debug_thread_snapshot", json!({}))
        .await
        .expect("the call itself must succeed at the MCP layer");
    assert_eq!(result.is_error, Some(false), "got {}", text_of(&result));

    assert_eq!(
        *recorded
            .lock()
            .expect("expansion recorder mutex should not be poisoned"),
        [
            ("threads", Expansion::NONE),
            ("stack_trace", Expansion::NONE)
        ],
        "the snapshot keeps only frames, so it should not pay for any expansion"
    );
}

// -- stack_trace: ThreadId, Option<i64> levels, Option<i64> start_frame --

#[tokio::test]
async fn stack_trace_integer_values() {
    let result = call_tool_e2e(
        "debug_stack_trace_command",
        json!({"thread_id": 4743, "levels": 40}),
    )
    .await;
    assert_params_accepted(&result, "integer thread_id + integer levels");
}

#[tokio::test]
async fn stack_trace_string_thread_id() {
    let result = call_tool_e2e("debug_stack_trace_command", json!({"thread_id": "4743"})).await;
    assert_params_accepted(&result, "string thread_id");
}

#[tokio::test]
async fn stack_trace_string_levels() {
    let result = call_tool_e2e(
        "debug_stack_trace_command",
        json!({"thread_id": 4743, "levels": "40"}),
    )
    .await;
    assert_params_accepted(&result, "string levels");
}

#[tokio::test]
async fn stack_trace_string_start_frame() {
    let result = call_tool_e2e(
        "debug_stack_trace_command",
        json!({"thread_id": 4743, "start_frame": "5"}),
    )
    .await;
    assert_params_accepted(&result, "string start_frame");
}

#[tokio::test]
async fn stack_trace_all_strings() {
    let result = call_tool_e2e(
        "debug_stack_trace_command",
        json!({"thread_id": "4743", "levels": "40", "start_frame": "5"}),
    )
    .await;
    assert_params_accepted(&result, "all string values");
}

// -- navigate: ThreadId --

#[tokio::test]
async fn navigate_string_thread_id() {
    let result = call_tool_e2e(
        "debug_navigate_command",
        json!({"thread_id": "1", "navigation_type": "continue"}),
    )
    .await;
    assert_params_accepted(&result, "string thread_id in navigate");
}

#[tokio::test]
async fn navigate_step_back() {
    let result = call_tool_e2e(
        "debug_navigate_command",
        json!({"thread_id": 1, "navigation_type": "step_back"}),
    )
    .await;
    assert_params_accepted(&result, "step_back navigation_type");
}

#[tokio::test]
async fn navigate_reverse_continue() {
    let result = call_tool_e2e(
        "debug_navigate_command",
        json!({"thread_id": 1, "navigation_type": "reverse_continue"}),
    )
    .await;
    assert_params_accepted(&result, "reverse_continue navigation_type");
}

// -- scopes: FrameId --

#[tokio::test]
async fn scopes_string_frame_id() {
    let result = call_tool_e2e("debug_scopes_command", json!({"frame_id": "42"})).await;
    assert_params_accepted(&result, "string frame_id in scopes");
}

// -- variables: VariablesReference --

#[tokio::test]
async fn variables_string_variables_reference() {
    let result = call_tool_e2e(
        "debug_variables_command",
        json!({"variables_reference": "100"}),
    )
    .await;
    assert_params_accepted(&result, "string variables_reference");
}

// -- set_variable: VariablesReference --

#[tokio::test]
async fn set_variable_string_variables_reference() {
    let result = call_tool_e2e(
        "debug_set_variable_command",
        json!({"variables_reference": "100", "name": "x", "value": "42"}),
    )
    .await;
    assert_params_accepted(&result, "string variables_reference in set_variable");
}

// -- evaluate: Option<FrameId> --

#[tokio::test]
async fn evaluate_string_frame_id() {
    let result = call_tool_e2e(
        "debug_evaluate_command",
        json!({"expression": "1+1", "frame_id": "5"}),
    )
    .await;
    assert_params_accepted(&result, "string frame_id in evaluate");
}

#[tokio::test]
async fn evaluate_integer_frame_id() {
    let result = call_tool_e2e(
        "debug_evaluate_command",
        json!({"expression": "1+1", "frame_id": 5}),
    )
    .await;
    assert_params_accepted(&result, "integer frame_id in evaluate");
}

#[tokio::test]
async fn evaluate_no_frame_id() {
    let result = call_tool_e2e("debug_evaluate_command", json!({"expression": "1+1"})).await;
    assert_params_accepted(&result, "omitted frame_id in evaluate");
}

// -- set_breakpoints: BreakpointSpec.line --

#[tokio::test]
async fn breakpoints_string_line() {
    let result = call_tool_e2e(
        "debug_set_breakpoints_command",
        json!({"source_path": "/tmp/test.py", "breakpoints": [{"line": "10"}]}),
    )
    .await;
    assert_params_accepted(&result, "string line in breakpoint spec");
}

#[tokio::test]
async fn breakpoints_integer_line() {
    let result = call_tool_e2e(
        "debug_set_breakpoints_command",
        json!({"source_path": "/tmp/test.py", "breakpoints": [{"line": 10}]}),
    )
    .await;
    assert_params_accepted(&result, "integer line in breakpoint spec");
}

// -- set_exception_breakpoints --

#[tokio::test]
async fn set_exception_breakpoints_filters_only() {
    let result = call_tool_e2e(
        "debug_set_exception_breakpoints_command",
        json!({"filters": ["raised"]}),
    )
    .await;
    assert_params_accepted(&result, "filters list with default clear_existing");
}

#[tokio::test]
async fn set_exception_breakpoints_with_clear_existing() {
    let result = call_tool_e2e(
        "debug_set_exception_breakpoints_command",
        json!({"filters": ["raised", "uncaught"], "clear_existing": true}),
    )
    .await;
    assert_params_accepted(&result, "filters + clear_existing");
}

#[tokio::test]
async fn set_exception_breakpoints_rejects_empty_filters_without_clear() {
    // Strict empty-input validation: empty filters + !clear is a
    // user/agent mistake, the tool must reject before reaching the
    // library no-op.
    let result = call_tool_e2e(
        "debug_set_exception_breakpoints_command",
        json!({"filters": [], "clear_existing": false}),
    )
    .await
    .expect("call should succeed at the MCP layer");
    assert_eq!(
        result.is_error,
        Some(true),
        "expected tool error for empty filters + !clear_existing"
    );
    let text = text_of(&result);
    assert!(
        text.contains("specify at least one filter") && text.contains("clear_existing: true"),
        "expected explanatory error message; got: {text}"
    );
}

#[tokio::test]
async fn set_exception_breakpoints_accepts_empty_filters_with_clear() {
    // Clear-all path: empty filters + clear_existing: true is the
    // documented way to disable all exception breakpoints. Should
    // pass parameter validation and reach the library.
    let result = call_tool_e2e(
        "debug_set_exception_breakpoints_command",
        json!({"filters": [], "clear_existing": true}),
    )
    .await;
    assert_params_accepted(&result, "empty filters + clear_existing: true (clear-all)");
}

// -- parse_address: hex with prefix, decimal without, junk --

#[test]
fn parse_address_hex_prefix() {
    assert_eq!(parse_address("0xDEADBEEF"), Some(0xDEAD_BEEF));
    assert_eq!(parse_address("0XdeadBEEF"), Some(0xDEAD_BEEF));
    assert_eq!(parse_address("0x0"), Some(0));
    assert_eq!(parse_address("0x7fff5fbff8a0"), Some(0x7fff5fbff8a0));
}

#[test]
fn parse_address_decimal_no_prefix() {
    // Per DAP spec, no 0x/0X prefix means decimal — "4660" must NOT parse as 0x4660.
    assert_eq!(parse_address("4660"), Some(4660));
    assert_eq!(parse_address("0"), Some(0));
}

#[test]
fn parse_address_invalid_returns_none() {
    assert_eq!(parse_address(""), None);
    assert_eq!(parse_address("0xZZ"), None);
    assert_eq!(parse_address("not a number"), None);
    assert_eq!(parse_address("12.34"), None);
    assert_eq!(parse_address("+10"), None);
    assert_eq!(parse_address("0x+10"), None);
    assert_eq!(parse_address("0X+f"), None);
}

// -- hex_string_to_bytes: prefixes, parity, ASCII, payload cap, parse failures --

#[test]
fn hex_string_to_bytes_happy() {
    assert_eq!(hex_string_to_bytes("48656C6C6F").unwrap(), b"Hello");
    assert_eq!(hex_string_to_bytes("").unwrap(), Vec::<u8>::new());
}

#[test]
fn hex_string_to_bytes_with_prefix() {
    assert_eq!(hex_string_to_bytes("0x4142").unwrap(), b"AB");
    assert_eq!(hex_string_to_bytes("0X4142").unwrap(), b"AB");
}

#[test]
fn hex_string_to_bytes_rejects_odd_length() {
    let err = hex_string_to_bytes("123").unwrap_err().to_string();
    assert!(err.contains("even number"), "got: {err}");
}

#[test]
fn hex_string_to_bytes_rejects_non_ascii() {
    let err = hex_string_to_bytes("é4").unwrap_err().to_string();
    assert!(err.contains("ASCII"), "got: {err}");
}

#[test]
fn hex_string_to_bytes_rejects_bad_digit() {
    let err = hex_string_to_bytes("ZZZZ").unwrap_err().to_string();
    assert!(err.contains("invalid hex"), "got: {err}");
    assert!(err.contains("position 0"), "got: {err}");
}

#[test]
fn hex_string_to_bytes_rejects_plus_sign() {
    for (input, expected_pos) in [
        ("+0", 0),
        ("+a", 0),
        ("0x+f", 0),
        ("0X+FFa", 0),
        ("FF9A+0", 4),
    ] {
        let Err(err) = hex_string_to_bytes(input) else {
            panic!("`{input}` must not parse as hex bytes");
        };
        let msg = err.to_string();
        assert!(
            msg.contains(&format!("invalid hex at position {expected_pos}")),
            "input={input:?}, got: {msg}"
        );
    }
}

#[test]
fn hex_string_to_bytes_rejects_oversized_payload() {
    // 2 hex chars = 1 byte; produce MAX_WRITE_BYTES + 1 bytes worth.
    let oversize = "AA".repeat(MAX_WRITE_BYTES + 1);
    let err = hex_string_to_bytes(&oversize).unwrap_err().to_string();
    assert!(err.contains("exceeds maximum"), "got: {err}");
}

#[test]
fn read_memory_requests_render_the_dap_wire_shape() {
    let request = RequestCommand::ReadMemory(ReadMemoryArguments {
        memory_reference: "0xdeadbeef".to_owned(),
        offset: Some(16),
        count: 64,
        extra: Default::default(),
    });
    assert_eq!(
        request.into_raw().expect("a DAP request should serialize"),
        (
            "readMemory".to_owned(),
            Some(json!({"memoryReference": "0xdeadbeef", "offset": 16, "count": 64}))
        )
    );
}

#[test]
fn read_memory_requests_omit_an_absent_offset() {
    let request = RequestCommand::ReadMemory(ReadMemoryArguments {
        memory_reference: "0xdeadbeef".to_owned(),
        offset: None,
        count: 64,
        extra: Default::default(),
    });
    assert_eq!(
        request
            .into_raw()
            .expect("a DAP request should serialize")
            .1,
        Some(json!({"memoryReference": "0xdeadbeef", "count": 64})),
        "an absent offset must not reach the adapter as an explicit null"
    );
}

#[test]
fn write_memory_requests_render_the_dap_wire_shape() {
    let request = RequestCommand::WriteMemory(WriteMemoryArguments {
        memory_reference: "0xdeadbeef".to_owned(),
        offset: None,
        allow_partial: None,
        data: "SGVsbG8=".to_owned(),
        extra: Default::default(),
    });
    assert_eq!(
        request.into_raw().expect("a DAP request should serialize"),
        (
            "writeMemory".to_owned(),
            Some(json!({"memoryReference": "0xdeadbeef", "data": "SGVsbG8="}))
        ),
        "allowPartial is not exposed by this tool and must stay off the wire"
    );
}

#[test]
fn read_byte_count_accepts_the_inclusive_range() {
    assert_eq!(ReadByteCount::try_new(1).expect("1 is in range").get(), 1);
    assert_eq!(
        ReadByteCount::try_new(MAX_READ_BYTES)
            .expect("the cap itself is in range")
            .get(),
        MAX_READ_BYTES
    );
}

#[test]
fn read_byte_count_rejects_zero_and_negative() {
    for count in [0, -1] {
        let err = ReadByteCount::try_new(count).unwrap_err().to_string();
        assert_eq!(err, format!("count must be > 0, got {count}"));
    }
}

#[test]
fn read_byte_count_rejects_above_the_cap() {
    let over = MAX_READ_BYTES + 1;
    let err = ReadByteCount::try_new(over).unwrap_err().to_string();
    assert_eq!(
        err,
        format!("count {over} exceeds maximum of {MAX_READ_BYTES} bytes")
    );
}

#[tokio::test]
async fn read_memory_rejects_a_zero_count_before_resolving_a_session() {
    let result = call_tool_e2e(
        "debug_read_memory_command",
        json!({"memory_reference": "0x1000", "count": 0}),
    )
    .await
    .expect("the call itself must succeed at the MCP layer");
    assert_eq!(result.is_error, Some(true));
    assert_eq!(text_of(&result), "count must be > 0, got 0");
}

#[tokio::test]
async fn write_memory_rejects_odd_length_data_before_resolving_a_session() {
    let result = call_tool_e2e(
        "debug_write_memory_command",
        json!({"memory_reference": "0x1000", "data": "ABC"}),
    )
    .await
    .expect("the call itself must succeed at the MCP layer");
    assert_eq!(result.is_error, Some(true));
    assert!(
        text_of(&result).contains("even number of digits"),
        "got {}",
        text_of(&result)
    );
}

// -- format_memory_read: header, ASCII sidebar, multi-chunk, decode failure, no-data --

fn make_body(
    address: &str,
    data: Option<&str>,
    unreadable_bytes: Option<i64>,
) -> ReadMemoryResponseBody {
    ReadMemoryResponseBody {
        address: address.to_string(),
        data: data.map(String::from),
        unreadable_bytes,
        ..Default::default()
    }
}

#[test]
fn format_memory_read_header_and_sidebar() {
    // "Hello World" + 5 nulls = 16 bytes, base64 = "SGVsbG8gV29ybGQAAAAAAA=="
    let body = make_body("0x7fff5fbff8a0", Some("SGVsbG8gV29ybGQAAAAAAA=="), None);
    let out = format_memory_read(&body).unwrap();
    assert!(out.starts_with("Memory at 0x7fff5fbff8a0 (16 bytes):\n"));
    assert!(
        out.contains("Hello World....."),
        "ASCII sidebar mismatch:\n{out}"
    );
    assert!(out.contains("0x00007FFF5FBFF8A0:"));
}

#[test]
fn format_memory_read_short_partial_row_padding() {
    // 5 bytes "Hello" → one short row, must still align ASCII sidebar.
    let body = make_body("0x10", Some("SGVsbG8="), None);
    let out = format_memory_read(&body).unwrap();
    assert!(out.contains("48 65 6C 6C 6F"));
    assert!(out.ends_with("Hello\n"));
}

#[test]
fn format_memory_read_decode_failure_is_err() {
    // "%%%" is not valid base64.
    let body = make_body("0x10", Some("%%%"), None);
    let err = format_memory_read(&body).unwrap_err().to_string();
    assert!(
        err.contains("0x10"),
        "error should reference address: {err}"
    );
}

#[test]
fn format_memory_read_no_data_with_unreadable_bytes() {
    let body = make_body("0x10", None, Some(8));
    let out = format_memory_read(&body).unwrap();
    assert_eq!(out, "Address: 0x10\n8 byte(s) unreadable.");
}

#[test]
fn format_memory_read_no_data_no_unreadable() {
    let body = make_body("0x10", None, None);
    let out = format_memory_read(&body).unwrap();
    assert_eq!(out, "Address: 0x10\nNo data returned.");
}

#[test]
fn format_memory_read_unparseable_address_uses_relative_offsets() {
    // Address that doesn't parse as hex or decimal — must not silently render as 0x0.
    let body = make_body("garbage", Some("SGVsbG8="), None);
    let out = format_memory_read(&body).unwrap();
    assert!(out.contains("Memory at garbage"));
    assert!(
        out.contains("+0x00000000:"),
        "should fall back to relative offsets:\n{out}"
    );
    assert!(!out.contains("0x0000000000000000:"));
}

// -- thread_snapshot: oversized responses are bounded and spilled --

#[tokio::test]
async fn thread_snapshot_response_is_bounded() {
    // Mirrors the private dapper_control_api::rendered_response::MAX_RESPONSE_SIZE.
    // Drift is self-detecting: a different production cap fails the prefix and
    // "showing first {}" assertions below.
    const MAX_RESPONSE_SIZE: usize = 100_000;

    let response = json!({
        "thread_count": 1,
        "total_thread_count": 1,
        // The thread-list flag (max_threads), unrelated to the byte cap under test.
        "truncated": false,
        "threads": [{"id": 1, "name": "x".repeat(2 * MAX_RESPONSE_SIZE)}],
    });
    let full_text = format!("{:#}", response);
    let result = McpHandler::finalize_thread_snapshot_response(response).await;
    let bounded_text = text_of(&result);

    // Recover and delete the spill file before asserting on its contents, so a
    // failing assertion cannot strand a 200 KB file in the user temp dir. The
    // truncation notice is rendered even when the spill IO fails, so echo it to
    // tell "spill failed" apart from "bounding never ran".
    let saved_path = bounded_text
        .rsplit_once("Full response saved to: ")
        .and_then(|(_, path)| path.strip_suffix(']'))
        .unwrap_or_else(|| {
            let notice = bounded_text
                .rsplit_once("\n\n[")
                .map_or("<none>", |(_, notice)| notice);
            panic!("oversized response must spill to a temp file; truncation notice was {notice}")
        });
    let saved_text = tokio::fs::read_to_string(saved_path).await;
    tokio::fs::remove_file(saved_path)
        .await
        .expect("spill file must be removable");
    let saved_text = saved_text.expect("spill file must be readable");

    assert_eq!(
        result.is_error,
        Some(false),
        "bounding a snapshot must not turn it into an error result"
    );
    assert!(
        bounded_text.starts_with(&full_text[..MAX_RESPONSE_SIZE]),
        "bounded text must reproduce the first {MAX_RESPONSE_SIZE} bytes verbatim"
    );
    assert!(
        bounded_text.contains(&format!(
            "Response truncated: {} bytes total, showing first {}",
            full_text.len(),
            MAX_RESPONSE_SIZE
        )),
        "bounded text must state the full size and the shown prefix size"
    );
    assert_eq!(
        saved_text.len(),
        full_text.len(),
        "spill file must hold the untruncated response"
    );
    assert!(
        saved_text == full_text,
        "spill file contents must match the untruncated response byte for byte"
    );
}

/// Negative case for the byte cap: an under-cap snapshot must pass through
/// untouched — no truncation notice, no spill file.
#[tokio::test]
async fn thread_snapshot_under_cap_response_is_unmodified() {
    let response = json!({
        "thread_count": 1,
        "total_thread_count": 1,
        "truncated": false,
        "threads": [{"id": 1, "name": "main"}],
    });
    let full_text = format!("{:#}", response);
    let result = McpHandler::finalize_thread_snapshot_response(response).await;
    assert_eq!(
        result.is_error,
        Some(false),
        "bounding a snapshot must not turn it into an error result"
    );
    assert_eq!(
        text_of(&result),
        full_text,
        "an under-cap snapshot must pass through verbatim, with no truncation notice"
    );
}

// -- thread_snapshot: include_stacks, stack_depth, max_threads --

#[tokio::test]
async fn thread_snapshot_no_params() {
    let result = call_tool_e2e("debug_thread_snapshot", json!({})).await;
    assert_params_accepted(&result, "thread_snapshot with no params (all defaults)");
}

#[tokio::test]
async fn thread_snapshot_integer_params() {
    let result = call_tool_e2e(
        "debug_thread_snapshot",
        json!({"include_stacks": true, "stack_depth": 20, "max_threads": 100}),
    )
    .await;
    assert_params_accepted(&result, "thread_snapshot with integer params");
}

#[tokio::test]
async fn thread_snapshot_string_numeric_params() {
    let result = call_tool_e2e(
        "debug_thread_snapshot",
        json!({"stack_depth": "20", "max_threads": "100"}),
    )
    .await;
    assert_params_accepted(&result, "thread_snapshot with string-encoded integers");
}

#[test]
fn thread_snapshot_request_defaults() {
    let req: ThreadSnapshotRequest = from_value(json!({})).unwrap();
    assert!(req.include_stacks, "include_stacks defaults to true");
    assert_eq!(req.stack_depth, 10, "stack_depth defaults to 10");
    assert_eq!(req.max_threads, 50, "max_threads defaults to 50");
}

#[test]
fn thread_snapshot_request_explicit() {
    let req: ThreadSnapshotRequest =
        from_value(json!({"include_stacks": false, "stack_depth": 5, "max_threads": 10})).unwrap();
    assert!(!req.include_stacks);
    assert_eq!(req.stack_depth, 5);
    assert_eq!(req.max_threads, 10);
}

/// Hard caps protect against pathological inputs even if the deserializer accepts them.
#[test]
fn thread_snapshot_clamping_constants() {
    // Large requested values are clamped to MAX_STACK_DEPTH / MAX_THREADS_HARD_CAP rather than
    // passed through to the adapter — asserted against the same function debug_thread_snapshot
    // uses.
    let req: ThreadSnapshotRequest = serde_json::from_value(json!({
        "stack_depth": 100_000,
        "max_threads": 100_000,
    }))
    .unwrap();
    let (clamped_depth, clamped_threads) = clamp_snapshot_limits(&req);
    assert_eq!(
        clamped_depth, MAX_STACK_DEPTH,
        "stack_depth must clamp to MAX_STACK_DEPTH"
    );
    assert_eq!(
        clamped_threads, MAX_THREADS_HARD_CAP,
        "max_threads must clamp to MAX_THREADS_HARD_CAP"
    );

    // Negative / zero requests floor at 1, not 0 (avoids empty stack request).
    let req: ThreadSnapshotRequest = serde_json::from_value(json!({
        "stack_depth": 0,
        "max_threads": 0,
    }))
    .unwrap();
    let (floored_depth, floored_threads) = clamp_snapshot_limits(&req);
    assert_eq!(floored_depth, 1, "stack_depth of 0 must floor at 1");
    assert_eq!(floored_threads, 1, "max_threads of 0 must floor at 1");
}

/// The toolset filter in `McpHandler::new` matches router keys (derived
/// from `#[tool]` method names) against `DebugTool` strum names. A
/// mismatch silently strips the tool from every toolset, so pin the two
/// lists to each other in both directions.
#[test]
fn tool_routes_and_debug_tool_variants_match() {
    use strum::VariantNames;

    let router = all_tool_routes();
    for name in router.map.keys() {
        assert!(
            DebugTool::VARIANTS.contains(&name.as_ref()),
            "tool '{name}' has no DebugTool variant and would be stripped from every toolset"
        );
    }
    for variant in DebugTool::VARIANTS {
        assert!(
            router.map.contains_key(*variant),
            "DebugTool variant '{variant}' has no #[tool] route — typo in the strum name?"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn debug_read_memory_command_bounds_oversized_hex_dumps() {
    use tracing_subscriber::layer::SubscriberExt as _;

    let raw = vec![0x41u8; 32 * 1024];
    let encoded = base64::engine::general_purpose::STANDARD.encode(&raw);
    let fake = FakeSession::start(FakeControlPlane {
        dap_result: Some(RawDapResult {
            body: ResponseBody::ReadMemory(Some(ReadMemoryResponseBody {
                address: "0x1000".to_owned(),
                data: Some(encoded),
                unreadable_bytes: None,
                extra: Default::default(),
            })),
            event: None,
            extra: Default::default(),
        }),
        ..Default::default()
    })
    .await;

    let captured = CapturedEvents::default();
    let guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(captured.clone()));
    let result = call_tool_e2e_with(
        fake.handler(),
        "debug_read_memory_command",
        json!({"memory_reference": "0x1000", "count": 32768}),
    )
    .await
    .expect("read_memory MCP call should succeed");
    drop(guard);

    let text = text_of(&result);
    assert_eq!(result.is_error, Some(false));
    assert!(
        text.contains("Response truncated:"),
        "oversized memory dump must be truncated; got len {}",
        text.len()
    );
    if let Some((_, path)) = text.rsplit_once("Full response saved to: ")
        && let Some(path) = path.strip_suffix(']')
    {
        let full = tokio::fs::read_to_string(path)
            .await
            .expect("spill file must be readable");
        let _ = tokio::fs::remove_file(path).await;
        assert!(full.contains("Memory at 0x1000 (32768 bytes):"));
    } else {
        panic!("oversized memory dump should spill to a temp file");
    }

    let events = captured.events();
    let event = find_event(&events, "tool_call");
    assert_eq!(
        event_field(event, "truncated"),
        Some("true"),
        "truncated read_memory response must flag truncated=true; got {event}"
    );
}
