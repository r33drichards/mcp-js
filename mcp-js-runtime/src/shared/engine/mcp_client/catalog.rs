//! Shared descriptor checks for the native and WASIX MCP clients.
use std::collections::HashMap;

use rmcp::model::Tool;

/// MCP clients validate these fields on the entire tools/list response.
/// Stubs only mirror the schema, so avoid compiling a validator on each read.
pub(crate) fn has_object_input(tool: &Tool) -> bool {
    let schema = &tool.input_schema;
    schema.get("type").is_some_and(|ty| ty == "object")
        && schema.get("properties").is_none_or(|props| {
            props
                .as_object()
                .is_some_and(|map| map.values().all(serde_json::Value::is_object))
        })
        && schema.get("required").is_none_or(|required| {
            required
                .as_array()
                .is_some_and(|names| names.iter().all(serde_json::Value::is_string))
        })
}

/// Count all names in this source before filtering. An app-only or malformed
/// descriptor sharing the name still makes the target ambiguous.
pub(crate) fn unique_tools(tools: &[Tool]) -> impl Iterator<Item = &Tool> {
    let mut unique = HashMap::with_capacity(tools.len());
    for tool in tools {
        unique
            .entry(tool.name.as_ref())
            .and_modify(|only| *only = false)
            .or_insert(true);
    }
    tools
        .iter()
        .filter(move |tool| !tool.name.is_empty() && unique[tool.name.as_ref()])
}

/// Only model-visible tools belong in the shared model and guest catalog.
/// A tool without visibility metadata defaults to both model and app.
pub(crate) fn model_visible(tool: &Tool) -> bool {
    let Some(meta) = &tool.meta else { return true };
    let Some(ui) = meta.get("ui") else {
        return true;
    };
    let Some(ui) = ui.as_object() else {
        return false;
    };
    ui.get("visibility").is_none_or(|visibility| {
        visibility
            .as_array()
            .is_some_and(|items| items.iter().any(|v| v == "model"))
    })
}
