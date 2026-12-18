//! Execution-local events ordered against the native console byte stream.
use crate::engine::console::ConsoleLogState;
use deno_core::{JsRuntime, OpState, op2};
use deno_error::JsErrorBox;
use std::sync::Arc;

/// The current submission owns this sink. V8 snapshots retain only JavaScript
/// functions, which must resolve the grant again each time they are called.
pub trait ExecutionEvents: Send + Sync {
    fn cancellation(&self) -> tokio_util::sync::CancellationToken;
    fn emit(&self, text: String, offset: u64) -> Result<(), String>;
    fn notify(&self, text: String, offset: u64) -> Result<(), String>;
    fn yield_now(&self, offset: u64) -> Result<(), String>;
}

fn sink(state: &OpState) -> Result<&dyn ExecutionEvents, JsErrorBox> {
    state
        .try_borrow::<Arc<dyn ExecutionEvents>>()
        .map(Arc::as_ref)
        .ok_or_else(|| JsErrorBox::generic("Execution events unavailable for this submission"))
}

fn offset(state: &OpState) -> u64 {
    state
        .try_borrow::<ConsoleLogState>()
        .map_or(0, ConsoleLogState::accepted_bytes)
}

#[op2(fast)]
pub(super) fn op_execution_emit(
    state: &mut OpState,
    #[string] text: String,
) -> Result<(), JsErrorBox> {
    sink(state)?
        .emit(text, offset(state))
        .map_err(JsErrorBox::generic)
}

#[op2(fast)]
pub(super) fn op_execution_notify(
    state: &mut OpState,
    #[string] text: String,
) -> Result<(), JsErrorBox> {
    sink(state)?
        .notify(text, offset(state))
        .map_err(JsErrorBox::generic)
}

#[op2(fast)]
pub(super) fn op_execution_yield(state: &mut OpState) -> Result<(), JsErrorBox> {
    let events = sink(state)?;
    // Publish the partial page before waking the observer for this boundary.
    if let Some(console) = state.try_borrow::<ConsoleLogState>() {
        console.flush().map_err(JsErrorBox::generic)?;
    }
    events.yield_now(offset(state)).map_err(JsErrorBox::generic)
}

pub(super) fn inject(runtime: &mut JsRuntime) -> Result<(), String> {
    let script = match runtime
        .op_state()
        .borrow()
        .try_borrow::<Arc<dyn ExecutionEvents>>()
    {
        Some(_) => concat!(
            include_str!("../../../../mcp-js-runtime/src/executions/interactive/events.js"),
            "(Deno.core.ops.op_execution_emit, Deno.core.ops.op_execution_notify, Deno.core.ops.op_execution_yield);"
        ),
        None => {
            "if (globalThis.execution?.[Symbol.for('mcp-js.execution')]) { delete globalThis.execution; }"
        }
    };
    runtime
        .execute_script("<execution-setup>", script)
        .map_err(|e| format!("Failed to configure execution events: {e}"))?;
    Ok(())
}
