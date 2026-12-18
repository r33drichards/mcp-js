//! One trusted, locally compiled Rego policy per execution. A policy can
//! restrict the host's configured capabilities, never turn them on.
use crate::embedded::Settings;
use std::{cell::RefCell, rc::Rc};

use serde_json::{Value, json};

const RULE: &str = "data.mcp.wasi.allow";

#[derive(Clone)]
pub struct Policy {
    decisions: Rc<dyn Decision>,
    pub settings: Rc<Settings>,
}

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
    pub fn authorize(self, code_bytes: usize) -> Result<Self, Error> {
        self.allow("run_js", &json!({"code_bytes": code_bytes}))
            .then_some(self)
            .ok_or(Error::Denied)
    }

    pub fn load(claims: &Value, settings: Rc<Settings>) -> Result<Self, Error> {
        let Some(source) = settings.config.policy.clone() else {
            return Ok(Self {
                decisions: Rc::new(HostDefaults),
                settings,
            });
        };
        let mut engine = regorus::Engine::new();
        engine
            .add_policy("wasi.rego".into(), source)
            .map_err(|_| Error::Config)?;
        engine
            .compile_with_entrypoint(&RULE.into())
            .map_err(|_| Error::Config)?;
        Ok(Self {
            settings,
            decisions: Rc::new(Evaluator {
                engine: RefCell::new(engine),
                claims: claims.clone(),
            }),
        })
    }

    pub fn allow(&self, capability: &str, details: &Value) -> bool {
        self.decisions.allow(capability, details)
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
