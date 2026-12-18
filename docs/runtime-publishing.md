# Publish mcp-js-runtime to crates.io

The [Rust runtime workflow](../.github/workflows/rust-runtime.yml) publishes
only [mcp-js-runtime](https://crates.io/crates/mcp-js-runtime). The
`mcp-v8-client` crate has its own release process.

## Publish a release candidate from a pull request

**Each published candidate is public and permanent on crates.io**, even if
the PR closes without merging. Review the exact commit before requesting one.

1. Choose an open PR from this repository that is ready for review. Fork and
   Dependabot PRs are ineligible. Any changed paths qualify.
2. With repository write access, add the label [`runtime-rc`](https://github.com/r33drichards/mcp-js/labels/runtime-rc) to request a candidate
   for the current head commit. Opening a PR, marking it ready or pushing
   commits never requests a candidate automatically.
3. Leave the label in place through publication. After testing and verifying
   the package, the publish job checks that the PR is still open and ready,
   the head commit is unchanged and the label remains applied.
4. Check the [Rust runtime run](https://github.com/r33drichards/mcp-js/actions/workflows/rust-runtime.yml)
   summary and confirm the version on crates.io. To retry a
   failed attempt with the same version, rerun that workflow run. To request
   a new candidate, remove the label and apply it again.

The [read-only checks](../.github/workflows/rust-runtime-checks.yml) still
run on changes to runtime or build files. They cannot publish on their own.
The [runtime-rc agent skill](../.agents/skills/runtime-rc/SKILL.md) includes
GitHub CLI commands for requesting, checking and retrying a release.

CI leaves the branch unchanged. The candidate version uses the next patch
number followed by `-rc.<PR number>.<workflow run ID>`.

Copy the exact pin from the successful run summary into your application's
`[dependencies]` section. This example assumes manifest version `0.1.0`,
PR 490 and workflow run ID 12345.

```toml
mcp-js-runtime = "=0.1.1-rc.490.12345"
```

## Publish a stable version

### With a GitHub release

1. Choose a [shared release version](npm-publishing.md#release-checklist-after-oidc-setup)
   that is also unused on [crates.io](https://crates.io/crates/mcp-js-runtime/versions).
   Keep `mcp-js-runtime/Cargo.toml`, the README examples and the lockfiles
   in the repository root, `mcp-js-runtime/` and `wasm/` up to date. The
   manifest sets the baseline for the next `runtime-rc` patch number.
2. Release the reviewed commit from `main`. A stable tag such as `v0.25.0`
   publishes `mcp-js-runtime` version `0.25.0` automatically. **Cut Release**
   also starts this process. Skip the standalone crate tag for this version.
3. After **Release Rust Server** publishes the GitHub release, check the
   [Rust runtime run](https://github.com/r33drichards/mcp-js/actions/workflows/rust-runtime.yml)
   for the same tag. Confirm **Publish the verified package** succeeded
   and check the version with `cargo info mcp-js-runtime@0.25.0 --registry crates-io`.
   Substitute your release version.

[Release Rust Server](../.github/workflows/release.yml) dispatches
`rust-runtime.yml` on the tag with the exact commit in `release_sha`.
The runtime workflow verifies the tag, commit ancestry on `main` and
published stable release. It stages the tag version in CI, tests the
package and checks its digest before requesting a publishing token.
Manual runs without `release_sha` only run checks. Prerelease tags
never request a crate candidate.

### With a standalone crate tag

1. Choose an unused stable version. Update `mcp-js-runtime/Cargo.toml`, the
   affected lockfiles and the README examples. Merge the reviewed changes.
2. From the intended release commit, create and push an annotated tag that
   matches the manifest exactly. For example, for version `0.25.1`, run
   `git tag -a mcp-js-runtime-v0.25.1 -m "mcp-js-runtime 0.25.1"` followed by
   `git push origin refs/tags/mcp-js-runtime-v0.25.1`.
3. Check the [workflow run](https://github.com/r33drichards/mcp-js/actions/workflows/rust-runtime.yml)
   and confirm the new version on crates.io. Use a fresh version for fixes.

## Maintain the trusted publisher

crates.io trusts GitHub repository `r33drichards/mcp-js`, workflow filename
`rust-runtime.yml`, with the environment field blank. Review changes to that
workflow as release permissions. If you rename it, update the crate's
[trusted publisher settings](https://crates.io/crates/mcp-js-runtime/settings)
to match. Only the publish job requests a GitHub OIDC token and exchanges it
for a short-lived crates.io token. No stored registry token is required.
