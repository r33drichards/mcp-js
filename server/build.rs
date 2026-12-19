use std::{env, fs, path::Path, process::Command};

#[cfg(feature = "startup-snapshot")]
#[path = "src/engine/v8_flags.rs"]
mod v8_flags;

#[cfg(feature = "startup-snapshot")]
fn build_startup_snapshot(out_dir: &Path) {
    assert_eq!(
        env::var("HOST").unwrap(),
        env::var("TARGET").unwrap(),
        "startup-snapshot requires a native build"
    );
    assert!(
        !cfg!(any(feature = "v8-sandbox", feature = "legacy-v8")),
        "startup-snapshot is only supported for standalone builds"
    );
    println!("cargo:rerun-if-changed=src/engine/v8_flags.rs");
    v8_flags::configure();
    // Only deno_core's built-ins. No server extensions, policies, modules or guest data.
    let runtime = deno_core::JsRuntimeForSnapshot::new(Default::default());
    fs::write(out_dir.join("startup.bin"), runtime.snapshot())
        .expect("write Deno startup snapshot");
}

fn main() {
    println!("cargo:rerun-if-env-changed=MCP_JS_V8_TARGET");
    if env::var_os("CARGO_FEATURE_V8_SANDBOX").is_some() {
        assert!(
            env::var_os("CARGO_FEATURE_LEGACY_V8").is_none(),
            "legacy-v8 and v8-sandbox must be built separately"
        );
        let target = env::var("TARGET").unwrap();
        assert!(
            matches!(
                target.as_str(),
                "x86_64-unknown-linux-gnu" | "x86_64-unknown-linux-musl"
            ),
            "The embedded V8 Sandbox is unsupported on {target}. Use --legacy-v8 only for compatibility."
        );
        assert!(
            env::var("MCP_JS_V8_TARGET").as_deref() == Ok(target.as_str()),
            "Build embedded libraries with scripts/build-embedded.sh for {target} so Cargo uses the patched V8 and Deno crates"
        );
    } else if env::var_os("MCP_JS_V8_TARGET").is_some() {
        panic!("The patched workspace requires the v8-sandbox feature on server");
    }

    // Override CARGO_PKG_VERSION with the git tag if RELEASE_VERSION is set
    // (injected by the release workflow as the tag name, e.g. "0.10.21").
    // Falls back to git describe, then to the Cargo.toml version.
    let version = env::var("RELEASE_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            // Try git describe --tags --exact-match (clean tag builds)
            Command::new("git")
                .args(["describe", "--tags", "--exact-match"])
                .output()
                .ok()
                .and_then(|o| {
                    if o.status.success() {
                        String::from_utf8(o.stdout).ok().map(|s| s.trim().trim_start_matches('v').to_string())
                    } else {
                        None
                    }
                })
        });

    if let Some(v) = version {
        // Cargo uses CARGO_PKG_VERSION from the env if set before the build
        // but the canonical way to override what env!("CARGO_PKG_VERSION") returns
        // is to emit a rustc-env instruction from build.rs.
        println!("cargo:rustc-env=CARGO_PKG_VERSION={}", v);
    }

    println!("cargo:rerun-if-env-changed=RELEASE_VERSION");

    // Embed the CLI binary if MCP_V8_CLI_BINARY is set.
    // If not set (local/dev builds), we write an empty file so the
    // include_bytes! in api.rs compiles without error; the /api/cli/{platform}
    // endpoint will return 404 with a message explaining the binary is not
    // embedded in this build.
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR not set");

    #[cfg(feature = "startup-snapshot")]
    build_startup_snapshot(Path::new(&out_dir));

    for platform in &[
        "linux-x86_64",
        "linux-aarch64",
        "macos-aarch64",
    ] {
        let env_key = format!(
            "MCP_V8_CLI_{}",
            platform.to_uppercase().replace('-', "_")
        );
        let out_path = Path::new(&out_dir).join(format!("cli-{}.bin", platform));

        if let Ok(src) = env::var(&env_key) {
            println!("cargo:rerun-if-env-changed={}", env_key);
            println!("cargo:rerun-if-changed={}", src);
            fs::copy(&src, &out_path)
                .unwrap_or_else(|e| panic!("Failed to copy CLI binary from {}: {}", src, e));
        } else {
            // Write empty file so include_bytes! still compiles
            fs::write(&out_path, b"")
                .unwrap_or_else(|e| panic!("Failed to write empty CLI placeholder: {}", e));
        }
        println!("cargo:rerun-if-env-changed={}", env_key);
    }
}
