//! Exact bundled names have priority. Remote resolution is available
//! only in the WASIX profile, with separate host settings and policy checks.
use std::collections::{HashMap, HashSet};
use std::env;

use rquickjs::loader::{BuiltinLoader, ImportAttributes, Resolver};
use rquickjs::{Ctx, Error, Runtime};
use serde_json::json;

use crate::host::{Host, Profile};
use crate::policy::Policy;

struct ModuleResolver {
    names: HashSet<String>,
    policy: Policy,
    host: Host,
}

impl Resolver for ModuleResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        if !self.names.contains(name) {
            return self.host.resolve(base, name);
        }
        if !self.policy.allow("module", &json!({ "specifier": name })) {
            return Err(Error::new_resolving_message(
                base,
                name,
                "Module denied by policy",
            ));
        }
        Ok(name.to_owned())
    }
}

// Keep this allowlist independent of the native module registry. In particular,
// the generated path/events modules use a virtual process, never WASI's env.
macro_rules! node {
    ($name:literal, $file:literal) => {
        (
            concat!("node:", $name),
            include_str!(concat!(
                "../../server/src/engine/node_compat/",
                $file,
                ".js"
            )),
        )
    };
}

macro_rules! path_variant {
    ($style:literal) => {
        (
            concat!("node:path/", $style),
            concat!(
                "import { ",
                $style,
                " as path } from 'node:path';\n",
                include_str!("node_path_variant.js")
            ),
        )
    };
}

const BUILTINS: &[(&str, &str)] = &[
    node!("assert", "assert"),
    ("node:assert/strict", include_str!("assert_strict.js")),
    node!("buffer", "gen/buffer"),
    node!("console", "console"),
    node!("crypto", "crypto"),
    node!("diagnostics_channel", "diagnostics_channel"),
    node!("events", "gen/events"),
    ("node:fs", include_str!("node_fs.js")),
    ("node:fs/promises", include_str!("node_fs_promises.js")),
    ("node:os", include_str!("node_os.js")),
    node!("path", "gen/path"),
    path_variant!("posix"),
    path_variant!("win32"),
    node!("perf_hooks", "perf_hooks"),
    ("node:process", include_str!("process.js")),
    node!("querystring", "gen/querystring"),
    node!("stream", "stream"),
    (
        "node:stream/consumers",
        include_str!("node_stream_consumers.js"),
    ),
    node!("stream/web", "stream_web"),
    (
        "node:string_decoder",
        include_str!("node_string_decoder.js"),
    ),
    node!("timers", "timers"),
    node!("timers/promises", "timers_promises"),
    node!("url", "url"),
    node!("util", "util"),
    node!("util/types", "util_types"),
];

pub fn install(runtime: &Runtime, policy: Policy, host: Host) -> Result<(), String> {
    let mut names = HashSet::new();
    let mut loader = BuiltinLoader::default();
    for &(name, source) in BUILTINS {
        names.insert(name.to_owned());
        loader.add_module(name, source);
    }

    // Registry introspection must never import other modules on the guest's
    // behalf or expose the operator's custom ESM names.
    names.insert("node:module".to_owned());
    let mut public: Vec<_> = names
        .iter()
        .filter_map(|name| name.strip_prefix("node:"))
        .collect();
    public.sort_unstable();
    loader.add_module(
        "node:module",
        format!(
            "const names = {};\n{}",
            json!(public),
            include_str!("node_module.js")
        ),
    );

    // The deployment can supply extra JavaScript modules. Neither the host
    // environment nor any mechanism for changing this registry reaches JS.
    if let Some(raw) = env::var_os("MCP_JS_MODULES") {
        if raw.len() > 256 * 1024 {
            return Err("MCP_JS_MODULES exceeds 256 KiB".into());
        }
        let modules: HashMap<String, String> = raw
            .to_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .ok_or("MCP_JS_MODULES must be a JSON object mapping names to ESM source strings")?;
        for (name, source) in modules {
            if name.is_empty()
                || name.trim() != name
                || name.starts_with("node:")
                || matches!(name.as_str(), "run_js.js" | "init.js" | "pre_run.js")
                || name.contains('\0')
                || source.contains('\0')
            {
                return Err("Invalid or reserved module in MCP_JS_MODULES".into());
            }
            names.insert(name.clone());
            loader.add_module(name, source);
        }
    }
    let resolver = ModuleResolver {
        names,
        policy,
        host: host.clone(),
    };
    host.register(runtime, resolver, loader);
    Ok(())
}
