# Link a Swift app with the static UniFFI library

Build a Linux executable that evaluates JavaScript in-process, reads the
guest's output and shuts down the native engine. You will use the V8 code
already inside the static archive.

## 1. Get the archive and the generator

Use a glibc Linux x86-64 host with Swift 6.2, a C/C++ toolchain and Cargo.
This walkthrough uses the repository checkout matching the release, with
the [verified kit](../install/github-release-packages.md#python-and-static-uniffi-kits)
extracted as `embedded/` at the root of the checkout. Run the commands there.

```sh
cargo install uniffi --version 0.32.0 --locked --features cli
UNIFFI_STATIC_LIB="$PWD/embedded/libmcp_v8_uniffi.a" \
  ./scripts/generate-uniffi-bindings.sh swift ./swift
ls swift
```

Use a fresh `swift/` directory. The script replaces its output directory.
You should see `server.swift`, `serverFFI.h` and `serverFFI.modulemap`.
The wrapper gives Swift the `Engine` type. The module map tells the compiler
how to find the C declarations for its native calls.

## 2. Run a calculation

Create `main.swift` next to the `swift/` directory. The host grants only
level-zero console writes. The guest adds two prices and prints the total.
Swift decodes the JSON reply and prints either the captured output or the
guest error.

```swift
import Foundation

struct Reply: Decodable {
    let output: String?
    let error: String?
}

func run() throws {
    let limits = try ExecutionLimitsBuilder()
        .heapMemoryMaxMb(value: 64)
        .executionTimeoutSecs(value: 5)
        .build()
    let config = try EngineConfigBuilder()
        .limits(value: limits)
        .policiesJson(value: #"{"console":{"pre":[{"url":"inline:js:function pre(i) { return {allow:i.level===0} }"}]}}"#)
        .build()
    let engine = try Engine.create(config: config)
    defer { _ = try? engine.close() }
    guard engine.v8SandboxEnabled() else {
        print("Sandbox unavailable")
        return
    }
    let json = try engine.callTool(
        name: "run_js",
        argumentsJson: #"{"code":"console.log([12, 30].reduce((a, b) => a + b))"}"#,
        sessionId: nil, mcpHeaders: nil
    )
    let reply = try JSONDecoder().decode(Reply.self, from: Data(json.utf8))
    print(reply.error ?? reply.output ?? "", terminator: "")
}

try run()
```

## 3. Link and run

Pass the static archive to the linker by its full filename. This selects
the archive even if the kit's shared library is in the same directory.

```sh
swiftc -Xcc -fmodule-map-file=swift/serverFFI.modulemap \
  swift/server.swift main.swift embedded/libmcp_v8_uniffi.a \
  -ldl -lpthread -lm -lrt -lutil -lstdc++ -o totals
./totals
```

The executable prints `42`. Change `[12, 30]` to `[12, 30, 8]` in
`main.swift`, then compile and run again. The new total is `50`.
The Swift source changed, so you rebuilt the application. The generated
wrapper and native library stayed the same.

## Where to go next

- [Generate other bindings or check a static archive](../how-to/generate-uniffi-bindings.md)
- [Understand the link between the wrapper and V8](../concepts/static-uniffi.md)
- [Look up the exported API and file names](../reference/uniffi-bindings.md)
- [Check memory limits and binary transfer overhead](../reference/embedded-runtime.md)
