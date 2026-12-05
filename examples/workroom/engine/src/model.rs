//! Adapt wrev's blocking Responses client to the engine's model callback.
use anyhow::{Context, Result};
use serde_json::{Value, json};

#[path = "../../vendor/wrev/src/model.rs"]
mod upstream;

pub fn default_model(token: &str) -> Result<String> {
    first_model(&upstream::models(token)?)
}

fn first_model(catalog: &[Value]) -> Result<String> {
    catalog
        .iter()
        .filter_map(|model| model["slug"].as_str())
        .find(|slug| !slug.trim().is_empty())
        .map(str::to_owned)
        .context("This ChatGPT account has no available models")
}

pub fn prompt(
    token: &str,
    model: &str,
    history: &[Value],
    definitions: &[Value],
    instructions: &str,
) -> Result<Vec<Value>> {
    // The ChatGPT plan route accepts local functions in a Responses namespace.
    let namespace = json!({
        "type": "namespace",
        "name": "workspace",
        "description": "MCP tools available in the user's selected Workroom folder.",
        "tools": definitions,
    });
    upstream::prompt(
        &upstream::client()?,
        token,
        model,
        history,
        &[namespace],
        instructions,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_the_first_usable_catalog_slug_in_server_order() {
        let models = [
            json!({"slug":" "}),
            json!({"slug":"one"}),
            json!({"slug":"two"}),
        ];
        assert_eq!(first_model(&models).unwrap(), "one");
        assert!(first_model(&[]).is_err());
    }
}
