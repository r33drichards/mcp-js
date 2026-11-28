{ crane, pkgs, rustToolchain, rustyV8Archive }:
let
  craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
  inherit (pkgs) lib;

  # Preserve the standalone server lock and the existing fixed-output vendor
  # fetch, including its workspace-inherited metadata fixes. Crane consumes a
  # config.toml at the root of its vendor directory with absolute store paths.
  serverVendor = (pkgs.callPackage ./fetch-cargo-vendor.nix {
    cargo = rustToolchain;
  } {
    src = ../server;
    # The staging output includes a copy of the standalone Cargo.lock.
    hash = "sha256-URyO2kl8iMo0sJZ34+ti74O6sZvBGNQQu/oTWXE1IY8=";
  });
  serverVendorDir = pkgs.runCommand "mcp-js-crane-vendor" { } ''
    mkdir -p "$out"
    for source in ${serverVendor}/source-*; do
      ln -s "$source" "$out/"
    done
    substitute ${serverVendor}/.cargo/config.toml "$out/config.toml" \
      --replace-fail '@vendor@' "$out"
  '';

  serverCommon = {
    pname = "mcp-js-server";
    version = "0.1.0";
    src = ../server;
    cargoVendorDir = serverVendorDir;
    nativeBuildInputs = with pkgs; [ clang git llvmPackages.bintools pkg-config ];
    buildInputs = [ pkgs.openssl ];
    LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
    RUSTY_V8_ARCHIVE = "${rustyV8Archive}";
    # Keep networked integration tests in the existing CI and NixOS VM checks.
    doCheck = false;
  };
  serverDeps = craneLib.buildDepsOnly (builtins.removeAttrs serverCommon [ "src" ] // {
    dummySrc = craneLib.mkDummySrc {
      inherit (serverCommon) src;
      # Downstream dependencies need the real API of this local registry patch.
      extraDummyScript = ''
        rm -rf "$out/vendor/url"
        mkdir -p "$out/vendor"
        cp -R ${../server/vendor/url} "$out/vendor/url"
      '';
    };
  });

  # The runner is its own Cargo workspace and imports these shared sources.
  # Keep the relative paths without making unrelated server code an input.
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
      # Crane preserves only a root Cargo.lock by default. This workspace
      # lives below the shared source root and Cargo runs from that directory.
      extraDummyScript = ''
        cp ${../scheduler-runner/Cargo.lock} "$out/scheduler-runner/Cargo.lock"
      '';
    };
  });
in {
  inherit serverVendorDir serverDeps runnerDeps;

  server = craneLib.buildPackage (serverCommon // {
    cargoArtifacts = serverDeps;
    # Both default and docs-tools expose this build, including the generators.
    cargoBuildExtraArgs = "--bins";
    meta.mainProgram = "server";
  });

  schedulerRunner = craneLib.buildPackage (runnerCommon // {
    cargoArtifacts = runnerDeps;
    meta.mainProgram = "mcp-js-scheduler-runner";
  });
}
