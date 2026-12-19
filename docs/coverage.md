# Rust test coverage

[Browse the latest report](https://r33drichards.github.io/mcp-js/coverage/)
or [inspect the committed summary](https://github.com/r33drichards/mcp-js/tree/coverage).
The summary links the measured commit and lists the files with the most missed lines.
Use the HTML report to open a suite, select a source file and see the uncovered lines.

## Run locally

From the repository root, install the same version of cargo-llvm-cov as CI once.

```sh
nix develop .#coverage --command cargo install --locked cargo-llvm-cov --version 0.9.4
```

Then run the tests and generate reports.

```sh
nix develop .#coverage --command scripts/coverage.sh
```

With a working native Rust build environment, install `llvm-tools-preview` with
`rustup component add llvm-tools-preview`, install cargo-llvm-cov as above without
the Nix prefix, and run `scripts/coverage.sh` directly.

Open `target/coverage/html/index.html` in a browser or read
`target/coverage/summary/README.md`. Each suite also produces an LCOV file in
`target/coverage/lcov/`. A failed run leaves the previous complete report in place.

## What the percentage means

The script runs the default-feature Rust tests in the root Cargo workspace
(including the server, metadata store, CLI/client and UniFFI crates), in
`scheduler-core` and `scheduler-runner`, and in the deterministic simulation
(DST) suites `server/cluster-tests` (turmoil cluster tests) and
`server/engine-cluster-tests` (scenario harness, default features). Each
suite runs once with LLVM instrumentation. The CLI tests use the instrumented
server. The runner imports scheduler core and three server modules by path.
Their lines are measured in their respective workspaces to avoid counting
them twice. The DST suites compile production sources by path and run them
in-process under simulation, so their hits are real coverage: the report
unions per-line hits across suites for shared files, and suite rows overlap
rather than adding up. The patched sled fork under `experiments/sled-fs` is
vendored code and excluded; the sled-fs proof suite itself stays in its
path-filtered workflow.

The badge uses covered lines divided by measured lines after that union.
The report excludes vendored and generated sources, fixtures and the test paths
excluded by cargo-llvm-cov. It can include inline test code. Separate Docker,
NixOS, JavaScript and Python suites and ignored tests do not contribute.
Child processes terminated before they flush their LLVM profiles can be undercounted.

## GitHub reporting

- On pull requests to `main`, open **Rust coverage** in Actions for a summary and
  download `rust-coverage-html`. Extract the archive before opening `index.html`.
- On `main`, **Deploy Docs** runs the same workflow alongside the docs build.
  GitHub Pages serves both in one deployment. Only the Markdown summary,
  JSON totals and SVG badge are committed to the `coverage` branch. Allow the
  Actions bot to create and update that branch. Run **Deploy Docs** manually
  on `main` to refresh the report.
- Enable the [Codecov GitHub App](https://github.com/apps/codecov) for this
  repository to get an updated PR comment and coverage history. The upload
  uses GitHub OIDC. Public fork PRs use Codecov's tokenless fork support.
  The first successful upload on `main` establishes the comparison baseline.
  Codecov processes individual LCOV line records, so its displayed percentage
  can differ slightly from LLVM's totals.
- [codecov.yml](../codecov.yml) sets advisory targets of 80% coverage on
  changed lines and at most a 0.5 percentage point drop overall. These targets
  do not block merges. Test failures still fail the measurement job.
