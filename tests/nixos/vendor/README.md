# Isomorphic Git test fixture

The NixOS integration test builds a self-contained ESM bundle from the npm
lockfile, checks its SHA-256, and serves it locally inside the offline VM.
The bundle exports isomorphic-git 1.27.1 and its web HTTP client. The test
uses both to commit and push through the sandbox filesystem.

To reproduce the bundle outside Nix, run these commands from this directory.

```sh
npm ci
npm run build
sha256sum isomorphic-git-bundle.mjs
```

When updating the fixture, review the dependency or entry point changes and
update the expected bundle digest in [the VM test](../isomorphic-git.nix).
