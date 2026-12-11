use deno_core::JsRuntime;

const WEB_COMPAT_FILES: &[(&str, &str)] = &[
    ("<web-compat-events>", include_str!("web_compat/events.js")),
    (
        "<web-compat-structured-clone>",
        include_str!("web_compat/structured_clone.js"),
    ),
    ("<web-compat-globals>", include_str!("web_compat/globals.js")),
];

fn user_agent_prelude() -> String {
    format!(
        "globalThis.__mcpV8UserAgent = 'mcp-v8/{}';",
        env!("CARGO_PKG_VERSION")
    )
}

fn extras_sources() -> Vec<(&'static str, String)> {
    vec![
        (
            "<web-compat-streams>",
            include_str!("web_compat/vendor/web-streams-polyfill.js").to_string(),
        ),
        (
            "<web-compat-urlpattern>",
            include_str!("web_compat/urlpattern.js").to_string(),
        ),
        (
            "<web-compat-streams-extra>",
            include_str!("web_compat/streams_extra.js").to_string(),
        ),
        (
            "<web-compat-compression>",
            include_str!("web_compat/compression.js").to_string(),
        ),
        (
            "<web-compat-fetch-classes>",
            include_str!("web_compat/fetch_classes.js").to_string(),
        ),
        (
            "<web-compat-wasm-streaming>",
            include_str!("web_compat/wasm_streaming.js").to_string(),
        ),
    ]
}

pub fn inject_web_compat_extras(runtime: &mut JsRuntime) -> Result<(), String> {
    for (name, source) in extras_sources() {
        runtime
            .execute_script(name, source)
            .map_err(|e| format!("Failed to install {}: {}", name, e))?;
    }
    Ok(())
}

pub fn inject_web_compat_extras_snapshot(
    runtime: &mut deno_core::JsRuntimeForSnapshot,
) -> Result<(), String> {
    for (name, source) in extras_sources() {
        runtime
            .execute_script(name, source)
            .map_err(|e| format!("Failed to install {}: {}", name, e))?;
    }
    Ok(())
}

pub fn inject_web_compat(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<web-compat-ua>", user_agent_prelude())
        .map_err(|e| format!("Failed to set user agent: {}", e))?;
    for (name, source) in WEB_COMPAT_FILES {
        runtime
            .execute_script(*name, source.to_string())
            .map_err(|e| format!("Failed to install {}: {}", name, e))?;
    }
    Ok(())
}

pub fn inject_web_compat_snapshot(
    runtime: &mut deno_core::JsRuntimeForSnapshot,
) -> Result<(), String> {
    runtime
        .execute_script("<web-compat-ua>", user_agent_prelude())
        .map_err(|e| format!("Failed to set user agent: {}", e))?;
    for (name, source) in WEB_COMPAT_FILES {
        runtime
            .execute_script(*name, source.to_string())
            .map_err(|e| format!("Failed to install {}: {}", name, e))?;
    }
    Ok(())
}
