// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

mod call_info;
pub use call_info::CallInfo;

mod grpc;
pub use grpc::AccessControl;
pub use grpc::ControlPlaneServer;
pub use grpc::DapperControlPlaneClient;
pub use grpc::DeniedByAccessPolicy;
pub use grpc::RejectedByDebugger;
pub use grpc::is_session_mismatch;
pub use grpc::is_transport_disconnect;
pub use grpc::resolve_unique_session;
pub use grpc::serve;
pub use grpc::serve_with_session;

mod enforced;

#[cfg(test)]
mod test_log;

mod envelope;

mod response_context_output;

mod control_plane_result;
pub use control_plane_result::ControlPlaneResult;

mod render;
pub use render::render;

mod rendered_response;
pub use rendered_response::RenderedResponse;

mod protocol;
pub use dapper_session::observation::CallGuard;
pub use protocol::DapperControlPlane;

mod target;
pub use target::BreakpointArg;
pub use target::SessionTarget;
