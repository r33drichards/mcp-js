{ crane, pkgs, rustToolchain, rustyV8Archive }:
let
  craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
  inherit (pkgs) lib;

  serverSrc = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../server
      ../mcp-v8-client
      ../mcp-v8-uniffi
      ../mcp-v8-uniffi-python
    ];
  };
  serverVendorDir = craneLib.vendorCargoDeps {
    cargoLock = ../Cargo.lock;
  };

  serverCommon = {
    pname = "mcp-js-server";
    version = "0.1.0";
    src = serverSrc;
    cargoExtraArgs = "--locked -p server";
    cargoVendorDir = serverVendorDir;
    nativeBuildInputs = with pkgs; [ clang git llvmPackages.bintools pkg-config ];
    buildInputs = [ pkgs.openssl ];
    LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
    RUSTY_V8_ARCHIVE = "${rustyV8Archive}";
    doCheck = false;
  };
  serverDeps = craneLib.buildDepsOnly (builtins.removeAttrs serverCommon [ "src" ] // {
    dummySrc = craneLib.mkDummySrc {
      inherit (serverCommon) src;
      extraDummyScript = ''
        rm -rf "$out/server/vendor/url"
        mkdir -p "$out/server/vendor"
        cp -R ${../server/vendor/url} "$out/server/vendor/url"
      '';
    };
  });

  runnerSrc = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../scheduler-runner
      ../scheduler-core
      ../server/src/cluster.rs
      ../server/src/scheduled_protocol.rs
      ../server/src/scheduled_worker.rs
    ];
  };
  runnerCommon = {
    pname = "mcp-js-scheduler-runner";
    version = "0.1.0";
    src = runnerSrc;
    postUnpack = ''sourceRoot="$sourceRoot/scheduler-runner"'';
    cargoVendorDir = craneLib.vendorCargoDeps {
      cargoLock = ../scheduler-runner/Cargo.lock;
    };
    nativeBuildInputs = [ pkgs.pkg-config ];
    buildInputs = [ pkgs.openssl ];
    doCheck = false;
  };
  runnerDeps = craneLib.buildDepsOnly (builtins.removeAttrs runnerCommon [ "src" ] // {
    dummySrc = craneLib.mkDummySrc {
      src = runnerSrc;
      extraDummyScript = ''
        cp ${../scheduler-runner/Cargo.lock} "$out/scheduler-runner/Cargo.lock"
      '';
    };
  });
in {
  inherit serverVendorDir serverDeps runnerDeps;

  server = craneLib.buildPackage (serverCommon // {
    cargoArtifacts = serverDeps;
    cargoBuildExtraArgs = "--bins";
    meta.mainProgram = "server";
  });

  schedulerRunner = craneLib.buildPackage (runnerCommon // {
    cargoArtifacts = runnerDeps;
    meta.mainProgram = "mcp-js-scheduler-runner";
  });
}
