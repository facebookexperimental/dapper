// Copyright (c) Meta Platforms, Inc. and affiliates.
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

fn main() -> std::io::Result<()> {
    let proto_file = "control.proto";
    println!("cargo:rerun-if-changed={}", proto_file);
    println!("cargo:rerun-if-env-changed=PROTOC");
    println!("cargo:rerun-if-env-changed=PROTOC_INCLUDE");

    setup_protoc_env()?;

    let tonic = tonic_prost_build::configure();
    tonic.compile_protos(&[proto_file], &["."] /* includes */)
}

fn setup_protoc_env() -> std::io::Result<()> {
    if std::env::var_os("PROTOC").is_some() {
        return Ok(());
    }

    let protoc_bin = protoc_bin_vendored::protoc_bin_path().map_err(std::io::Error::other)?;
    // SAFETY: build.rs runs single-threaded, so set_var is safe here.
    unsafe {
        std::env::set_var("PROTOC", protoc_bin);
    }

    if std::env::var_os("PROTOC_INCLUDE").is_none() {
        let protoc_inc = protoc_bin_vendored::include_path().map_err(std::io::Error::other)?;
        // protoc requires canonicalized include paths.
        let protoc_inc = protoc_inc.canonicalize()?;
        // SAFETY: build.rs runs single-threaded, so set_var is safe here.
        unsafe {
            std::env::set_var("PROTOC_INCLUDE", protoc_inc);
        }
    }

    Ok(())
}
