//! Timer APIs (`setTimeout`, `clearTimeout`) for the JavaScript runtime.
//!
//! Provides a single async op (`op_timer_sleep`) that sleeps for a given
//! number of milliseconds using `tokio::time::sleep`. The JS wrapper builds
//! `setTimeout` / `clearTimeout` on top of this op.

use super::hooks::{
    inventory as ops,
    io::{Authorized, Request},
};
use deno_core::{JsRuntime, OpState, op2};
use deno_error::JsErrorBox;
use std::{cell::RefCell, rc::Rc};

// ── Async deno_core op ──────────────────────────────────────────────────

/// Async op: sleeps for `delay_ms` milliseconds. Called from JS via
/// `Deno.core.ops.op_timer_sleep(delay_ms)`.
/// Returns a Promise that resolves after the delay.
#[op2]
async fn op_timer_sleep(
    state: Rc<RefCell<OpState>>,
    #[number] delay_ms: u64,
) -> Result<(), JsErrorBox> {
    let input = serde_json::json!({"delay_ms":delay_ms});
    let request = Request::new(&state.borrow(), ops::TimerSleep, input);
    // Interrupt the pending operation, keeping Deno's event loop alive to
    // settle its promise before the snapshot creator can consume the isolate.
    let stop = state
        .borrow()
        .try_borrow::<std::sync::Arc<dyn super::mcp_client::ExecutionEvents>>()
        .map(|events| events.cancellation())
        .unwrap_or_default();
    tokio::select! {
        biased;
        _ = stop.cancelled() => Err(JsErrorBox::generic("Execution cancelled")),
        result = request.run(sleep) => result,
    }
}

async fn sleep(grant: Authorized<ops::TimerSleep>) -> Result<(), JsErrorBox> {
    #[derive(serde::Deserialize)]
    struct Delay {
        delay_ms: u64,
    }
    let delay: Delay = grant.into_input()?;
    tokio::time::sleep(std::time::Duration::from_millis(delay.delay_ms)).await;
    Ok(())
}

// ── Extension registration ──────────────────────────────────────────────

crate::engine::hooks::inventory::registered_extension!(timers_ext, ops = [op_timer_sleep],);

/// Create the timers extension for use in `RuntimeOptions::extensions`.
pub fn create_extension() -> deno_core::Extension {
    timers_ext::init()
}

// ── Inject timer JS wrappers into the global scope ──────────────────────

/// Inject `globalThis.setTimeout` and `globalThis.clearTimeout` JS wrappers.
/// Must be called after the runtime is created (with the timers extension)
/// but before user code runs and before sandbox hardening (which freezes ops).
pub fn inject_timers(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<timers-setup>", TIMERS_JS_WRAPPER.to_string())
        .map_err(|e| format!("Failed to install timers wrapper: {}", e))?;
    Ok(())
}

/// JavaScript wrapper that provides the HTML spec timer API:
/// `setTimeout` / `clearTimeout` / `setInterval` / `clearInterval`.
///
/// The async op `Deno.core.ops.op_timer_sleep(delay_ms)` returns a
/// Promise<void> that resolves after the delay. The wrapper manages timer
/// IDs, cancellation, and the spec's argument-conversion quirks on the JS
/// side:
/// - the timeout is converted per WebIDL `long` (ToNumber then ToInt32, so
///   2^32 wraps to 0), and negative values clamp to 0;
/// - non-function handlers are converted to strings at call time and
///   compiled/run in global scope at fire time (indirect eval);
/// - extra arguments are passed to the handler;
/// - nested timers deeper than 5 levels clamp to a 4ms minimum;
/// - `clearTimeout` and `clearInterval` share one ID space.
const TIMERS_JS_WRAPPER: &str = shared_js!("timers.js");
