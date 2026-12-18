# Agent guidance

## Release to GitHub, npm and crates.io

Follow the [npm publishing runbook](docs/npm-publishing.md) for package setup and
release verification.

1. Select the intended commit from `origin/main`. Use a fresh release tag and a
   version that is unused on every npm package in the runbook. For stable
   releases, also check that the version is free for `mcp-js-runtime` on
   crates.io. Keep its manifest and lockfiles current so future `runtime-rc`
   labels use the next patch number.
2. Verify that each npm package has a GitHub Actions trusted publisher for
   `r33drichards/mcp-js` with workflow `npm-publish.yml`, environment
   `npm-publish`, and permission to run `npm publish`.
3. Push an annotated `vMAJOR.MINOR.PATCH` or `vMAJOR.MINOR.PATCH-rc.N` tag
   directly to `origin`. This starts **Release Rust Server** and **Publish npm
   Packages**.
4. Publish the GitHub release for the existing tag from the **Releases** page.
   Generate release notes and mark release candidates as prereleases. The
   workflows attach the tested artifacts and publish the npm packages.
5. Watch both workflows to completion. Verify the GitHub release and its
   assets, the npm versions, their provenance, and their dist-tags. Stable
   releases publish to `latest` and prereleases publish to `next`.
6. For a stable tag, also watch **Rust runtime**. **Release Rust Server**
   dispatches it after publishing the GitHub release. Verify the matching
   [crate version](docs/runtime-publishing.md) on crates.io. A GitHub
   prerelease never requests a runtime candidate.

## Pull request labels

Add the relevant review and test labels to your PR as soon as they can help reviewers.

- **`runtime-rc` publishes a public, permanent `mcp-js-runtime` release candidate to crates.io.** Use the [runtime-rc skill](.agents/skills/runtime-rc/SKILL.md) only when the user requests publication. A user with write access adds the label once to a ready, same-repository PR for its current head, regardless of changed files. Later pushes never publish automatically. Leave the label on through publication. Remove and reapply it to request another version.

- Docker Compose, NixOS, SQLite and DynamoDB run automatically on PRs targeting `main` when the [suite's paths](site-docs/how-to/development-validation.md#run-integration-tests-on-a-pull-request) change. To run all four regardless of paths on a same-repository PR, add `integration-tests`. For one suite, use `integration-docker`, `integration-nixos`, `integration-sqlite` or `integration-dynamodb`. Remove and reapply a label to request another run.
- `doc preview` or `doc-preview` requests a public Wasmer preview for a same-repository PR. Apply either label when reviewers need to see changes to the rendered docs or try a docs feature. New commits refresh the preview while either label is present, and the workflow posts the link on the PR.
- `mrev` requests review. Apply it when the PR is ready for review and the description explains what changed and how it was checked.
- `fmea` requests a failure mode and effects analysis. Apply it when a change warrants analysis of how it could fail, while there is still time to act on the findings. Changes to shared state, concurrency, or recovery are good candidates.

## Pull request follow-up

- After requesting `mrev` or `fmea`, monitor the PR for each requested report, inline review threads, and failing checks.
- Verify findings against the current branch. Fix actionable issues, run the relevant checks, and push the fixes to the PR. Record the fix and verification for each finding in the PR.
- Recheck the updated PR until the requested reviews have completed, actionable findings have been addressed, and checks have settled. Request another pass when the fixes need review. Report any remaining blocker with the evidence.
