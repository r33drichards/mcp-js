//! One trusted, locally compiled Rego policy per execution. A policy can
//! restrict the host's configured capabilities, never turn them on.
use std::{cell::RefCell, env, rc::Rc};

use serde_json::{Value, json};

const RULE: &str = "data.mcp.wasi.allow";

#[derive(Clone)]
pub struct Policy(Option<Rc<Evaluator>>);

struct Evaluator {
    engine: RefCell<regorus::Engine>,
    claims: Value,
}

pub enum Error {
    Config,
    Denied,
}

impl Error {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Config => "Invalid MCP_JS_POLICY configuration",
            Self::Denied => "Execution denied by policy",
        }
    }
}

impl Policy {
    pub fn authorize(claims: &Value, code_bytes: usize) -> Result<Self, Error> {
        let source = match env::var("MCP_JS_POLICY") {
            Ok(source) => source,
            Err(env::VarError::NotPresent) => return Ok(Self(None)),
            Err(_) => return Err(Error::Config),
        };
        let mut engine = regorus::Engine::new();
        engine
            .add_policy("wasi.rego".into(), source)
            .map_err(|_| Error::Config)?;
        engine
            .compile_with_entrypoint(&RULE.into())
            .map_err(|_| Error::Config)?;
        let policy = Self(Some(Rc::new(Evaluator {
            engine: RefCell::new(engine),
            claims: claims.clone(),
        })));
        if !policy.allow("run_js", &json!({"code_bytes": code_bytes})) {
            return Err(Error::Denied);
        }
        Ok(policy)
    }

    pub fn allow(&self, capability: &str, details: &Value) -> bool {
        let Some(evaluator) = &self.0 else {
            return true;
        };
        let mut input = details.clone();
        input["capability"] = capability.into();
        input["claims"] = evaluator.claims.clone();
        let mut engine = evaluator.engine.borrow_mut();
        engine.set_input(regorus::Value::from(input));
        matches!(
            engine.eval_rule(RULE.into()),
            Ok(regorus::Value::Bool(true))
        )
    }
}
