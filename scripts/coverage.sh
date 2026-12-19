#!/usr/bin/env bash
# Generate the same Rust coverage reports locally and in CI.
set -euo pipefail

cd "$(dirname "$0")/.."
root=$PWD
out="$root/target/coverage"
mkdir -p "$root/target"
stage=$(mktemp -d "$root/target/coverage.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage"/{lcov,html,summary}

# The V8-linked integration test binaries are large. Coverage uses LLVM's
# instrumentation maps, so it doesn't require debug symbols or incremental builds.
export CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
# DST suites (cluster-tests, engine-cluster-tests) run in-process under
# turmoil, so their hits on production sources are real llvm-cov data;
# coverage_report.py unions them per line with the owning suites.
for workspace in workspace scheduler-core scheduler-runner cluster-tests engine-cluster-tests; do
    (
        ignore='(^|/)(vendor|fixtures|generated|target)/'
        packages=(--workspace)
        extra=()
        if [[ $workspace == workspace ]]; then
            # The standalone graph uses upstream V8. Test the two embedding
            # crates with their patched dependencies in the linked jobs.
            packages+=(--exclude mcp-v8-uniffi --exclude mcp-v8-uniffi-python)
            # Test-only module loaded by #[path] outside the tests directory.
            ignore+='|/server/src/cluster_regressions[.]rs$'
            # cli_e2e otherwise looks for a separate, uninstrumented release build.
            export SERVER_BIN="$root/target/llvm-cov-target/debug/server"
        else
            case $workspace in
                cluster-tests) cd server/cluster-tests ;;
                engine-cluster-tests) cd server/engine-cluster-tests ;;
                *) cd "$workspace" ;;
            esac
            # Runner compiles three server modules by path and uses core.
            # Count shared sources in their owning suites, and omit replay tests.
            if [[ $workspace == scheduler-runner ]]; then
                ignore+='|/(scheduler-core|server/src)/|/(model|admission)_replay[.]rs$'
            elif [[ $workspace == cluster-tests ]]; then
                # Test-only module, already ignored in the workspace suite.
                ignore+='|/server/src/cluster_regressions[.]rs$'
            elif [[ $workspace == engine-cluster-tests ]]; then
                # --workspace would pull fuzz/ (libfuzzer-sys, V8 binaries).
                # The patched sled fork is vendored code, not measured.
                packages=(-p engine-cluster-tests)
                ignore+='|/experiments/sled-fs/sled/'
                # The coverage nix shell pins rustc 1.93.1; engine deps
                # (aws-*) declare MSRV 1.94.1. Native CI (cluster-consensus,
                # rustc 1.99) is the MSRV gate; coverage only needs the
                # instrumented run, so don't let the declared MSRV block it.
                extra=(--ignore-rust-version)
            fi
        fi
        export CARGO_LLVM_COV_TARGET_DIR="$PWD/target/llvm-cov-target"
        # rust-cache can retain v8's build-script fingerprint without the
        # native archive it writes outside OUT_DIR. Force Cargo to rerun that
        # script on an incomplete restore. Cargo layouts differ by version.
        debug="$CARGO_LLVM_COV_TARGET_DIR/debug"
        if [[ ($workspace == workspace || $workspace == engine-cluster-tests) && -d $debug &&
              ! -s $debug/gn_out/obj/librusty_v8.a &&
              ! -s $debug/build/gn_out/obj/librusty_v8.a ]]; then
            cargo clean --locked --target-dir "$CARGO_LLVM_COV_TARGET_DIR" -p v8
        fi
        cargo llvm-cov --locked "${packages[@]}" "${extra[@]}" --ignore-filename-regex "$ignore" \
            --lcov --output-path "$stage/lcov/$workspace.lcov" -- --test-threads=1
        cargo llvm-cov report --ignore-filename-regex "$ignore" \
            --html --output-dir "$stage/render"
        mv "$stage/render/html" "$stage/html/$workspace"
    )
done

python3 scripts/ci/coverage_report.py "$stage" "$(git rev-parse HEAD)"
# Only replace the last complete report after every suite and renderer passed.
rm -rf "$out"
mv "$stage" "$out"
echo "Open $out/html/index.html or $out/summary/README.md"
