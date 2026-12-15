//! SEP-2243 for Events methods. rmcp 3.14 handles standard MCP methods;
//! these extension requests need the same rules on both HTTP legs.

use super::*;
use base64::{Engine, prelude::BASE64_STANDARD};
use http::{HeaderMap, HeaderName, HeaderValue};
use std::collections::{HashMap, HashSet};

fn mismatch() -> ErrorData {
    ErrorData::header_mismatch("Event header does not match request", None)
}

pub(super) fn encode(value: &str) -> Result<HeaderValue, ErrorData> {
    if value.trim() != value
        || value.bytes().any(|b| !(32..=126).contains(&b))
        || (value.starts_with("=?base64?") && value.ends_with("?="))
    {
        HeaderValue::from_str(&format!("=?base64?{}?=", BASE64_STANDARD.encode(value)))
            .map_err(|_| invalid())
    } else {
        HeaderValue::from_str(value).map_err(|_| invalid())
    }
}

fn singleton(headers: &HeaderMap, name: &str) -> Result<Option<String>, ErrorData> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(mismatch());
    }
    let raw = first.to_str().map_err(|_| mismatch())?;
    if let Some(encoded) = raw
        .strip_prefix("=?base64?")
        .and_then(|s| s.strip_suffix("?="))
    {
        let bytes = BASE64_STANDARD.decode(encoded).map_err(|_| mismatch())?;
        return Ok(Some(String::from_utf8(bytes).map_err(|_| mismatch())?));
    }
    Ok(Some(raw.into()))
}

pub(super) fn validate(headers: &HeaderMap, method: &str, params: &Value) -> Result<(), ErrorData> {
    let name = singleton(headers, "mcp-name")?;
    if method == LIST {
        if name.is_some() || headers.keys().any(|k| k.as_str().starts_with("mcp-param-")) {
            return Err(mismatch());
        }
    } else if name.is_none() || name.as_deref() != params.get("name").and_then(Value::as_str) {
        return Err(mismatch());
    }
    Ok(())
}

#[derive(Default)]
struct Annotations {
    names: HashSet<HeaderName>,
    headers: HashMap<HeaderName, HeaderValue>,
}

impl Annotations {
    fn walk(
        &mut self,
        schema: &JsonObject,
        argument: &Value,
        path: Option<usize>,
        incoming: Option<&HeaderMap>,
    ) -> Result<(), ErrorData> {
        if let Some(annotation) = schema.get("x-mcp-header") {
            if path.is_none_or(|depth| depth == 0) {
                return Err(malformed());
            }
            let label = annotation
                .as_str()
                .filter(|h| !h.is_empty())
                .ok_or_else(malformed)?;
            let header = HeaderName::from_bytes(format!("Mcp-Param-{label}").as_bytes())
                .map_err(|_| malformed())?;
            if !self.names.insert(header.clone())
                || !matches!(
                    schema.get("type").and_then(Value::as_str),
                    Some("string" | "boolean" | "integer")
                )
            {
                return Err(malformed());
            }
            let text = match argument {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                Value::Bool(_) | Value::Number(_) => Some(argument.to_string()),
                _ => return Err(invalid()),
            };
            if let Some(headers) = incoming {
                let raw = singleton(headers, header.as_str())?;
                if raw != text
                    && !(argument.is_number()
                        && raw.as_deref().is_some_and(|s| integer_matches(s, argument)))
                {
                    return Err(mismatch());
                }
            }
            if let Some(text) = text {
                self.headers.insert(header, encode(&text)?);
            }
        }
        // An annotation is legal only at the end of a chain of properties.
        // Walk other schema branches to reject annotations hidden in unions,
        // array items or definitions. Instance data is not a schema.
        for (key, sub) in schema {
            match key.as_str() {
                "properties" | "$defs" | "definitions" | "dependencies" | "dependentSchemas"
                | "patternProperties" => {
                    let next = if key == "properties" {
                        path.map(|d| d + 1)
                    } else {
                        None
                    };
                    if let Some(properties) = sub.as_object() {
                        for (name, prop) in properties {
                            if let Some(object) = prop.as_object() {
                                self.walk(object, &argument[name], next, incoming)?;
                            }
                        }
                    }
                }
                "const" | "default" | "examples" | "enum" | "dependentRequired" => {}
                _ => {
                    if let Some(object) = sub.as_object() {
                        self.walk(object, &Value::Null, None, incoming)?;
                    }
                    if let Some(branches) = sub.as_array() {
                        for branch in branches.iter().filter_map(Value::as_object) {
                            self.walk(branch, &Value::Null, None, incoming)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn integer_matches(raw: &str, expected: &Value) -> bool {
    fn integer(n: &Value) -> Option<i64> {
        n.as_i64().or_else(|| {
            n.as_f64()
                .filter(|f| f.fract() == 0. && f.abs() < 9_007_199_254_740_992.)
                .map(|f| f as i64)
        })
    }
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|n| integer(&n))
        .is_some_and(|n| Some(n) == integer(expected))
}

pub(super) fn parameters(
    schema: &JsonObject,
    args: &Value,
    incoming: Option<&HeaderMap>,
) -> Result<HashMap<HeaderName, HeaderValue>, ErrorData> {
    let mut annotations = Annotations::default();
    annotations.walk(schema, args, Some(0), incoming)?;
    if let Some(headers) = incoming
        && headers.keys().any(|name| {
            name.as_str().starts_with("mcp-param-") && !annotations.names.contains(name)
        })
    {
        return Err(mismatch());
    }
    Ok(annotations.headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> JsonObject {
        json!({
            "type":"object",
            "properties":{
                "filter":{"type":"object","properties":{
                    "region":{"type":"string","x-mcp-header":"Region"},
                    "count":{"type":"integer","x-mcp-header":"Count"}
                }},
                "quiet":{"type":"boolean","x-mcp-header":"Quiet"},
                "other":{"type":"string"}
            }
        })
        .as_object()
        .unwrap()
        .clone()
    }

    #[test]
    fn named_methods_require_one_matching_name_and_list_requires_none() {
        for name in [
            "east__issue.updated",
            "east__配送",
            "=?base64?YQ==?=",
            " a\n",
        ] {
            let mut headers = HeaderMap::new();
            let params = json!({"name":name});
            assert!(validate(&headers, POLL, &params).is_err());
            headers.insert("mcp-name", encode(name).unwrap());
            assert!(validate(&headers, POLL, &params).is_ok());
            assert!(validate(&headers, STREAM, &params).is_ok());
            assert!(validate(&headers, STREAM, &json!({"name":"other"})).is_err());
            assert!(validate(&headers, LIST, &params).is_err());
            headers.append("mcp-name", encode(name).unwrap());
            assert_eq!(
                validate(&headers, POLL, &params).unwrap_err().code,
                ErrorCode::HEADER_MISMATCH
            );
        }
        let mut headers = HeaderMap::new();
        assert!(validate(&headers, LIST, &json!({})).is_ok());
        headers.insert("mcp-param-region", "fake".parse().unwrap());
        assert!(validate(&headers, LIST, &json!({})).is_err());
    }

    #[test]
    fn rebuilds_only_declared_parameters_and_validates_nested_values() {
        let schema = schema();
        let args = json!({"filter":{"region":"west\n","count":42},"quiet":false,"other":"private"});
        let outgoing = parameters(&schema, &args, None).unwrap();
        assert_eq!(outgoing.len(), 3);
        let mut headers: HeaderMap = outgoing.clone().into_iter().collect();
        assert_eq!(headers["mcp-param-region"], "=?base64?d2VzdAo=?=");
        assert_eq!(headers["mcp-param-quiet"], "false");
        headers.insert("mcp-param-count", "42.0".parse().unwrap());
        assert_eq!(
            parameters(&schema, &args, Some(&headers)).unwrap(),
            outgoing
        );
        for (header, value) in [
            ("mcp-param-count", "42.5"),
            ("mcp-param-count", "43"),
            ("mcp-param-other", "private"),
            ("mcp-param-region", "=?base64?%?="),
            ("mcp-param-region", "west"),
        ] {
            let mut bad = headers.clone();
            bad.insert(header, value.parse().unwrap());
            assert_eq!(
                parameters(&schema, &args, Some(&bad)).unwrap_err().code,
                ErrorCode::HEADER_MISMATCH
            );
        }
        headers.append("mcp-param-count", "42".parse().unwrap());
        assert!(parameters(&schema, &args, Some(&headers)).is_err());
        headers.remove("mcp-param-count");
        assert!(parameters(&schema, &args, Some(&headers)).is_err());
        assert!(parameters(&schema, &json!({}), Some(&headers)).is_err());
        assert!(
            parameters(&schema, &json!({}), Some(&HeaderMap::new()))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rejects_invalid_annotations_but_ignores_examples_and_instance_data() {
        let property = json!({"type":"string","x-mcp-header":"region"});
        for invalid in [
            property.clone(),
            json!({"properties":{"a":property,"b":{"type":"integer","x-mcp-header":"REGION"}}}),
            json!({"properties":{"a":{"type":"number","x-mcp-header":"N"}}}),
            json!({"properties":{"a":{"type":"string","x-mcp-header":"bad:name"}}}),
            json!({"oneOf":[{"properties":{"a":property}}]}),
            json!({"$defs":{"a":property}}),
            json!({"properties":{"items":{"type":"array","items":property}}}),
        ] {
            assert!(parameters(invalid.as_object().unwrap(), &Value::Null, None).is_err());
        }
        let valid = json!({"examples":[property],"properties":{"x-mcp-header":{"type":"string"}}});
        assert!(parameters(valid.as_object().unwrap(), &Value::Null, None).is_ok());
    }
}
