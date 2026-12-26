use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use rquickjs::{CatchResultExt, Context, Ctx, Error, Function, Module, Runtime};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::artifacts::{self, Artifacts};
use crate::host::{Host, Profile};
use crate::policy::Policy;
use crate::{modules, web};

#[path = "shared/engine/guest.rs"]
mod guest;
use guest::GuestProgram;
pub(crate) use guest::StatelessResult;

#[path = "shared/engine/limits.rs"]
mod limits;
#[path = "shared/engine/typescript.rs"]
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
                "description": "Optional timeout in seconds. Omit for no execution deadline."
            }
        },
        "required": ["code"],
        "additionalProperties": false
    })
}

#[derive(Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunJs {
    pub code: String,
    pub heap_memory_max_mb: Option<usize>,
    pub execution_timeout_secs: Option<u64>,
    #[cfg(all(feature = "network", feature = "command"))]
    pub wait: Option<bool>,
    #[cfg(feature = "network")]
    #[serde(default)]
    pub snapshot: bool,
    #[cfg(feature = "network")]
    pub heap: Option<String>,
}

/// The host controls cancellation and partial output without giving a guest
/// access to another execution or the directory backing the worker queue.
pub trait Observer {
    fn install<'js>(&self, _ctx: &Ctx<'js>, _deadline: Instant) -> rquickjs::Result<()> {
        Ok(())
    }

    fn console(&self, _message: &str) {}

    fn interrupted(&self, _output: &str) -> bool {
        false
    }

    fn sleep(&self, delay: Duration) {
        std::thread::sleep(delay);
    }
}

pub struct Inline;
impl Observer for Inline {}

pub struct Image {
    pub id: String,
    pub encoded: String,
}

pub trait Checkpoint {
    fn restoring(&self) -> bool;
    fn install<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>>;
    fn seal(&self, data: String) -> Result<Image, String>;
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

pub struct Finished {
    pub output: String,
    pub status: &'static str,
    pub error: Option<String>,
    pub artifacts: Artifacts,
    pub image: Option<Image>,
}

enum Failure {
    Cancelled,
    Timeout,
    Script(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Script(message)
    }
}

impl RunJs {
    pub fn code_bytes(&self) -> usize {
        self.code.len()
    }
}

pub fn run_js(
    args: RunJs,
    policy: Policy,
    artifacts: Artifacts,
    observer: Rc<dyn Observer>,
    checkpoint: Option<Box<dyn Checkpoint>>,
) -> Finished {
    let outputs = Rc::new(RefCell::new(artifacts));
    let console = Rc::new(RefCell::new(Console::default()));
    let result = prepare(args).map_err(Failure::Script).and_then(|program| {
        execute(
            program,
            console.clone(),
            policy,
            outputs.clone(),
            observer,
            checkpoint,
        )
    });
    let (status, error, image) = match result {
        Ok(image) => ("completed", None, image),
        Err(Failure::Cancelled) => ("cancelled", None, None),
        Err(Failure::Timeout) => ("timed_out", Some("Execution timed out".to_owned()), None),
        Err(Failure::Script(mut error)) => {
            error.truncate(error.floor_char_boundary(4096));
            ("failed", Some(error), None)
        }
    };
    Finished {
        // Preserve console separators for byte-based reads.
        output: std::mem::take(&mut console.borrow_mut().output),
        status,
        error,
        artifacts: std::mem::take(&mut *outputs.borrow_mut()),
        image,
    }
}

fn prepare(args: RunJs) -> Result<GuestProgram, String> {
    let limits = limits::normalize_execution_limits(
        MAX_HEAP_MB * limits::BYTES_PER_MEGABYTE,
        // Embedded runtime has no operator ceiling: omit the request for
        // no deadline, matching stock Code Mode.
        u64::MAX,
        args.heap_memory_max_mb,
        args.execution_timeout_secs,
    )?;
    GuestProgram::javascript(&args.code, limits)
}

struct Bindings {
    policy: Policy,
    outputs: Rc<RefCell<Artifacts>>,
    host: Host,
}

/// A fresh context is its own heap lineage. Each configured operator module
/// runs once, in order, before the submitted module. Only globals are shared.
struct Script {
    module: &'static str,
    prefix: &'static str,
    code: String,
}

impl Script {
    fn configured(
        source: Option<&str>,
        setting: &str,
        module: &'static str,
        prefix: &'static str,
    ) -> Result<Option<Self>, String> {
        source
            .map(|source| {
                if source.len() > crate::MAX_REQUEST as usize {
                    return Err(format!("{prefix}{setting} exceeds 256 KiB"));
                }
                if source.starts_with('@') {
                    return Err(format!("{prefix}{setting} requires inline source"));
                }
                let code = typescript::strip_typescript_types(source)
                    .map_err(|error| format!("{prefix}{error}"))?;
                Ok(Self {
                    module,
                    prefix,
                    code,
                })
            })
            .transpose()
    }

    fn stages(
        code: String,
        config: &crate::Config,
        restoring: bool,
    ) -> Result<impl Iterator<Item = Self> + use<>, String> {
        let init = Self::configured(
            config.init_script.as_deref().filter(|_| !restoring),
            "MCP_JS_INIT_SCRIPT",
            "init.js",
            "init script failed: ",
        )?;
        let before = Self::configured(
            config.pre_run_script.as_deref(),
            "MCP_JS_PRE_RUN_SCRIPT",
            "pre_run.js",
            "pre-run script failed: ",
        )?;
        let guest = Self {
            module: "run_js.js",
            prefix: "",
            code,
        };
        Ok(init.into_iter().chain(before).chain(std::iter::once(guest)))
    }
}

fn execute(
    program: GuestProgram,
    console: Rc<RefCell<Console>>,
    policy: Policy,
    outputs: Rc<RefCell<Artifacts>>,
    observer: Rc<dyn Observer>,
    checkpoint: Option<Box<dyn Checkpoint>>,
) -> Result<Option<Image>, Failure> {
    let start = Instant::now();
    let deadline = start
        .checked_add(program.timeout)
        .unwrap_or_else(|| start + std::time::Duration::from_secs(100 * 365 * 24 * 3600));
    let stages = Script::stages(
        program.code,
        &policy.settings.config,
        checkpoint.as_ref().is_some_and(|heap| heap.restoring()),
    )?;

    let runtime = Runtime::new().map_err(|e| e.to_string())?;
    runtime.set_memory_limit(program.memory_bytes);
    runtime.set_max_stack_size(256 * 1024);
    let sink = console.clone();
    let monitor = observer.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        let console = sink.borrow();
        Instant::now() >= deadline || console.overflow || monitor.interrupted(&console.output)
    })));
    let rejected = Rc::new(Cell::new(0_i32));
    let count = rejected.clone();
    runtime.set_host_promise_rejection_tracker(Some(Box::new(move |_, _, _, handled| {
        count.set(count.get() + if handled { -1 } else { 1 });
    })));

    let host = Host::open(policy.clone(), deadline)?;
    modules::install(&runtime, policy.clone(), host.clone())?;
    let bindings = Bindings {
        policy,
        outputs,
        host,
    };
    let context = Context::full(&runtime).map_err(|e| e.to_string())?;
    context.with(|ctx| {
        let advance = install(&ctx, start, console.clone(), bindings, observer.clone())
            .catch(&ctx)
            .map_err(|e| e.to_string())?;
        observer
            .install(&ctx, deadline)
            .catch(&ctx)
            .map_err(|e| e.to_string())?;
        let capture = checkpoint
            .as_ref()
            .map(|heap| heap.install(&ctx))
            .transpose()
            .catch(&ctx)
            .map_err(|e| format!("Heap restore failed: {e}"))?;
        for script in stages {
            if observer.interrupted(&console.borrow().output) {
                return Err(Failure::Cancelled);
            }
            let prefix = script.prefix;
            let result = evaluate(
                &ctx,
                script,
                &advance,
                deadline,
                &console,
                observer.as_ref(),
            )
            .catch(&ctx);
            // Check budgets between stages even when JS caught an exception.
            if observer.interrupted(&console.borrow().output) {
                return Err(Failure::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(Failure::Timeout);
            }
            if console.borrow().overflow {
                return Err(Failure::Script(format!(
                    "{prefix}Console output exceeded 256 KiB"
                )));
            }
            result.map_err(|error| format!("{prefix}{error}"))?;
            if rejected.get() > 0 {
                return Err(Failure::Script(format!(
                    "{prefix}Unhandled promise rejection"
                )));
            }
        }
        checkpoint
            .zip(capture)
            .map(|(heap, save)| {
                let data = save.call::<_, String>(()).catch(&ctx);
                if observer.interrupted(&console.borrow().output) {
                    return Err(Failure::Cancelled);
                }
                if Instant::now() >= deadline {
                    return Err(Failure::Timeout);
                }
                if console.borrow().overflow {
                    return Err(Failure::Script("Console output exceeded 256 KiB".into()));
                }
                let data = data.map_err(|e| format!("Heap snapshot failed: {e}"))?;
                if rejected.get() > 0 {
                    return Err(Failure::Script("Unhandled promise rejection".into()));
                }
                heap.seal(data).map_err(Failure::Script)
            })
            .transpose()
    })
}

fn install<'js>(
    ctx: &Ctx<'js>,
    start: Instant,
    console: Rc<RefCell<Console>>,
    bindings: Bindings,
    observer: Rc<dyn Observer>,
) -> rquickjs::Result<Function<'js>> {
    let write = Function::new(ctx.clone(), move |message: String, level: i32| {
        let mut sink = console.borrow_mut();
        let offset = sink.output.len();
        sink.write(message, level);
        if !sink.overflow {
            observer.console(&sink.output[offset..sink.output.len() - 1]);
        }
    })?;
    let now = Function::new(ctx.clone(), move || start.elapsed().as_millis() as f64)?;
    // Keep the native wrappers' Deno binding lexical, never global.
    let install: Function = ctx.eval(concat!(
        "(function (Deno) {",
        include_str!("shared/engine/console.js"),
        include_str!("shared/engine/timers.js"),
        "})"
    ))?;
    let bootstrap: Function = ctx.eval(include_str!("timers.js"))?;
    let advance: Function = bootstrap.call((write, now, install))?;
    ctx.eval::<(), _>(concat!(
        include_str!("shared/engine/web_compat/events.js"),
        include_str!("shared/engine/web_compat/structured_clone.js"),
        include_str!("shared/engine/web_compat/globals.js")
    ))?;

    web::install(ctx, bindings.policy.clone())?;
    Host::forwarding(&bindings.policy.settings)
        .into_iter()
        .try_for_each(|provider| provider.install(ctx, &bindings.host))?;
    bindings.host.install(ctx)?;
    #[cfg(feature = "command")]
    crate::files::install(ctx, bindings.policy.clone())?;
    artifacts::install(ctx, bindings.policy, bindings.outputs)?;
    Ok(advance)
}

fn evaluate(
    ctx: &Ctx<'_>,
    script: Script,
    advance: &Function<'_>,
    deadline: Instant,
    console: &RefCell<Console>,
    observer: &dyn Observer,
) -> rquickjs::Result<()> {
    let module = Module::evaluate(ctx.clone(), script.module, script.code)?;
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
        if remaining.is_zero()
            || console.borrow().overflow
            || observer.interrupted(&console.borrow().output)
        {
            return Ok(()); // execute reports the limit even when the guest caught an error.
        }
        if delay > 0 {
            observer.sleep(Duration::from_millis(delay as u64).min(remaining));
        }
    }
}
