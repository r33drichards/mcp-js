//! The standalone scheduler has no V8 dependency. Its host supplies
//! a local native decision function, evaluated anew for every effect.
use serde_json::{Value, json};
use std::sync::Arc;

pub const OPERATIONS: &[&str] = &[
    "cluster_open",
    "cluster_read",
    "cluster_scan",
    "cluster_write",
    "cluster_flush",
    "cluster_bind",
    "cluster_accept",
    "cluster_receive",
    "cluster_respond",
    "cluster_rpc",
    "cluster_entropy",
    "scheduler_reserve",
    "scheduler_submit",
    "scheduler_admit",
    "scheduler_cancel",
    "scheduler_status",
    "scheduler_read",
    "scheduler_write",
    "scheduler_flush",
    "scheduler_open",
    "scheduler_secret",
    "scheduler_entropy",
    "scheduler_bind",
    "runtime.environment",
    "runtime.signal",
    "diagnostics.log",
];

type Decision = dyn Fn(&Value) -> Result<Option<Value>, String> + Send + Sync;

#[derive(Clone, Default)]
pub struct ServiceIo(Option<Arc<Decision>>);

impl ServiceIo {
    pub fn native(
        decide: impl Fn(&Value) -> Result<Option<Value>, String> + Send + Sync + 'static,
    ) -> Result<Self, String> {
        Ok(Self(Some(Arc::new(decide))))
    }

    pub fn check(&self, operation: &'static str, metadata: Value) -> Result<(), String> {
        if !OPERATIONS.contains(&operation) {
            return Err(format!("unclassified service operation {operation}"));
        }
        let input = json!({"caller":"service","operation":operation,"metadata":metadata});
        if let Some(callback) = &self.0
            && callback(&input)? == Some(json!({"allow":true}))
        {
            return Ok(());
        }
        Err(format!(
            "service.{operation} denied because no pre-hook approved the operation"
        ))
    }

    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self::native(|_| Ok(Some(json!({"allow":true})))).unwrap()
    }
}
