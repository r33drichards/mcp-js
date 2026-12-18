# Publish mcp-js-runtime to crates.io

The [Rust runtime workflow](../.github/workflows/rust-runtime.yml) publishes
only [mcp-js-runtime](https://crates.io/crates/mcp-js-runtime). The
`mcp-v8-client` crate has its own release process.

## Try a pull request

Keep a PR in draft while iterating. Each published candidate is public and
immutable, even if the PR closes without merging.

Opening a ready PR, marking a draft ready for review or pushing an update
can publish a candidate. The PR must come from this repository and change
`src/**`, `build.rs`, `Cargo.toml` or `Cargo.lock` under `mcp-js-runtime/`.
On updates, the latest push must also change one of those paths. A follow-up
that only edits docs, integration tests or CI skips publication. Fork and
Dependabot PRs run checks only.

The workflow tests and verifies the package before publishing. It sets the
candidate version in CI and leaves the source branch unchanged. Each version
uses the next patch number followed by `-rc.<PR number>.<workflow run ID>`.

Copy the exact pin from the successful run summary into your application's
`[dependencies]` section. This example assumes manifest version `0.1.0`,
PR 490 and workflow run ID 12345.

```toml
mcp-js-runtime = "=0.1.1-rc.490.12345"
```

## Publish a stable version

1. Choose an unused stable version. Update `mcp-js-runtime/Cargo.toml`, the
   affected lockfiles and the README examples. Merge the reviewed changes.
2. From the intended release commit, create and push an annotated tag that
   matches the manifest exactly. For example, for version `0.1.1`, run
   `git tag -a mcp-js-runtime-v0.1.1 -m "mcp-js-runtime 0.1.1"` followed by
   `git push origin refs/tags/mcp-js-runtime-v0.1.1`.
3. Check the [workflow run](https://github.com/r33drichards/mcp-js/actions/workflows/rust-runtime.yml)
   and confirm the new version on crates.io. Use a fresh version for fixes.

## Maintain the trusted publisher

crates.io trusts GitHub repository `r33drichards/mcp-js`, workflow filename
`rust-runtime.yml`, with the environment field blank. Review changes to that
workflow as release permissions. If you rename it, update the crate's
[trusted publisher settings](https://crates.io/crates/mcp-js-runtime/settings)
to match. Only the publish job requests a GitHub OIDC token and exchanges it
for a short-lived crates.io token. No stored registry token is required.
