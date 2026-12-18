# Install packages from GitHub Releases

Choose a version from [GitHub Releases](https://github.com/r33drichards/mcp-js/releases)
and inspect its assets. Replace every `VERSION` below with the same version
without the leading `v`, retaining a prerelease suffix such as `-rc.5`.
Choose a release that lists the requested files under **Assets**.
Uploads can finish after the release appears. The npm commands below
install tarballs directly from the chosen release.

## WebAssembly server

Download the ZIP and its checksum from the same release. No GitHub
sign-in is required.

| Target | Archive | Checksum |
|---|---|---|
| WASI Preview 1, offline | `mcp-js-wasi.zip` | `mcp-js-wasi.zip.sha256` |
| Wasmer with outbound sockets | `mcp-js-wasix.zip` | `mcp-js-wasix.zip.sha256` |

[Verify and unpack the server](../how-to/wasm-server.md#download-a-package)
in an empty directory. Use WASIX for the
[downstream MCP tutorial](../tutorials/wasm-server.md).

## Native JavaScript engine SDK

```bash
npm install '@wholelottahoopla/mcp-js-node@https://github.com/r33drichards/mcp-js/releases/download/vVERSION/wholelottahoopla-mcp-js-node-VERSION.tar.gz'
```

The standard native asset targets Linux x64 with glibc 2.39 or newer and Node.js
22+. It embeds the engine in-process. For Alpine x64, choose a release with the
musl asset:

```bash
npm install '@wholelottahoopla/mcp-js-node@https://github.com/r33drichards/mcp-js/releases/download/vVERSION/wholelottahoopla-mcp-js-node-VERSION-linux-x64-musl.tar.gz'
```

The musl package is also tested with Bun on Alpine; replace `npm install` with
`bun add` to use it there. Server binary platform support is separate from this
native SDK matrix. See the [SDK guide](../how-to/native-javascript-sdk.md) for
execution, host tools, and disposal.

## Python and static UniFFI kits

Choose a [release](https://github.com/r33drichards/mcp-js/releases) that lists
the kit and its `.sha256` file. Download both into an empty directory. Use
`uname -m` to check for `x86_64` and `ldd --version` in the target environment
to identify the C library.

| Linux x86-64 host | Archive |
| --- | --- |
| glibc | `mcp-js-embedded-x86_64-unknown-linux-gnu.tar.gz` |
| musl (Alpine) | `mcp-js-embedded-x86_64-unknown-linux-musl.tar.gz` |

On Alpine, install `libstdc++` and its `libgcc` dependency. Use the host's
native musl Python or linker. In the download directory, change `gnu` to
`musl` for Alpine. Stop if the checksum fails.

```sh
kit=mcp-js-embedded-x86_64-unknown-linux-gnu.tar.gz
sha256sum -c "$kit.sha256" && mkdir embedded && tar -xzf "$kit" -C embedded
```

Keep the files together. The [Python tutorial](../tutorials/python-sdk.md)
uses `embedded/python/`. The [static linking tutorial](../tutorials/static-uniffi.md)
uses `embedded/libmcp_v8_uniffi.a`. For a build from a matching checkout,
set `MCP_JS_V8_BUNDLE` to the absolute path of the extracted `embedded/`
directory to reuse the patched V8 archive and Rust bindings.

If your release predates these kits, use the matching
[source build](../how-to/generate-uniffi-bindings.md#build-a-release-artifact)
and [prepare the Python package](../how-to/python-sdk.md#build-a-local-package)
if needed. See [embedded libraries](embedded-libraries.md) for the complete guide.

## TypeScript HTTP client

```bash
npm install '@wholelottahoopla/mcp-js-client@https://github.com/r33drichards/mcp-js/releases/download/vVERSION/wholelottahoopla-mcp-js-client-VERSION.tar.gz'
```

This is the HTTP client, not an embedded V8 engine. It needs a running server,
uses generated OpenAPI types, and supports Node.js 18+. Its MIT license is
separate from the native SDK's root AGPL-3.0 license.

## Server and CLI binaries

Use the release assets or [install scripts](overview.md#prebuilt-binary-install-scripts)
for the server and CLI. `MCP_V8_VERSION` selects the install-script release;
that environment variable does not change an npm tarball URL. Check the
[upgrade notes](../reference/release-upgrade.md) before changing runtime versions
or persistence formats.

## Source

- [Release package matrix and asset upload](https://github.com/r33drichards/mcp-js/blob/main/.github/workflows/npm-publish.yml)
- [Native SDK package checks](https://github.com/r33drichards/mcp-js/blob/main/node/scripts/packaging.mjs)
- [HTTP client](https://github.com/r33drichards/mcp-js/blob/main/clients/typescript/README.md)
