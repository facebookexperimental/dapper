// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

use dapper_config::DapperConfig;
use dapper_control_api::CallInfo;
use dapper_control_api::DapperControlPlaneClient;
use dapper_dap_protocol::data_types::Seq;
use dapper_dap_protocol::enums::StoppedReason;
use dapper_dap_protocol::events::EventKind;
use dapper_dap_protocol::events::OutputEventBody;
use dapper_dap_protocol::events::StoppedEventBody;
use dapper_dap_protocol::protocol::Event;
use dapper_dap_protocol::protocol::Message;
use dapper_dap_protocol::protocol::Response;
use dapper_dap_protocol::responses::ResponseBody;
use dapper_proxy_server::observation::Evidence;
use dapper_proxy_server::observation::Observation;
use dapper_proxy_server::observation::Origin;
use dapper_session::config::AccessConfig;
use dapper_session::observation::CallOutcome;

use super::*;

#[tokio::test]
async fn rpc_intent_dispatch_and_reply_are_joined_without_consuming_output() {
    tokio::time::timeout(Duration::from_secs(10), exercise())
        .await
        .expect("observation must not stall the RPC or shutdown");
}

async fn exercise() {
    let policy = AccessConfig {
        allow: vec!["minimal".parse().unwrap()],
    }
    .policy();
    let mut harness = setup_harness(DapperConfig::default(), None, Some(policy.into())).await;
    let reader = harness
        .service
        .proxy_client
        .debug_session_tracker()
        .observation_reader()
        .unwrap();
    let server = dapper_control_api::serve(None, (*harness.service).clone(), policy)
        .await
        .unwrap();
    let client = DapperControlPlaneClient::for_port(server.port).with_call_info(CallInfo {
        caller: Some("agent".into()),
        reason: Some("find the caller".into()),
    });
    let before = reader.latest().await;
    for event in [
        EventKind::Stopped(StoppedEventBody {
            thread_id: Some(ThreadId(1)),
            all_threads_stopped: Some(true),
            reason: StoppedReason::Breakpoint,
            ..Default::default()
        }),
        EventKind::Output(OutputEventBody {
            output: "sentinel\n".into(),
            ..Default::default()
        }),
    ] {
        harness
            .adapter
            .send(Event::new(event).into())
            .await
            .unwrap();
        assert!(matches!(
            harness.main_client.recv().await.unwrap(),
            Some(Message::Event(_))
        ));
    }
    let threads = tokio::spawn(async move { client.threads(Expansion::NONE).await.unwrap() });
    let Some(Message::Request(req)) = harness.adapter.recv().await.unwrap() else {
        panic!("expected threads")
    };
    assert!(matches!(req.command, RequestCommand::Threads));
    let mut live = reader.latest().await;
    while live.current.active.is_empty() {
        live = reader.changed(&live).await;
    }
    let Observation::Started {
        id,
        kind: CallKind::Threads,
        labels: Labels::Visible { caller, reason },
    } = &live.current.active[0].observation
    else {
        panic!("missing active call")
    };
    assert_eq!(caller.as_deref(), Some("agent"));
    assert_eq!(reason.as_deref(), Some("find the caller"));
    harness
        .adapter
        .send(
            Response {
                seq: Seq(3),
                request_seq: req.seq,
                success: true,
                message: None,
                body: ResponseBody::Threads(Default::default()),
            }
            .into(),
        )
        .await
        .unwrap();
    let context = threads.await.unwrap().context.unwrap();
    assert_eq!(context.output.total_count, 1);
    assert_eq!(context.output.head[0].output, "sentinel\n");
    let mut done = reader.latest().await;
    while !done.current.active.is_empty() {
        done = reader.changed(&done).await;
    }
    let page = reader.after(&before.position, 16, 65536).await.unwrap();
    let events: Vec<_> = page.iter().map(|entry| &entry.observation).collect();
    let [
        Observation::Execution(_),
        Observation::Started { .. },
        Observation::Dispatch {
            origin: Origin::Call { id: call, .. },
            seq,
            ..
        },
        Observation::Reply {
            seq: reply,
            evidence: Evidence::Read(_),
            ..
        },
        Observation::Finished {
            id: finished,
            outcome: CallOutcome::Returned,
        },
    ] = events.as_slice()
    else {
        panic!("unexpected observation order: {events:?}")
    };
    assert_eq!((call, finished), (id, id));
    assert_eq!((*seq, *reply), (req.seq, req.seq));

    let status = DapperControlPlaneClient::for_port(server.port)
        .status()
        .await
        .unwrap();
    assert!(status.context.unwrap().output.is_empty());
    server.shutdown(Duration::from_secs(1)).await;
    drop((harness.service, harness.main_client, harness.adapter));
    harness.proxy_handle.await.unwrap().unwrap();
    while !done.closed {
        done = reader.changed(&done).await;
    }
    assert!(done.current.active.is_empty());
    if let Some(path) = context.output_history_file {
        tokio::fs::remove_file(path).await.unwrap();
    }
}
