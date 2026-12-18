---
name: runtime-rc
description: Use when asked to publish, retry, verify or explain an mcp-js-runtime release candidate from a pull request using the runtime-rc label on r33drichards/mcp-js.
---

# Publish a runtime candidate

Adding `runtime-rc` requests **one public, permanent crates.io release**
for the PR's current head. Only add it when the user requests publication.
For a build or package check, inspect the read-only **Rust runtime checks**
on the PR or run `cargo package --locked -p mcp-js-runtime` in `mcp-js-runtime/`.

## Request one version

1. Inspect the target PR and its head commit. Replace `490` in these examples
   with the requested PR number.

   ```sh
   repo=r33drichards/mcp-js
   pr=490
   gh pr view "$pr" --repo "$repo" --json state,isDraft,isCrossRepository,author,headRefOid,labels
   ```

2. The PR must be open, ready for review, from this repository and authored
   by someone other than Dependabot. The labeler needs repository write
   access. Confirm the reviewed SHA and check for an existing request first.
   Any files can change. Opening, reopening, marking ready, adding other
   labels and pushing commits never request an RC.
3. For a new request with the label absent, run
   `gh pr edit "$pr" --repo "$repo" --add-label runtime-rc`. Leave the
   label in place. The workflow tests that commit, verifies the packaged
   crate and rechecks the head, label and PR status before publication.

## Verify or retry

1. Find the **Rust runtime** run for this label event in the PR's checks.
   Run `gh run watch RUN_ID --repo "$repo" --exit-status`. Check that
   **Publish the verified package** succeeded. A skipped step can leave
   the workflow green without a publication.
2. Copy the exact Cargo pin from the run summary and verify the version on
   [crates.io](https://crates.io/crates/mcp-js-runtime/versions). Report
   the head SHA, run link and pin. For manifest version `0.1.0`, PR 490 and
   run 12345 the dependency is `mcp-js-runtime = "=0.1.1-rc.490.12345"`.
   The workflow changes the version only in CI and uses Trusted Publishing.
3. For a failed run on the same head, use
   `gh run rerun RUN_ID --repo "$repo" --failed` to keep the same version.
   For a requested **new** version, remove the label with
   `gh pr edit "$pr" --repo "$repo" --remove-label runtime-rc`, then
   repeat the request for the intended head. Removing the label cannot
   undo a publication.

Stable GitHub releases publish the crate automatically. The
[publishing runbook](../../../docs/runtime-publishing.md) also covers standalone crate tags.
