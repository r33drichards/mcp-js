use std::path::Path;

use cedar_policy::{
    Authorizer, Context, Decision, Entities, EntityId, EntityUid, PolicySet, Request,
    RestrictedExpression,
};
use serde_json::Value;

use super::Phase;

#[derive(Debug)]
pub struct CedarHookEvaluator {
    policies: PolicySet,
}

impl CedarHookEvaluator {
    pub(super) fn from_file(path: &Path) -> Result<Self, String> {
        let source = std::fs::read_to_string(path)
            .map_err(|e| format!("Failed to read Cedar hook '{}': {e}", path.display()))?;
        let policies = source
            .parse()
            .map_err(|e| format!("Failed to parse Cedar hook '{}': {e}", path.display()))?;
        Ok(Self { policies })
    }

    pub(super) fn evaluate(
        &self,
        phase: &Phase,
        payload: &Value,
        op: &str,
    ) -> Result<bool, String> {
        let (action, fields) = match phase {
            Phase::Pre => ("pre", vec![("input".to_string(), cedar_value(payload)?)]),
            Phase::Post => (
                "post",
                vec![
                    ("input".to_string(), cedar_value(&payload["input"])?),
                    ("output".to_string(), cedar_value(&payload["output"])?),
                ],
            ),
        };
        let context =
            Context::from_pairs(fields).map_err(|e| format!("Invalid Cedar hook context: {e}"))?;
        let request = Request::new(
            entity("HookPrincipal", "sandbox")?,
            entity("Action", action)?,
            entity("HookResource", op)?,
            context,
            None,
        )
        .map_err(|e| format!("Invalid Cedar hook request: {e}"))?;
        let response =
            Authorizer::new().is_authorized(&request, &self.policies, &Entities::empty());
        // Cedar normally skips an errored policy. An errored forbid must
        // never let a matching permit open the gate.
        if let Some(error) = response.diagnostics().errors().next() {
            return Err(format!("Cedar hook evaluation failed: {error}"));
        }
        Ok(response.decision() == Decision::Allow)
    }
}

fn entity(kind: &str, id: &str) -> Result<EntityUid, String> {
    let kind = kind
        .parse()
        .map_err(|e| format!("Invalid Cedar hook entity type: {e}"))?;
    Ok(EntityUid::from_type_name_and_id(kind, EntityId::new(id)))
}

fn cedar_value(value: &Value) -> Result<RestrictedExpression, String> {
    // Construct literal values directly so JSON keys such as __entity and
    // __extn cannot be interpreted as Cedar JSON escapes.
    match value {
        Value::Null => Ok(RestrictedExpression::new_entity_uid(entity(
            "Json", "null",
        )?)),
        Value::Bool(value) => Ok(RestrictedExpression::new_bool(*value)),
        Value::String(value) => Ok(RestrictedExpression::new_string(value.clone())),
        Value::Number(value) => value
            .as_i64()
            .map(RestrictedExpression::new_long)
            .ok_or_else(|| "Cedar hook context numbers must be signed 64-bit integers".to_string()),
        Value::Array(values) => {
            let values = values
                .iter()
                .map(cedar_value)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(RestrictedExpression::new_set(values))
        }
        Value::Object(fields) => {
            let fields = fields
                .iter()
                .map(|(key, value)| Ok((key.clone(), cedar_value(value)?)))
                .collect::<Result<Vec<_>, String>>()?;
            RestrictedExpression::new_record(fields)
                .map_err(|e| format!("Invalid Cedar hook context record: {e}"))
        }
    }
}
