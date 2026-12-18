//! Naming and offline JSON Schema checks for forwarded tools in both servers.
use rmcp::model::JsonObject;
use serde_json::Value;

pub(crate) fn qualified_name(alias: &str, name: &str, prefixes: &[&str]) -> Option<String> {
    if name.is_empty()
        || alias.len() + 2 + name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return None;
    }
    let qualified = format!("{alias}__{name}");
    if prefixes.iter().any(|prefix| qualified.starts_with(prefix)) {
        return None;
    }
    Some(qualified)
}

// A schema from a remote source must not resolve a URL or open a local file.
// Keep this restriction even if another crate enables the default features.
pub(crate) struct NoExternal;
impl jsonschema::Retrieve for NoExternal {
    fn retrieve(
        &self,
        _: &jsonschema::Uri<String>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err("External schema references disabled".into())
    }
}

pub(crate) fn validator(schema: &JsonObject) -> Option<jsonschema::Validator> {
    jsonschema::options()
        .with_retriever(NoExternal)
        .build(&Value::Object(schema.clone()))
        .ok()
}
