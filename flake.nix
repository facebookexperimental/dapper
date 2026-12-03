# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is licensed under the MIT license found in the
# LICENSE file in the root directory of this source tree.

{
  description = "Dapper, a Debug Adapter Protocol proxy for collaborative and agent debugging";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;

      eachSystem =
        f:
        lib.genAttrs [
          "x86_64-linux"
          "aarch64-linux"
          "aarch64-darwin"
        ] (system: f nixpkgs.legacyPackages.${system});

      workspace = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace;

      src = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions (
          [
            ./Cargo.toml
            ./Cargo.lock
            ./rustfmt.toml
          ]
          ++ map (member: ./. + "/${member}") workspace.members
        );
      };

      cargoLock = {
        lockFile = ./Cargo.lock;
        allowBuiltinFetchGit = true;
      };

      # Stable rustfmt ignores the import options in `rustfmt.toml`.
      nightlyRustfmt = pkgs: pkgs.rustfmt.override { asNightly = true; };

      pythonWithDebugpy = pkgs: pkgs.python3.withPackages (ps: [ ps.debugpy ]);

      cargoCheck =
        pkgs:
        {
          name,
          nativeBuildInputs ? [ ],
          command,
        }:
        pkgs.stdenv.mkDerivation {
          name = "dapper-${name}";
          inherit src;
          cargoDeps = pkgs.rustPlatform.importCargoLock cargoLock;
          nativeBuildInputs = [
            pkgs.rustPlatform.cargoSetupHook
            pkgs.cargo
            pkgs.rustc
            pkgs.writableTmpDirAsHomeHook
          ]
          ++ nativeBuildInputs;
          # The tests listen on loopback, which the macOS build sandbox blocks by default.
          __darwinAllowLocalNetworking = true;
          buildPhase = ''
            runHook preBuild
            ${command}
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            touch $out
            runHook postInstall
          '';
        };
    in
    {
      packages = eachSystem (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "dapper";
          version = (builtins.fromTOML (builtins.readFile ./dapper_cli/Cargo.toml)).package.version;
          inherit src cargoLock;
          cargoBuildFlags = [
            "--package"
            "dapper_cli"
            "--bin"
            "dapper"
          ];
          doCheck = false;
          meta = {
            description = "Debug Adapter Protocol proxy for collaborative and agent debugging";
            homepage = "https://github.com/facebookexperimental/dapper";
            license = lib.licenses.mit;
            mainProgram = "dapper";
          };
        };
      });

      checks = eachSystem (
        pkgs:
        let
          check = cargoCheck pkgs;
          inherit (pkgs.stdenv.hostPlatform) isLinux;
        in
        {
          package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
          fmt = check {
            name = "fmt";
            nativeBuildInputs = [ (nightlyRustfmt pkgs) ];
            command = "cargo fmt --all -- --check";
          };
          clippy = check {
            name = "clippy";
            nativeBuildInputs = [ pkgs.clippy ];
            command = "cargo clippy --workspace --locked -- -D warnings";
          };
          tests = check {
            name = "tests";
            command = "cargo test --workspace --locked";
          };
          # The build sandbox cannot reach the system debugserver that nixpkgs' lldb uses on macOS.
          e2e = check {
            name = "e2e";
            nativeBuildInputs = [
              (pythonWithDebugpy pkgs)
              pkgs.clang
            ]
            ++ lib.optional isLinux pkgs.lldb;
            command = "python3 tests/run.py --require-profile debugpy ${lib.optionalString isLinux "--require-profile lldb"}";
          };
        }
      );

      devShells = eachSystem (pkgs: {
        default = pkgs.mkShell {
          packages = [
            pkgs.cargo
            pkgs.rustc
            pkgs.clippy
            (nightlyRustfmt pkgs)
            pkgs.rust-analyzer
            (pythonWithDebugpy pkgs)
            pkgs.clang
            pkgs.lldb
          ];
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });
    };
}
