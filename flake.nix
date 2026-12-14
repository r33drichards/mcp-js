{
  description = "MCP JS – JavaScript execution over the Model Context Protocol";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # v0.21.3 supports the current nixpkgs pin (25.05). The separate
    # comparison harness uses its own newer nixpkgs and Crane pair.
    crane.url = "github:ipetkov/crane/v0.21.3";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, crane, nixpkgs, flake-utils, rust-overlay, ... }:
    let
      # NixOS module – importable by any NixOS configuration
      nixosModules.mcp-js = import ./nix/module.nix;
    in
    (flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };

        # Single Rust toolchain used for both building and development.
        # Using stable latest ensures all deps (including SWC) compile,
        # while rust-overlay keeps it consistent across nix build & nix develop.
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rustfmt" "clippy" ];
        };

        # Nightly toolchain for cargo-fuzz (requires -Z flags)
        rustNightly = pkgs.rust-bin.nightly.latest.default.override {
          extensions = [ "rust-src" "rustfmt" "clippy" ];
        };

        docsPython = pkgs.python3.withPackages (
          ps: with ps; [
            mkdocs
            mkdocs-mermaid2-plugin
          ]
        );

        # Pre-fetched rusty_v8 static library.
        # The v8 crate's build.rs tries to download this at build time,
        # which fails inside the Nix sandbox and on network-restricted
        # CI runners.  Pre-fetching and setting RUSTY_V8_ARCHIVE avoids
        # any network access during build.
        rustyV8Version = (builtins.fromJSON (builtins.readFile ./patches/v8-sandbox.json)).rusty_v8.version;
        rustyV8Target = {
          "x86_64-linux"   = "x86_64-unknown-linux-gnu";
          "aarch64-linux"  = "aarch64-unknown-linux-gnu";
          "x86_64-darwin"  = "x86_64-apple-darwin";
          "aarch64-darwin" = "aarch64-apple-darwin";
        }.${system};
        rustyV8Archive = pkgs.fetchurl {
          url = "https://github.com/denoland/rusty_v8/releases/download/v${rustyV8Version}/librusty_v8_release_${rustyV8Target}.a.gz";
          hash = {
            "x86_64-linux"   = "sha256-tmg+mvy3f72MssOs9F001SApqyFrMyUiyVF5wS8P7Tw=";
            "aarch64-linux"  = "sha256-xAGWu/GCUy5YP2W32vAZb9uzNU5vrFmzHQU5wg+THz0=";
            "x86_64-darwin"  = "sha256-BMvBw2xM1UWcVASXddkoiTN8adk2+wsBH5sm8dRUYQ0=";
            "aarch64-darwin" = "sha256-pKVIREStS18Q3HvtFBI23Z2+q/IAbRRSDxm5NdTbQic=";
          }.${system};
        };

        comparison = import ./nix/benchmarks/crane.nix {
          inherit rustToolchain rustyV8Archive system;
          sourceInputs = [ self.outPath nixpkgs.outPath rust-overlay.outPath
            flake-utils.outPath flake-utils.inputs.systems.outPath ];
        };

        rustPackages = import ./nix/rust-packages.nix {
          inherit crane pkgs rustToolchain rustyV8Archive;
        };
        docsTools = rustPackages.server;

        npmClient = pkgs.buildNpmPackage {
          pname = "mcp-js-client-npm";
          version = "0.1.0";
          src = ./clients/typescript;

          npmDeps = pkgs.importNpmLock {
            npmRoot = ./clients/typescript;
          };
          npmConfigHook = pkgs.importNpmLock.npmConfigHook;

          npmBuildScript = "build";
          installPhase = ''
            runHook preInstall
            mkdir -p "$out"
            npm pack --pack-destination "$out"
            runHook postInstall
          '';
        };

        widdershins = pkgs.buildNpmPackage {
          pname = "widdershins";
          version = "4.0.1";
          src = ./tools/widdershins;

          npmDeps = pkgs.importNpmLock {
            npmRoot = ./tools/widdershins;
          };
          npmConfigHook = pkgs.importNpmLock.npmConfigHook;

          dontNpmBuild = true;
          nativeBuildInputs = [ pkgs.makeWrapper ];

          installPhase = ''
            runHook preInstall

            mkdir -p "$out/libexec/widdershins" "$out/bin"
            cp package.json package-lock.json "$out/libexec/widdershins/"
            cp -R node_modules "$out/libexec/widdershins/"

            makeWrapper ${pkgs.nodejs}/bin/node "$out/bin/widdershins" \
              --add-flags "$out/libexec/widdershins/node_modules/widdershins/widdershins.js"

            runHook postInstall
          '';
        };

        docsGenerationCommands = ''
          export HOME="$TMPDIR/home"
          mkdir -p "$HOME"

          server --print-openapi > openapi.json
          cp openapi.json mcp-v8-client/openapi.json
          python3 scripts/generate_http_api_reference.py
          generate-cli-markdown > site-docs/reference/cli-flags.md
          generate-config-markdown > site-docs/reference/config-file.md
          generate-mcp-tools-markdown > site-docs/reference/mcp-tools.md
          generate-nix-options > nix/options.nix
        '';
      in {
        devShells = {
          # Keep llvm-cov and llvm-profdata matched to the compiler without
          # adding the LLVM tools to the release builds or normal test shell.
          coverage =
            let
              toolchain = pkgs.rust-bin.stable.latest.minimal.override {
                extensions = [ "llvm-tools-preview" ];
              };
              llvmBin = "${toolchain}/lib/rustlib/${rustyV8Target}/bin";
              shell = import ./shell.nix {
                inherit pkgs rustyV8Archive;
                rustToolchain = toolchain;
              };
            in shell.overrideAttrs (_: {
              # cargo-llvm-cov cannot infer these paths from the Nix rustc wrapper.
              LLVM_COV = "${llvmBin}/llvm-cov";
              LLVM_PROFDATA = "${llvmBin}/llvm-profdata";
            });
          default = import ./shell.nix { inherit pkgs rustToolchain rustyV8Archive; };
          fuzz = import ./shell.nix { inherit pkgs rustyV8Archive; rustToolchain = rustNightly; };
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          v8-sandbox = import ./nix/v8-sandbox.nix { inherit pkgs rustToolchain; };
          musl-sdk = import ./nix/musl-sdk-shell.nix {
            inherit pkgs rustToolchain rustyV8Version;
          };
        };

        # SQLite compiled to WASM via Emscripten — used by the sqlite-wasm example.
        packages.sqlite-wasm = import ./nix/sqlite-wasm.nix { inherit pkgs; };
        packages.docs-tools = docsTools;
        packages.npm-client = npmClient;
        packages.widdershins = widdershins;

        packages.benchmark-nix = comparison.benchmark-nix;
        packages.benchmark-config = comparison.benchmark-config;
        packages.benchmark-source-roots = comparison.benchmark-source-roots;
        packages.benchmark-deps = comparison.benchmark-deps;
        packages.benchmark-tests = comparison.benchmark-tests;
        packages.benchmark-runner = comparison.benchmark-runner;

        packages.scheduler-runner = rustPackages.schedulerRunner;
        packages.default = rustPackages.server;
        # Build-time outputs are not in the server's runtime closure. Publish
        # them explicitly so a source edit can reuse the cached dependencies.
        packages.server-vendor = rustPackages.serverVendorDir;
        packages.server-deps = rustPackages.serverDeps;
        packages.scheduler-runner-deps = rustPackages.runnerDeps;

        packages.docs = pkgs.stdenvNoCC.mkDerivation {
          pname = "mcp-js-docs";
          version = "0.1.0";
          src = self;

          nativeBuildInputs = [
            docsTools
            docsPython
            widdershins
          ];

          dontConfigure = true;
          strictDeps = true;

          buildPhase = ''
            runHook preBuild

            ${docsGenerationCommands}
            python3 -m mkdocs build --strict

            runHook postBuild
          '';

          installPhase = ''
            runHook preInstall
            cp -R site "$out"
            runHook postInstall
          '';
        };
      }
    )) // {
      inherit nixosModules;

      # NixOS integration test – run with:
      #   nix build .#checks.x86_64-linux.cluster-test
      checks.x86_64-linux =
        let
          pkgs = import nixpkgs {
            system = "x86_64-linux";
            overlays = [ rust-overlay.overlays.default ];
          };
          docsPython = pkgs.python3.withPackages (
            ps: with ps; [
              mkdocs
              mkdocs-mermaid2-plugin
            ]
          );
        in {
          http-functions-test = pkgs.nixosTest (import ./tests/nixos/http-functions.nix {
            inherit pkgs;
            mcp-js = self.packages.x86_64-linux.default;
          });
          http-functions-cluster-test = pkgs.nixosTest (import ./tests/nixos/http-functions-cluster.nix {
            inherit pkgs;
            mcp-js = self.packages.x86_64-linux.default;
          });
          scheduler-disable-test = pkgs.nixosTest (import ./tests/nixos/scheduler.nix {
            inherit pkgs;
            mcp-js = self.packages.x86_64-linux.default;
            scheduler-runner = self.packages.x86_64-linux.scheduler-runner;
            scenario = "disable";
          });
          scheduler-cancellation-test = pkgs.nixosTest (import ./tests/nixos/scheduler.nix {
            inherit pkgs;
            mcp-js = self.packages.x86_64-linux.default;
            scheduler-runner = self.packages.x86_64-linux.scheduler-runner;
            scenario = "cancellation";
          });
          scheduler-disabled-cancellation-test = pkgs.nixosTest (import ./tests/nixos/scheduler.nix {
            inherit pkgs;
            mcp-js = self.packages.x86_64-linux.default;
            scheduler-runner = self.packages.x86_64-linux.scheduler-runner;
            scenario = "disabled-cancellation";
          });
          cluster-test = pkgs.nixosTest (import ./tests/nixos/cluster.nix {
            inherit pkgs;
            mcp-js = self.packages.x86_64-linux.default;
          });
          load-balancing-test = pkgs.nixosTest (import ./tests/nixos/load-balancing.nix {
            inherit pkgs;
            mcp-js = self.packages.x86_64-linux.default;
          });
          fetch-opa-test = pkgs.nixosTest (import ./tests/nixos/fetch-opa.nix {
            inherit pkgs;
            mcp-js = self.packages.x86_64-linux.default;
          });
          fs-opa-test = pkgs.nixosTest (import ./tests/nixos/fs-opa.nix {
            inherit pkgs;
            mcp-js = self.packages.x86_64-linux.default;
          });
          exec-opa-test = pkgs.nixosTest (import ./tests/nixos/exec-opa.nix {
            inherit pkgs;
            mcp-js = self.packages.x86_64-linux.default;
          });
          isomorphic-git-test = pkgs.nixosTest (import ./tests/nixos/isomorphic-git.nix {
            inherit pkgs;
            mcp-js = self.packages.x86_64-linux.default;
          });
          docs-oauth-contract-check = pkgs.stdenvNoCC.mkDerivation {
            pname = "mcp-js-docs-oauth-contract-check";
            version = "0.1.0";
            src = self;

            nativeBuildInputs = [ pkgs.gnugrep ];

            dontUnpack = true;
            dontConfigure = true;
            strictDeps = true;

            buildPhase = ''
              runHook preBuild
              ${pkgs.bash}/bin/bash "$src/scripts/check-oauth-docs.sh" "$src"
              runHook postBuild
            '';

            installPhase = ''
              runHook preInstall
              mkdir -p "$out"
              touch "$out/passed"
              runHook postInstall
            '';
          };

          docs-generated-check = pkgs.stdenvNoCC.mkDerivation {
            pname = "mcp-js-docs-generated-check";
            version = "0.1.0";
            src = self;

            nativeBuildInputs = [
              self.packages.x86_64-linux.docs-tools
              docsPython
              self.packages.x86_64-linux.widdershins
            ];

            dontConfigure = true;
            strictDeps = true;

            buildPhase = ''
              runHook preBuild

              cp -R --no-preserve=mode,ownership "$src"/. repo
              chmod -R u+w repo
              cd repo

              cp openapi.json "$TMPDIR/openapi.json.orig"
              cp mcp-v8-client/openapi.json "$TMPDIR/client-openapi.json.orig"
              cp site-docs/reference/http-api.md "$TMPDIR/http-api.md.orig"
              cp site-docs/reference/cli-flags.md "$TMPDIR/cli-flags.md.orig"
              cp site-docs/reference/config-file.md "$TMPDIR/config-file.md.orig"
              cp site-docs/reference/mcp-tools.md "$TMPDIR/mcp-tools.md.orig"
              cp nix/options.nix "$TMPDIR/options.nix.orig"

              export HOME="$TMPDIR/home"
              mkdir -p "$HOME"

              server --print-openapi > openapi.json
              cp openapi.json mcp-v8-client/openapi.json
              python3 scripts/generate_http_api_reference.py
              generate-cli-markdown > site-docs/reference/cli-flags.md
              generate-config-markdown > site-docs/reference/config-file.md
              generate-mcp-tools-markdown > site-docs/reference/mcp-tools.md
              generate-nix-options > nix/options.nix

              diff -u "$TMPDIR/openapi.json.orig" openapi.json
              diff -u "$TMPDIR/client-openapi.json.orig" mcp-v8-client/openapi.json
              diff -u "$TMPDIR/http-api.md.orig" site-docs/reference/http-api.md
              diff -u "$TMPDIR/cli-flags.md.orig" site-docs/reference/cli-flags.md
              diff -u "$TMPDIR/config-file.md.orig" site-docs/reference/config-file.md
              diff -u "$TMPDIR/mcp-tools.md.orig" site-docs/reference/mcp-tools.md
              diff -u "$TMPDIR/options.nix.orig" nix/options.nix

              runHook postBuild
            '';

            installPhase = ''
              runHook preInstall
              mkdir -p "$out"
              touch "$out/passed"
              runHook postInstall
            '';
          };
        };
    };
}
