//! One trusted, locally compiled Rego policy per execution. A policy can
//! restrict the host's configured capabilities, never turn them on.
use std::{cell::RefCell, env, rc::Rc};

use serde_json::{Value, json};

const RULE: &str = "data.mcp.wasi.allow";

#[derive(Clone)]
pub struct Policy(Rc<dyn Decision>);

trait Decision {
    fn allow(&self, capability: &str, details: &Value) -> bool;
}

struct HostDefaults;

impl Decision for HostDefaults {
    fn allow(&self, capability: &str, _: &Value) -> bool {
        // Managed MCP operations always require an explicit policy grant.
        !matches!(capability, "mcp_tools" | "mcp_proxy")
    }
}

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
        let policy = Self::load(claims)?;
        policy
            .allow("run_js", &json!({"code_bytes": code_bytes}))
            .then_some(policy)
            .ok_or(Error::Denied)
    }

    pub fn load(claims: &Value) -> Result<Self, Error> {
        let source = match env::var("MCP_JS_POLICY") {
            Ok(source) => source,
            Err(env::VarError::NotPresent) => return Ok(Self(Rc::new(HostDefaults))),
            Err(_) => return Err(Error::Config),
        };
        let mut engine = regorus::Engine::new();
        engine
            .add_policy("wasi.rego".into(), source)
            .map_err(|_| Error::Config)?;
        engine
            .compile_with_entrypoint(&RULE.into())
            .map_err(|_| Error::Config)?;
        Ok(Self(Rc::new(Evaluator {
            engine: RefCell::new(engine),
            claims: claims.clone(),
        })))
    }

    pub fn allow(&self, capability: &str, details: &Value) -> bool {
        self.0.allow(capability, details)
    }

    /// Apply the same key visibility rule to both catalogs and execution history.
    pub fn artifact_visible(&self, key: &str) -> bool {
        self.allow("artifact", &json!({"operation":"meta","key":key}))
    }
}

impl Decision for Evaluator {
    fn allow(&self, capability: &str, details: &Value) -> bool {
        let mut input = details.clone();
        input["capability"] = capability.into();
        input["claims"] = self.claims.clone();
        let mut engine = self.engine.borrow_mut();
        engine.set_input(regorus::Value::from(input));
        matches!(
            engine.eval_rule(RULE.into()),
            Ok(regorus::Value::Bool(true))
        )
    }
}
