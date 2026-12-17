use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use rquickjs::{CatchResultExt, Context, Ctx, Error, Function, Module, Runtime};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::artifacts::{self, Artifacts};
use crate::policy::{self, Policy};
use crate::{files, modules, web};

#[path = "../../server/src/engine/guest.rs"]
mod guest;
use guest::{GuestProgram, StatelessResult};

#[path = "../../server/src/engine/limits.rs"]
mod limits;
#[path = "../../server/src/engine/typescript.rs"]
pub(crate) mod typescript;

const MAX_OUTPUT: usize = 256 * 1024;
const MAX_HEAP_MB: usize = 32;

/// Advertise the same clamping behavior as the native execution limits.
pub fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "code": {"type": "string"},
            "heap_memory_max_mb": {
                "type": "integer",
                "minimum": 0,
                "default": MAX_HEAP_MB,
                "description": format!("Heap size in MiB, clamped to {}–{MAX_HEAP_MB}.", limits::MIN_HEAP_MEMORY_MB)
            },
            "execution_timeout_secs": {
                "type": "integer",
                "minimum": 1,
                "maximum": limits::MAX_EXECUTION_TIMEOUT_SECS,
                "default": limits::DEFAULT_EXECUTION_TIMEOUT_SECS,
                "description": format!("Timeout in seconds, capped at {}.", limits::DEFAULT_EXECUTION_TIMEOUT_SECS)
            }
        },
        "required": ["code"],
        "additionalProperties": false
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunJs {
    code: String,
    heap_memory_max_mb: Option<usize>,
    execution_timeout_secs: Option<u64>,
}

#[derive(Default)]
struct Console {
    output: String,
    overflow: bool,
}

impl Console {
    fn write(&mut self, message: String, level: i32) {
        let prefix = match level {
            1 => "[INFO] ",
            2 => "[WARN] ",
            3 => "[ERROR] ",
            _ => "",
        };
        if self.output.len() + prefix.len() + message.len() + 1 > MAX_OUTPUT {
            self.overflow = true;
        } else if !self.overflow {
            self.output.push_str(prefix);
            self.output.push_str(&message);
            self.output.push('\n');
        }
    }
}

#[derive(Serialize)]
pub struct RunResult {
    #[serde(flatten)]
    pub result: StatelessResult,
    #[serde(skip_serializing_if = "Artifacts::is_empty")]
    pub artifacts: Artifacts,
}

pub fn run_js(args: RunJs, claims: &Value) -> Result<RunResult, policy::Error> {
    let policy = Policy::authorize(claims, args.code.len())?;
    let outputs = Rc::new(RefCell::new(Artifacts::default()));
    let console = Rc::new(RefCell::new(Console::default()));
    let result = prepare(args)
        .and_then(|program| execute(program, console.clone(), policy, outputs.clone()));
    let mut output = std::mem::take(&mut console.borrow_mut().output);
    // Match native line-mode reads. Drop only the final console separator,
    // preserving newlines supplied by the guest, including trailing ones.
    if output.ends_with('\n') {
        output.pop();
    }
    let result = match result {
        Ok(()) => StatelessResult::Completed { output },
        Err(mut error) => {
            error.truncate(error.floor_char_boundary(4096));
            StatelessResult::Failed {
                output,
                error: Some(error),
            }
        }
    };
    Ok(RunResult {
        result,
        artifacts: std::mem::take(&mut *outputs.borrow_mut()),
    })
}

fn prepare(args: RunJs) -> Result<GuestProgram, String> {
    let limits = limits::normalize_execution_limits(
        MAX_HEAP_MB * limits::BYTES_PER_MEGABYTE,
        limits::DEFAULT_EXECUTION_TIMEOUT_SECS,
        args.heap_memory_max_mb,
        args.execution_timeout_secs,
    )?;
    GuestProgram::javascript(&args.code, limits)
}

struct Bindings {
    policy: Policy,
    outputs: Rc<RefCell<Artifacts>>,
    #[cfg(feature = "wasix")]
    network: crate::net::Network,
}

fn execute(
    program: GuestProgram,
    console: Rc<RefCell<Console>>,
    policy: Policy,
    outputs: Rc<RefCell<Artifacts>>,
) -> Result<(), String> {
    let start = Instant::now();
    let deadline = start + program.timeout;

    let runtime = Runtime::new().map_err(|e| e.to_string())?;
    runtime.set_memory_limit(program.memory_bytes);
    runtime.set_max_stack_size(256 * 1024);
    let sink = console.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        Instant::now() >= deadline || sink.borrow().overflow
    })));
    let rejected = Rc::new(Cell::new(0_i32));
    let count = rejected.clone();
    runtime.set_host_promise_rejection_tracker(Some(Box::new(move |_, _, _, handled| {
        count.set(count.get() + if handled { -1 } else { 1 });
    })));

    #[cfg(feature = "wasix")]
    let network = crate::net::Network::new(policy.clone(), deadline)?;
    modules::install(
        &runtime,
        policy.clone(),
        #[cfg(feature = "wasix")]
        network.clone(),
    )?;
    let bindings = Bindings {
        policy,
        outputs,
        #[cfg(feature = "wasix")]
        network,
    };
    let context = Context::full(&runtime).map_err(|e| e.to_string())?;
    let result = context.with(|ctx| {
        evaluate(
            &ctx,
            program.code,
            start,
            deadline,
            console.clone(),
            bindings,
        )
        .catch(&ctx)
        .map_err(|e| e.to_string())
    });
    if Instant::now() >= deadline {
        return Err("Execution timed out".into());
    }
    if console.borrow().overflow {
        return Err("Console output exceeded 256 KiB".into());
    }
    result?;
    if rejected.get() > 0 {
        return Err("Unhandled promise rejection".into());
    }
    Ok(())
}

fn evaluate(
    ctx: &Ctx<'_>,
    code: String,
    start: Instant,
    deadline: Instant,
    console: Rc<RefCell<Console>>,
    bindings: Bindings,
) -> rquickjs::Result<()> {
    let sink = console.clone();
    let write = Function::new(ctx.clone(), move |message: String, level: i32| {
        sink.borrow_mut().write(message, level);
    })?;
    let now = Function::new(ctx.clone(), move || start.elapsed().as_millis() as f64)?;
    // Keep the native wrappers' Deno binding lexical, never global.
    let install: Function = ctx.eval(concat!(
        "(function (Deno) {",
        include_str!("../../server/src/engine/console.js"),
        include_str!("../../server/src/engine/timers.js"),
        "})"
    ))?;
    let bootstrap: Function = ctx.eval(include_str!("timers.js"))?;
    let advance: Function = bootstrap.call((write, now, install))?;
    ctx.eval::<(), _>(concat!(
        include_str!("../../server/src/engine/web_compat/events.js"),
        include_str!("../../server/src/engine/web_compat/structured_clone.js"),
        include_str!("../../server/src/engine/web_compat/globals.js")
    ))?;

    web::install(ctx)?;
    #[cfg(feature = "wasix")]
    bindings.network.install(ctx)?;
    files::install(ctx, bindings.policy.clone())?;
    artifacts::install(ctx, bindings.policy, bindings.outputs)?;

    let module = Module::evaluate(ctx.clone(), "run_js.js", code)?;
    loop {
        if let Err(err) = ctx.drain_jobs() {
            return Err(ctx.throw(err.into_value(ctx)?));
        }
        let done = module.result::<()>().transpose()?.is_some();
        let delay: i32 = advance.call(())?;
        if delay < 0 {
            return if done { Ok(()) } else { Err(Error::WouldBlock) };
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || console.borrow().overflow {
            return Ok(()); // execute reports the limit even when the guest caught an error.
        }
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay as u64).min(remaining));
        }
    }
}
