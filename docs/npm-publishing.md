# npm publishing runbook

This repository publishes four public npm packages.

| Package | Source directory | License | Supported release target |
| --- | --- | --- | --- |
| `@wholelottahoopla/mcp-js-node` | `node/` | AGPL-3.0-only (verbatim root text in `node/LICENSE`) | Linux x64 with glibc or musl |
| `@wholelottahoopla/mcp-js-node-linux-x64-gnu` | `node/` | AGPL-3.0-only | Linux x64 with glibc |
| `@wholelottahoopla/mcp-js-node-linux-x64-musl` | `node/` | AGPL-3.0-only | Linux x64 with musl |
| `@wholelottahoopla/mcp-js-client` | `clients/typescript/` | MIT; scoped text in `clients/typescript/LICENSE` | Node.js 18+ HTTP client |

Do not publish these packages until the release checks have passed.
The repository's [`npm-publish.yml`](../.github/workflows/npm-publish.yml) is
intentionally tag/manual-only. Manual runs on `main` validate artifacts.
Tag pushes and tagged runs dispatched by **Cut Release** attach the tested
SDKs to GitHub Releases. Only tag pushes can publish to npm.

After a successful stable GitHub release, including one started by **Cut
Release**, `release.yml` dispatches [Rust runtime](../.github/workflows/rust-runtime.yml).
It verifies that the tagged commit belongs to `main` and the release is
published, then publishes `mcp-js-runtime` to crates.io at the tag version.
CI stages the version in a temporary checkout. The
[runtime runbook](runtime-publishing.md) covers standalone crate tags and
the `runtime-rc` PR label, the only trigger for runtime candidates.

The two native jobs also build, verify and attach
`mcp-js-embedded-x86_64-unknown-linux-{gnu,musl}.tar.gz` and their SHA-256
files. Review both kits' [benchmark reports](embedded-v8-sandbox/README.md#verify-and-measure)
and record the accepted latency and memory overhead for each target before tagging.
Each kit must contain the tested static library, loadable Python package,
patched V8 archive and matching Rust bindings for its target.

It has no npm token fallback. The only job granted `id-token: write` is the
GitHub Environment-protected `publish` job.

## Licensing split

The owner approved a deliberate package-level split: the HTTP client
`@wholelottahoopla/mcp-js-client` is MIT-licensed and ships its own MIT
`LICENSE`. The Node SDK and its native packages are AGPL-3.0-only and ship
the verbatim root AGPL text. The HTTP copyright
attribution is grounded in the repository's pre-AGPL license commit
`22a0bddb` and the TypeScript-client creation commits `8ba7855a` and
`1f92b993`; no new rights-holder identity was invented.

## Release prerequisites

1. **Validate the exact release head.** Every release change must pass the
   native Linux exact-Nix-tarball consumer gate on its final commit. The native package's `prepack`
   rejects missing/non-x64 ELF files, RPATH/RUNPATH, absolute `DT_NEEDED`,
   unresolved libraries, Nix-store dependency resolutions, and Nix-store or CI
   workspace references in runtime loader metadata. **Publish npm Packages**
   must verify the native builds and test the exact npm packages with Node.js
   and Bun on glibc and Alpine before publishing.
2. **Configure trusted publishing for each package.** For a new package name,
   follow [First publication bootstrap](#first-publication-bootstrap) to create
   the package before adding its trusted publisher.

## One-time owner setup after the first release

Perform these steps separately for **each** package on npmjs.com.

1. Confirm the scope `@wholelottahoopla` is owned by the publishing npm account
   and that the package's `repository.url` exactly remains
   `https://github.com/r33drichards/mcp-js`.
2. Open **Packages → PACKAGE → Settings → Trusted publishing** and add a
   GitHub Actions trusted publisher with the following values.
   - Set **Organization or user** to `r33drichards`.
   - Set **Repository** to `mcp-js`.
   - Set **Workflow filename** to `npm-publish.yml`.
   - Set **Environment name** to `npm-publish`.
   - Enable direct `npm publish` under **Allowed actions**.
3. Configure the GitHub `npm-publish` environment to allow deployment tags
   matching `v*.*.*`. Clear **Required reviewers** so the publish job starts
   automatically. The release-tag ruleset restricts tag creation, update, and
   deletion to release managers. The workflow verifies that the tagged commit
   is already in protected `main`.
4. On npm, after OIDC publishing has succeeded, set Publishing access to
   **Require two-factor authentication and disallow tokens**, then revoke any
   legacy automation tokens. This blocks long-lived token publishing while
   leaving OIDC trusted publishing functional.

npm requires the first successful publish with a new trusted publisher within
two days. Recreate an expired entry or an entry with an incorrect repository,
workflow filename, or environment. Those values are case-sensitive. The
workflow uses `ubuntu-24.04` and Node 24, and checks for Node.js >=22.14.0 and
npm >=11.5.1 for trusted publishing.
Public OIDC publication from this public repository produces provenance
attestations automatically; the workflow also explicitly requests
`--provenance`.

## First publication bootstrap

For a new npm package name, publish an approved version with an interactive npm
login and 2FA from a maintainer account that can publish to the scope. The first
publish creates the package settings page for trusted publishing. Provenance
starts with subsequent GitHub-hosted OIDC releases.

The repository release tag is the version authority for the npm packages, as it
is for the existing Rust, Docker, and MCP Registry release workflows. The npm
workflow stages that version into each selected `package.json` and the root
entries in each `package-lock.json` before the Nix builds; no separate package
version commit is required.

For bootstrap, run **Publish npm Packages** manually on `main` with the `both`
selection and a bootstrap version available on the new package name. Download
`npm-tarball-node-registry` for the tested SDK and platform tarballs or
`npm-tarball-client` for the HTTP client. Publish the archive for the name
being initialized. For example, initialize the glibc and musl package names
from a prerelease build with these commands.

```sh
npm login
npm publish ./wholelottahoopla-mcp-js-node-linux-x64-gnu-VERSION.tgz --access public --tag next
npm publish ./wholelottahoopla-mcp-js-node-linux-x64-musl-VERSION.tgz --access public --tag next
```

Use the client tarball when bootstrapping the client package and the `latest`
tag for a stable bootstrap version.
Complete the trusted-publisher setup for all four packages before pushing a
fresh shared release tag. The shared release version must be available on all
four package names.

## Reproducible builds and native cache

Build the HTTP client tarball as a real Nix derivation with
`nix build .#npm-client`; the output directory contains the scoped `.tgz`.
The HTTP package E2E and release workflows install this exact derivation
output in an independent outside-Nix consumer test. Native CI generates the
bindings from the real shared engine, stages that content-addressed source tree, and evaluates
`nix/npm-native.nix`; this makes compilation, RPATH removal,
and packing a Nix derivation too. The independent test then installs the exact
Nix-produced tarball outside Nix, checks its installed ELF with `readelf` and `ldd`,
and executes the engine. Packing inside Nix disables lifecycle scripts because
prepack's outside-Nix loader checks cannot run meaningfully in that sandbox;
the mandatory installed-tarball gate performs ELF, license, dependency,
TypeScript, and engine execution checks before release artifacts are uploaded.

The npm workflow verifies that the native SDK tarballs agree on package metadata
and generated bindings. It puts each library into its platform package and
pins both as optional dependencies of the Node SDK. On glibc and Alpine, npm
and Bun install the SDK from a loopback test registry serving the exact release
tarballs. The test checks that the installer downloads only the host's native
package and that the SDK can execute it. GitHub Releases retain the standalone
glibc and musl SDK tarballs.

This native derivation consumes an externally generated engine and bindings.
It is not yet a complete native flake output or an independently substitutable
source-V8 derivation. The Cargo cache below is not a Nix binary cache.

The native package cannot use rusty_v8's ordinary release archive: CI run
`34153857783` proved that it contains `R_X86_64_TPOFF32` relocations that the
linker rejects in a shared object. Native CI therefore uses the pinned
rusty_v8 revision with `v8_monolithic_for_shared_library=true`. Its persisted
cache key contains the V8 version/revision, GN mode, runner target, pinned Nix
toolchain, and cargo linker configuration, but deliberately excludes server,
Node, and application source. The cache is saved immediately after the costly
build, before package checks, so application or packaging changes reuse V8 and
rebuild only affected Rust crates. The release workflow consumes the same
cache. This cache is build acceleration only: every release still links the
engine, removes build-host RPATH, validates dynamic dependencies outside Nix,
and executes an installed tarball.

## Release checklist after OIDC setup

npm follows the repository's shared release tags. One tag creates the GitHub
release and publishes all four npm packages at the same tag-derived version.

1. Merge the intended release commit into protected `main`. CI stages the
   npm version in both manifests and lockfiles before building. For a stable
   tag, choose a version also available for `mcp-js-runtime` on crates.io.
   Update the runtime manifest and lockfiles to keep the next PR candidate
   ahead of the stable release.
2. Optionally run **Publish npm Packages** manually on `main` with package
   `both` and the intended version to inspect the validated artifacts. Manual
   dispatch on `main` has no publishing path.
3. Create and push an annotated tag for a fresh version. Replace `vVERSION`
   and `RELEASE_COMMIT` with the tag and the intended commit from `origin/main`.

   ```sh
   git fetch origin
   git tag -a vVERSION RELEASE_COMMIT -m "Release vVERSION"
   git push origin refs/tags/vVERSION
   ```

   Examples matching repository history are `v0.20.1` and `v0.21.0-rc.1`.
   The strict semver is used for each npm package. Stable versions publish
   under npm `latest`; prereleases publish under `next`, so a release candidate
   cannot replace `latest` accidentally. The workflow also verifies that the
   peeled tag target equals its workflow SHA and is contained in `origin/main`.
4. In GitHub, open **Releases → Draft a new release** and choose the tag you
   just pushed. Generate the release notes, select **Set as a pre-release**
   for a prerelease tag, and click **Publish release**. If a workflow has
   created the release by then, use that release entry for the notes.
5. Watch the tag-push runs of **Release Rust Server** and **Publish npm
   Packages**. The Rust workflow attaches the native binaries, `mcp-js-wasi.zip`,
   `mcp-js-wasix.zip` and both `.zip.sha256` files to the GitHub release.
   The npm workflow attaches the Node, musl and client tarballs and publishes the
   platform packages before the Node SDK and publishes the HTTP client. Each
   publish uses OIDC with provenance.
6. Verify the GitHub release, its assets and prerelease status, and all npm
   versions with their dist-tags and provenance. For stable releases, check
   the **Rust runtime** run and confirm the tag version with
   `cargo info mcp-js-runtime@VERSION --registry crates-io`.

   ```sh
   gh release view vVERSION --repo r33drichards/mcp-js --json tagName,isDraft,isPrerelease,assets,url
   for pkg in mcp-js-node mcp-js-node-linux-x64-gnu mcp-js-node-linux-x64-musl mcp-js-client; do
     npm view "@wholelottahoopla/$pkg@VERSION" version dist.integrity dist.attestations
     npm view "@wholelottahoopla/$pkg" dist-tags
   done
   mkdir /tmp/mcp-js-npm-smoke && cd /tmp/mcp-js-npm-smoke
   npm init -y
   npm install @wholelottahoopla/mcp-js-client@VERSION
   node --input-type=module -e 'import("@wholelottahoopla/mcp-js-client").then(() => console.log("client ok"))'
   npm install @wholelottahoopla/mcp-js-node@VERSION
   node --input-type=module -e 'import("@wholelottahoopla/mcp-js-node").then(() => console.log("native import ok"))'
   npm audit signatures
   ```

   Run native checks on Linux x64 glibc and Alpine and confirm all four npm
   package pages show provenance.

## Rollback and incident response

Published versions are immutable and consumers may cache them. Cancel pending
publish runs and disable the npm workflow during a publishing incident.
Deprecate the affected npm version with a clear upgrade target and publish a
corrected patch version through the release checklist.
For a credential or trusted-publisher incident, immediately remove the affected
trusted publisher in npm, revoke any legacy tokens, audit recent releases and
provenance, then restore a corrected publisher configuration only after review.
