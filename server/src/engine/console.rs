use std::cell::RefCell;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
    mpsc::RecvTimeoutError,
};
use std::time::{Duration, Instant};

use deno_core::{JsRuntime, OpState, op2, v8};
use tokio::sync::mpsc;

use super::execution::ExecutionRegistry;


pub const BLOB_PAGE_SIZE: usize = 256 * 1024;
pub const MAX_CONSOLE_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
pub const CONSOLE_TRUNCATION_MARKER: &[u8] = b"\n[console output truncated at 16 MiB]\n";
const INLINE_PAGE_SIZE: usize = 4096;
const HOST_CONSOLE_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const HOST_CONSOLE_ACK_DEADLINE_ERROR: &str = "console owner acknowledgement deadline exceeded";

#[derive(Clone, Default)]
pub struct ProcessExitState {
    exit_code: Arc<AtomicI32>,
    exit_requested: Arc<AtomicBool>,
}

impl ProcessExitState {
    pub fn exit_code(&self) -> i32 {
        self.exit_code.load(Ordering::SeqCst)
    }

    pub fn exit_requested(&self) -> bool {
        self.exit_requested.load(Ordering::SeqCst)
    }

    fn set_exit_code(&self, code: i32) {
        self.exit_code.store(code, Ordering::SeqCst);
    }

    fn request_exit(&self, code: i32) {
        self.set_exit_code(code);
        self.exit_requested.store(true, Ordering::SeqCst);
    }
}

pub struct ConsoleLogState {
    tree: Option<mcp_metadata_store::RuntimeTree>,
    host_writer: Option<HostConsoleWriter>,
    page_size: usize,
    error: RefCell<Option<String>>,
    accepted_bytes: AtomicU64,
    truncated: AtomicBool,
    seq: AtomicU64,
    buffer: RefCell<Vec<u8>>,
    stderr_tree: Option<mcp_metadata_store::RuntimeTree>,
    stderr_seq: AtomicU64,
    stderr_buffer: RefCell<Vec<u8>>,
}

unsafe impl Send for ConsoleLogState {}
unsafe impl Sync for ConsoleLogState {}

impl ConsoleLogState {
    pub fn new(tree: impl Into<mcp_metadata_store::RuntimeTree>) -> Self {
        let tree = tree.into();
        let page_size = if tree.has_objects() {
            BLOB_PAGE_SIZE
        } else {
            INLINE_PAGE_SIZE
        };
        Self {
            tree: Some(tree),
            host_writer: None,
            page_size,
            error: RefCell::new(None),
            accepted_bytes: AtomicU64::new(0),
            truncated: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            buffer: RefCell::new(Vec::with_capacity(page_size)),
            stderr_tree: None,
            stderr_seq: AtomicU64::new(0),
            stderr_buffer: RefCell::new(Vec::with_capacity(page_size)),
        }
    }

    pub fn new_with_stderr(
        tree: impl Into<mcp_metadata_store::RuntimeTree>,
        stderr_tree: impl Into<mcp_metadata_store::RuntimeTree>,
    ) -> Self {
        let mut state = Self::new(tree);
        state.stderr_tree = Some(stderr_tree.into());
        state
    }

    pub fn new_with_host(writer: HostConsoleWriter) -> Self {
        Self {
            tree: None,
            host_writer: Some(writer),
            page_size: INLINE_PAGE_SIZE,
            error: RefCell::new(None),
            accepted_bytes: AtomicU64::new(0),
            truncated: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            buffer: RefCell::new(Vec::with_capacity(INLINE_PAGE_SIZE)),
            stderr_tree: None,
            stderr_seq: AtomicU64::new(0),
            stderr_buffer: RefCell::new(Vec::new()),
        }
    }

    fn append_buffer(
        &self,
        tree: Option<&mcp_metadata_store::RuntimeTree>,
        seq: &AtomicU64,
        buffer: &RefCell<Vec<u8>>,
        data: &[u8],
        error: &RefCell<Option<String>>,
    ) -> bool {
        let mut buffer = buffer.borrow_mut();
        let mut remaining = data;
        while !remaining.is_empty() {
            let count = (self.page_size - buffer.len()).min(remaining.len());
            buffer.extend_from_slice(&remaining[..count]);
            remaining = &remaining[count..];
            if buffer.len() == self.page_size {
                let page = std::mem::replace(&mut *buffer, Vec::with_capacity(self.page_size));
                let index = seq.fetch_add(1, Ordering::Relaxed);
                let res = match (&self.host_writer, tree) {
                    (Some(w), _) => w.write_page(index, page),
                    (None, Some(tree)) => tree
                        .insert(index.to_be_bytes(), page)
                        .map_err(|e| e.to_string()),
                    (None, None) => Err("no console sink for this execution".to_string()),
                };
                if let Err(e) = res {
                    if e.contains(
                        mcp_metadata_store::runtime_tree::RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR,
                    ) {
                        self.truncated.store(true, Ordering::Relaxed);
                    } else {
                        *error.borrow_mut() = Some(e);
                    }
                    return false;
                }
            }
        }
        true
    }

    fn write_buffer(
        &self,
        tree: Option<&mcp_metadata_store::RuntimeTree>,
        seq: &AtomicU64,
        buffer: &RefCell<Vec<u8>>,
        data: &[u8],
        error: &RefCell<Option<String>>,
    ) {
        if error.borrow().is_some() || self.truncated.load(Ordering::Relaxed) {
            return;
        }
        let data_budget = MAX_CONSOLE_OUTPUT_BYTES - CONSOLE_TRUNCATION_MARKER.len();
        let accepted = self.accepted_bytes.load(Ordering::Relaxed) as usize;
        let count = data.len().min(data_budget.saturating_sub(accepted));
        if !self.append_buffer(tree, seq, buffer, &data[..count], error) {
            return;
        }
        self.accepted_bytes
            .fetch_add(count as u64, Ordering::Relaxed);
        if count < data.len() {
            if self.append_buffer(tree, seq, buffer, CONSOLE_TRUNCATION_MARKER, error) {
                self.accepted_bytes
                    .fetch_add(CONSOLE_TRUNCATION_MARKER.len() as u64, Ordering::Relaxed);
            }
            self.truncated.store(true, Ordering::Relaxed);
        }
    }

    pub fn write(&self, data: &[u8]) {
        self.write_buffer(self.tree.as_ref(), &self.seq, &self.buffer, data, &self.error);
    }

    pub fn write_stderr(&self, data: &[u8]) {
        if let Some(tree) = &self.stderr_tree {
            self.write_buffer(Some(tree), &self.stderr_seq, &self.stderr_buffer, data, &self.error);
        } else {
            self.write(data);
        }
    }

    pub(super) fn write_message(&self, msg: &str, level: i32) {
        if self.separates_stderr() {
            let formatted = format!("{}\n", msg);
            if matches!(level, 2 | 3) {
                self.write_stderr(formatted.as_bytes());
            } else {
                self.write(formatted.as_bytes());
            }
            return;
        }

        let formatted = match level {
            2 => format!("[WARN] {}\n", msg),
            3 => format!("[ERROR] {}\n", msg),
            1 => format!("[INFO] {}\n", msg),
            _ => format!("{}\n", msg),
        };
        self.write(formatted.as_bytes());
    }

    pub fn separates_stderr(&self) -> bool {
        self.stderr_tree.is_some()
    }

    fn flush_buffer(
        &self,
        tree: Option<&mcp_metadata_store::RuntimeTree>,
        seq: &AtomicU64,
        buffer: &RefCell<Vec<u8>>,
        error: &RefCell<Option<String>>,
    ) {
        if error.borrow().is_some() {
            return;
        }
        let mut buffer = buffer.borrow_mut();
        if !buffer.is_empty() {
            let page: Vec<u8> = buffer.drain(..).collect();
            let seq = seq.fetch_add(1, Ordering::Relaxed);
            let res = match (&self.host_writer, tree) {
                (Some(w), _) => w.write_page(seq, page),
                (None, Some(tree)) => tree
                    .insert(seq.to_be_bytes(), page)
                    .map_err(|e| e.to_string()),
                (None, None) => Err("no console sink for this execution".to_string()),
            };
            if let Err(e) = res {
                if e.contains(
                    mcp_metadata_store::runtime_tree::RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR,
                ) {
                    self.truncated.store(true, Ordering::Relaxed);
                } else {
                    *error.borrow_mut() = Some(e);
                }
            }
        }
    }

    pub fn flush(&self) -> Result<(), String> {
        self.flush_buffer(self.tree.as_ref(), &self.seq, &self.buffer, &self.error);
        if let Some(tree) = &self.stderr_tree {
            self.flush_buffer(
                Some(tree),
                &self.stderr_seq,
                &self.stderr_buffer,
                &self.error,
            );
        }
        match self.error.borrow().as_ref() {
            Some(e) => Err(format!("console persistence failed: {e}")),
            None => Ok(()),
        }
    }
}

#[derive(Clone)]
pub struct HostConsoleWriter {
    tx: mpsc::UnboundedSender<ConsolePage>,
    alive: Arc<AtomicBool>,
    execution_id: String,
}

struct ConsolePage {
    execution_id: String,
    seq: u64,
    bytes: Vec<u8>,
    deadline: Instant,
    reply: std::sync::mpsc::SyncSender<Result<(), String>>,
}

pub struct HostConsoleBridge {
    tx: mpsc::UnboundedSender<ConsolePage>,
    alive: Arc<AtomicBool>,
}

impl HostConsoleBridge {
    pub fn new(
        registry: Arc<ExecutionRegistry>,
    ) -> (Arc<Self>, impl std::future::Future<Output = ()>) {
        let (tx, mut rx) = mpsc::unbounded_channel::<ConsolePage>();
        let alive = Arc::new(AtomicBool::new(true));
        let service = Arc::new(Self {
            tx,
            alive: alive.clone(),
        });
        let pump = async move {
            while let Some(page) = rx.recv().await {
                let result = if !alive.load(Ordering::SeqCst) {
                    Err("console owner generation revoked".to_string())
                } else if Instant::now() >= page.deadline {
                    Err(HOST_CONSOLE_ACK_DEADLINE_ERROR.to_string())
                } else {
                    registry.write_console_page(&page.execution_id, page.seq, &page.bytes)
                };
                let _ = page.reply.send(result);
            }
        };
        (service, pump)
    }

    pub fn for_execution(&self, execution_id: String) -> HostConsoleWriter {
        HostConsoleWriter {
            tx: self.tx.clone(),
            alive: self.alive.clone(),
            execution_id,
        }
    }

    pub fn revoke(&self) {
        self.alive.store(false, Ordering::SeqCst);
    }
}

impl HostConsoleWriter {
    pub fn write_page(&self, seq: u64, bytes: Vec<u8>) -> Result<(), String> {
        if !self.alive.load(Ordering::SeqCst) {
            return Err("console owner generation revoked".to_string());
        }
        let deadline = Instant::now() + HOST_CONSOLE_ACK_TIMEOUT;
        let (reply, response) = std::sync::mpsc::sync_channel(1);
        self.tx
            .send(ConsolePage {
                execution_id: self.execution_id.clone(),
                seq,
                bytes,
                deadline,
                reply,
            })
            .map_err(|_| "console owner stopped".to_string())?;
        match response.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(HOST_CONSOLE_ACK_DEADLINE_ERROR.to_string()),
            Err(RecvTimeoutError::Disconnected) => Err("console owner stopped".to_string()),
        }
    }
}


#[op2(fast)]
fn op_console_write(state: &mut OpState, #[string] msg: &str, #[smi] level: i32) {
    state.borrow::<ConsoleLogState>().write_message(msg, level);
}

#[op2]
#[string]
fn op_process_exec_path() -> String {
    std::env::current_exe()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/usr/bin/node".to_owned())
}

#[op2(fast)]
fn op_process_set_exit_code(state: &mut OpState, #[smi] code: i32) {
    if let Some(exit_state) = state.try_borrow::<ProcessExitState>() {
        exit_state.set_exit_code(code);
    }
}

#[op2(fast)]
fn op_process_exit(scope: &mut v8::PinScope<'_, '_>, state: &mut OpState, #[smi] code: i32) {
    if let Some(exit_state) = state.try_borrow::<ProcessExitState>() {
        exit_state.request_exit(code);
        scope.terminate_execution();
    }
}


deno_core::extension!(
    console_ext,
    ops = [
        op_console_write,
        op_process_exec_path,
        op_process_set_exit_code,
        op_process_exit
    ],
);

pub fn create_extension() -> deno_core::Extension {
    console_ext::init()
}


pub fn neutralize_dangerous_ops(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<sandbox-setup>", SANDBOX_SETUP_JS.to_string())
        .map_err(|e| format!("Failed to neutralize dangerous ops: {}", e))?;
    Ok(())
}

const SANDBOX_SETUP_JS: &str = r#"
(function() {
    Deno.core.ops.op_panic = function(msg) {
        throw new Error("panic: " + msg);
    };

    var safePrint = function(msg, isErr) {
        if (typeof Deno.core.ops.op_console_write === 'function') {
            Deno.core.ops.op_console_write(isErr ? "[WARN] " + msg : msg, isErr ? 2 : 0);
        }
    };
    Deno.core.ops.op_print = safePrint;

    var origCore = Deno.core;
    var newCore = Object.create(null);

    var names = Object.getOwnPropertyNames(origCore);
    for (var i = 0; i < names.length; i++) {
        if (names[i] === 'print') continue;
        try {
            var desc = Object.getOwnPropertyDescriptor(origCore, names[i]);
            if (desc) {
                Object.defineProperty(newCore, names[i], desc);
            }
        } catch (e) {
            try { newCore[names[i]] = origCore[names[i]]; } catch (_) {}
        }
    }
    var syms = Object.getOwnPropertySymbols(origCore);
    for (var i = 0; i < syms.length; i++) {
        try {
            var desc = Object.getOwnPropertyDescriptor(origCore, syms[i]);
            if (desc) {
                Object.defineProperty(newCore, syms[i], desc);
            }
        } catch (e) {
            try { newCore[syms[i]] = origCore[syms[i]]; } catch (_) {}
        }
    }

    Object.defineProperty(newCore, 'print', {
        value: safePrint,
        writable: false,
        configurable: false,
        enumerable: true,
    });

    Object.defineProperty(globalThis.Deno, 'core', {
        value: newCore,
        writable: false,
        configurable: false,
        enumerable: true,
    });

    try {
        var origBootstrap = globalThis.__bootstrap;
        if (origBootstrap && typeof origBootstrap === 'object') {
            var newBootstrap = Object.create(null);
            var bNames = Object.getOwnPropertyNames(origBootstrap);
            for (var i = 0; i < bNames.length; i++) {
                var n = bNames[i];
                if (n === 'core') continue;
                try {
                    var d = Object.getOwnPropertyDescriptor(origBootstrap, n);
                    if (d) Object.defineProperty(newBootstrap, n, d);
                } catch (e) {
                    try { newBootstrap[n] = origBootstrap[n]; } catch (_) {}
                }
            }
            var origBCore = origBootstrap.core;
            if (origBCore && typeof origBCore === 'object') {
                var newBCore = Object.create(null);
                var cNames = Object.getOwnPropertyNames(origBCore);
                for (var i = 0; i < cNames.length; i++) {
                    if (cNames[i] === 'print') continue;
                    try {
                        var d2 = Object.getOwnPropertyDescriptor(origBCore, cNames[i]);
                        if (d2) Object.defineProperty(newBCore, cNames[i], d2);
                    } catch (e) {
                        try { newBCore[cNames[i]] = origBCore[cNames[i]]; } catch (_) {}
                    }
                }
                Object.defineProperty(newBCore, 'print', {
                    value: safePrint, writable: false, configurable: false, enumerable: true,
                });
                Object.defineProperty(newBootstrap, 'core', {
                    value: newBCore, writable: false, configurable: false, enumerable: true,
                });
            }
            Object.defineProperty(globalThis, '__bootstrap', {
                value: newBootstrap, writable: false, configurable: true, enumerable: true,
            });
        }
    } catch (e) {
        try { delete globalThis.__bootstrap; } catch (_) {}
    }
})();
"#;


pub fn inject_console(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<console-setup>", CONSOLE_JS_WRAPPER.to_string())
        .map_err(|e| format!("Failed to install console wrapper: {}", e))?;
    Ok(())
}

pub fn inject_console_snapshot(
    runtime: &mut deno_core::JsRuntimeForSnapshot,
) -> Result<(), String> {
    runtime
        .execute_script("<console-setup>", CONSOLE_JS_WRAPPER.to_string())
        .map_err(|e| format!("Failed to install console wrapper: {}", e))?;
    Ok(())
}

const CONSOLE_JS_WRAPPER: &str = r#"
(function() {
    var MAX_ITEMS = 100;
    var MAX_PROPS = 50;
    var MAX_DEPTH = 4;
    var MAX_STRING = 10000;

    function inspect(value, depth, seen) {
        switch (typeof value) {
            case 'undefined': return 'undefined';
            case 'boolean': return String(value);
            case 'number':
                return Object.is(value, -0) ? '-0' : String(value);
            case 'bigint': return String(value) + 'n';
            case 'symbol': return value.toString();
            case 'function': {
                var name = value.name ? ': ' + value.name : ' (anonymous)';
                return '[Function' + name + ']';
            }
            case 'string':
                if (depth === 0) return value;
                return "'" + (value.length > MAX_STRING
                    ? value.slice(0, MAX_STRING) + '...' : value) + "'";
        }
        if (value === null) return 'null';
        if (seen.indexOf(value) !== -1) return '[Circular]';
        if (depth > MAX_DEPTH) return '[Object]';
        seen = seen.concat([value]);
        var next = depth + 1;
        try {
            if (Array.isArray(value)) {
                var out = [];
                var n = Math.min(value.length, MAX_ITEMS);
                for (var i = 0; i < n; i++) {
                    out.push(i in value ? inspect(value[i], next, seen) : '<empty>');
                }
                if (value.length > n) out.push('... ' + (value.length - n) + ' more items');
                return '[ ' + out.join(', ') + ' ]';
            }
            if (ArrayBuffer.isView(value) && !(value instanceof DataView)) {
                var tag = value.constructor && value.constructor.name || 'TypedArray';
                var parts = [];
                var m = Math.min(value.length, MAX_ITEMS);
                for (var j = 0; j < m; j++) parts.push(String(value[j]));
                if (value.length > m) parts.push('... ' + (value.length - m) + ' more items');
                return tag + '(' + value.length + ') [ ' + parts.join(', ') + ' ]';
            }
            if (value instanceof Date) return value.toISOString();
            if (value instanceof RegExp) return value.toString();
            if (value instanceof Error) {
                return value.stack || (value.name + ': ' + value.message);
            }
            if (typeof Map === 'function' && value instanceof Map) {
                var me = [];
                var mi = 0;
                for (var entry of value) {
                    if (mi++ >= MAX_ITEMS) { me.push('...'); break; }
                    me.push(inspect(entry[0], next, seen) + ' => ' + inspect(entry[1], next, seen));
                }
                return 'Map(' + value.size + ') { ' + me.join(', ') + ' }';
            }
            if (typeof Set === 'function' && value instanceof Set) {
                var se = [];
                var si = 0;
                for (var sv of value) {
                    if (si++ >= MAX_ITEMS) { se.push('...'); break; }
                    se.push(inspect(sv, next, seen));
                }
                return 'Set(' + value.size + ') { ' + se.join(', ') + ' }';
            }
            if (value instanceof ArrayBuffer) {
                return 'ArrayBuffer { byteLength: ' + value.byteLength + ' }';
            }
            if (typeof Promise === 'function' && value instanceof Promise) {
                return 'Promise { }';
            }
            var keys = Object.keys(value);
            var props = [];
            var kn = Math.min(keys.length, MAX_PROPS);
            for (var k = 0; k < kn; k++) {
                var kv;
                try { kv = inspect(value[keys[k]], next, seen); }
                catch (e) { kv = '[Getter threw]'; }
                props.push(keys[k] + ': ' + kv);
            }
            if (keys.length > kn) props.push('... ' + (keys.length - kn) + ' more');
            var ctor = value.constructor && value.constructor.name;
            var prefix = ctor && ctor !== 'Object' ? ctor + ' ' : '';
            return prefix + '{ ' + props.join(', ') + ' }';
        } catch (e) {
            try { return String(value); } catch (_) { return '[Unrepresentable]'; }
        }
    }

    function formatArgs(args) {
        var out = [];
        var start = 0;
        if (args.length > 0 && typeof args[0] === 'string' && /%[sdifoOc%]/.test(args[0])) {
            var fmt = args[0];
            var argIndex = 1;
            var result = '';
            for (var i = 0; i < fmt.length; i++) {
                if (fmt[i] === '%' && i + 1 < fmt.length) {
                    var c = fmt[i + 1];
                    if (c === '%') { result += '%'; i++; continue; }
                    if ('sdifoO'.indexOf(c) !== -1 && argIndex < args.length) {
                        var a = args[argIndex++];
                        if (c === 's') result += typeof a === 'string' ? a : inspect(a, 0, []);
                        else if (c === 'd' || c === 'i') {
                            result += typeof a === 'symbol' ? 'NaN' : String(parseInt(a, 10));
                        } else if (c === 'f') {
                            result += typeof a === 'symbol' ? 'NaN' : String(parseFloat(a));
                        } else result += inspect(a, 1, []);
                        i++;
                        continue;
                    }
                    if (c === 'c') { argIndex < args.length && argIndex++; i++; continue; }
                }
                result += fmt[i];
            }
            out.push(result);
            start = argIndex;
        }
        for (var j = start; j < args.length; j++) {
            out.push(inspect(args[j], 0, []));
        }
        return out.join(' ');
    }

    function write(level, args) {
        Deno.core.ops.op_console_write(formatArgs(Array.from(args)), level);
    }

    var counts = new Map();
    var timers = new Map();
    var groupDepth = 0;

    var methods = {
        log: function log() { write(0, arguments); },
        info: function info() { write(1, arguments); },
        warn: function warn() { write(2, arguments); },
        error: function error() { write(3, arguments); },
        debug: function debug() { write(0, arguments); },
        trace: function trace() { write(0, arguments); },
        dir: function dir() { write(0, arguments); },
        dirxml: function dirxml() { write(0, arguments); },
        table: function table() { write(0, arguments); },
        clear: function clear() {},
        group: function group() { if (arguments.length) write(0, arguments); groupDepth++; },
        groupCollapsed: function groupCollapsed() { if (arguments.length) write(0, arguments); groupDepth++; },
        groupEnd: function groupEnd() { if (groupDepth > 0) groupDepth--; },
        count: function count(label) {
            label = arguments.length === 0 ? 'default' : String(label);
            var n = (counts.get(label) || 0) + 1;
            counts.set(label, n);
            write(0, [label + ': ' + n]);
        },
        countReset: function countReset(label) {
            label = arguments.length === 0 ? 'default' : String(label);
            if (counts.has(label)) counts.set(label, 0);
            else write(2, ["Count for '" + label + "' does not exist"]);
        },
        assert: function assert(condition) {
            if (condition) return;
            var rest = Array.prototype.slice.call(arguments, 1);
            if (rest.length > 0 && typeof rest[0] === 'string') {
                rest[0] = 'Assertion failed: ' + rest[0];
            } else {
                rest.unshift('Assertion failed');
            }
            write(3, rest);
        },
        time: function time(label) {
            label = arguments.length === 0 ? 'default' : String(label);
            if (timers.has(label)) {
                write(2, ["Timer '" + label + "' already exists"]);
                return;
            }
            timers.set(label, Date.now());
        },
        timeLog: function timeLog(label) {
            label = arguments.length === 0 ? 'default' : String(label);
            if (!timers.has(label)) {
                write(2, ["Timer '" + label + "' does not exist"]);
                return;
            }
            var rest = Array.prototype.slice.call(arguments, 1);
            write(0, [label + ': ' + (Date.now() - timers.get(label)) + 'ms']
                .concat(rest.map(function (a) { return inspect(a, 0, []); })));
        },
        timeEnd: function timeEnd(label) {
            label = arguments.length === 0 ? 'default' : String(label);
            if (!timers.has(label)) {
                write(2, ["Timer '" + label + "' does not exist"]);
                return;
            }
            write(0, [label + ': ' + (Date.now() - timers.get(label)) + 'ms']);
            timers.delete(label);
        },
    };

    var consoleProto = Object.create(Object.prototype);
    var consoleObj = Object.create(consoleProto);
    for (var name in methods) {
        Object.defineProperty(consoleObj, name, {
            value: methods[name],
            writable: true,
            enumerable: true,
            configurable: true,
        });
    }
    Object.defineProperty(consoleObj, Symbol.toStringTag, {
        value: 'console',
        writable: false,
        enumerable: false,
        configurable: true,
    });
    globalThis.console = consoleObj;
})();
"#;


pub fn harden_runtime(runtime: &mut JsRuntime, config: HardeningConfig) -> Result<(), String> {
    if config.is_noop() {
        return Ok(());
    }
    let mut js = String::from("(function() {\n");
    if config.neutralize_proxy_details {
        js.push_str("  Deno.core.ops.op_get_proxy_details = function() { return undefined; };\n");
    }
    if config.neutralize_introspection {
        js.push_str("  Deno.core.ops.op_memory_usage = function() { return {}; };\n");
        js.push_str("  Deno.core.ops.op_is_terminal = function() { return false; };\n");
    }
    if config.freeze_ops {
        js.push_str("  Object.freeze(Deno.core.ops);\n");
    }
    if config.remove_bootstrap {
        js.push_str("  delete globalThis.__bootstrap;\n");
    }
    if config.remove_shared_memory {
        js.push_str("  delete globalThis.SharedArrayBuffer;\n");
        js.push_str("  delete globalThis.Atomics;\n");
    }
    js.push_str("})();");
    runtime
        .execute_script("<sandbox-hardening>", js)
        .map_err(|e| format!("Failed to harden sandbox: {}", e))?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HardeningConfig {
    pub freeze_ops: bool,
    pub neutralize_proxy_details: bool,
    pub neutralize_introspection: bool,
    pub remove_bootstrap: bool,
    pub remove_shared_memory: bool,
}

impl HardeningConfig {
    pub fn all() -> Self {
        Self {
            freeze_ops: true,
            neutralize_proxy_details: true,
            neutralize_introspection: true,
            remove_bootstrap: true,
            remove_shared_memory: true,
        }
    }

    pub fn is_noop(&self) -> bool {
        *self == Self::default()
    }
}


pub fn inject_base64(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<base64-setup>", BASE64_JS.to_string())
        .map_err(|e| format!("Failed to install atob/btoa: {}", e))?;
    Ok(())
}

pub fn inject_base64_snapshot(runtime: &mut deno_core::JsRuntimeForSnapshot) -> Result<(), String> {
    runtime
        .execute_script("<base64-setup>", BASE64_JS.to_string())
        .map_err(|e| format!("Failed to install atob/btoa: {}", e))?;
    Ok(())
}

const BASE64_JS: &str = r#"
(function() {
    var chars = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';

    function InvalidCharacterError(message) {
        if (typeof globalThis.DOMException === 'function') {
            return new globalThis.DOMException(message, 'InvalidCharacterError');
        }
        this.name = 'InvalidCharacterError';
        this.message = message;
    }
    InvalidCharacterError.prototype = Object.create(Error.prototype);
    InvalidCharacterError.prototype.constructor = InvalidCharacterError;

    globalThis.btoa = function btoa(input) {
        var str = String(input);
        for (var i = 0; i < str.length; i++) {
            if (str.charCodeAt(i) > 255) {
                throw new InvalidCharacterError(
                    "The string to be encoded contains characters outside of the Latin1 range."
                );
            }
        }
        var out = '';
        for (var i = 0; i < str.length; i += 3) {
            var a = str.charCodeAt(i);
            var b = i + 1 < str.length ? str.charCodeAt(i + 1) : 0;
            var c = i + 2 < str.length ? str.charCodeAt(i + 2) : 0;
            out += chars[a >> 2];
            out += chars[((a & 3) << 4) | (b >> 4)];
            out += i + 1 < str.length ? chars[((b & 15) << 2) | (c >> 6)] : '=';
            out += i + 2 < str.length ? chars[c & 63] : '=';
        }
        return out;
    };

    globalThis.atob = function atob(input) {
        var str = String(input).replace(/[\t\n\f\r ]/g, '');
        if (str.length % 4 === 0) {
            str = str.replace(/={1,2}$/, '');
        }
        if (str.length % 4 === 1) {
            throw new InvalidCharacterError(
                "The string to be decoded is not correctly encoded."
            );
        }
        var out = '';
        var buf = 0, bits = 0;
        for (var i = 0; i < str.length; i++) {
            var idx = chars.indexOf(str[i]);
            if (idx === -1) {
                throw new InvalidCharacterError(
                    "The string to be decoded contains invalid characters."
                );
            }
            buf = (buf << 6) | idx;
            bits += 6;
            if (bits >= 8) {
                bits -= 8;
                out += String.fromCharCode((buf >> bits) & 0xff);
            }
        }
        return out;
    };
})();
"#;


pub fn inject_web_apis(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<web-apis-setup>", WEB_APIS_JS.to_string())
        .map_err(|e| format!("Failed to install Blob/File/FormData: {}", e))?;
    Ok(())
}

pub fn inject_web_apis_snapshot(
    runtime: &mut deno_core::JsRuntimeForSnapshot,
) -> Result<(), String> {
    runtime
        .execute_script("<web-apis-setup>", WEB_APIS_JS.to_string())
        .map_err(|e| format!("Failed to install Blob/File/FormData: {}", e))?;
    Ok(())
}

const WEB_APIS_JS: &str = r#"
(function() {

    const _latin1FromBytes = function(bytes) {
        let out = '';
        const CHUNK = 0x8000;
        for (let i = 0; i < bytes.length; i += CHUNK) {
            out += String.fromCharCode.apply(null, bytes.subarray(i, i + CHUNK));
        }
        return out;
    };
    const _bytesFromLatin1 = function(data) {
        const out = new Uint8Array(data.length);
        for (let i = 0; i < data.length; i++) out[i] = data.charCodeAt(i) & 0xff;
        return out;
    };
    const _latin1FromPart = function(part) {
        if (part instanceof ArrayBuffer) return _latin1FromBytes(new Uint8Array(part));
        if (ArrayBuffer.isView(part)) {
            return _latin1FromBytes(new Uint8Array(part.buffer, part.byteOffset, part.byteLength));
        }
        return _latin1FromBytes(new TextEncoder().encode(String(part)));
    };
    const _blobFromLatin1 = function(data, type) {
        const b = new Blob([], { type: type });
        b._data = data;
        b.size = data.length;
        return b;
    };

    globalThis.Blob = function Blob(parts, options) {
        const opt = options || {};
        this.type = opt.type || '';
        const chunks = [];
        for (const part of (parts || [])) {
            if (part instanceof Blob) {
                chunks.push(part._data);
            } else {
                chunks.push(_latin1FromPart(part));
            }
        }
        this._data = chunks.join('');
        this.size = this._data.length;
    };
    Blob.prototype.text = function() {
        return Promise.resolve(new TextDecoder().decode(_bytesFromLatin1(this._data)));
    };
    Blob.prototype.slice = function(start, end, contentType) {
        return _blobFromLatin1(this._data.slice(start, end), contentType || this.type);
    };
    Blob.prototype.arrayBuffer = function() {
        return Promise.resolve(_bytesFromLatin1(this._data).buffer);
    };
    Blob.prototype.bytes = function() {
        return Promise.resolve(_bytesFromLatin1(this._data));
    };

    globalThis.File = function File(parts, name, options) {
        Blob.call(this, parts, options);
        this.name = name;
        this.lastModified = (options && options.lastModified) || Date.now();
    };
    File.prototype = Object.create(Blob.prototype);
    File.prototype.constructor = File;

    globalThis.FormData = function FormData() {
        this._entries = [];
    };
    FormData.prototype.append = function(name, value, filename) {
        this._entries.push({ name: String(name), value: value, filename: filename });
    };
    FormData.prototype.set = function(name, value, filename) {
        const n = String(name);
        this._entries = this._entries.filter(function(e) { return e.name !== n; });
        this._entries.push({ name: n, value: value, filename: filename });
    };
    FormData.prototype.get = function(name) {
        const n = String(name);
        for (const e of this._entries) { if (e.name === n) return e.value; }
        return null;
    };
    FormData.prototype.getAll = function(name) {
        const n = String(name);
        return this._entries.filter(function(e) { return e.name === n; }).map(function(e) { return e.value; });
    };
    FormData.prototype.has = function(name) {
        const n = String(name);
        return this._entries.some(function(e) { return e.name === n; });
    };
    FormData.prototype.delete = function(name) {
        const n = String(name);
        this._entries = this._entries.filter(function(e) { return e.name !== n; });
    };
    FormData.prototype.entries = function() { return this._entries.map(function(e) { return [e.name, e.value]; }); };
    FormData.prototype.keys = function() { return this._entries.map(function(e) { return e.name; }); };
    FormData.prototype.values = function() { return this._entries.map(function(e) { return e.value; }); };
    FormData.prototype.forEach = function(cb) {
        for (const e of this._entries) { cb(e.value, e.name, this); }
    };
    FormData.prototype._serialize = function() {
        const boundary = '----FormData' + Math.random().toString(36).slice(2) + Date.now().toString(36);
        const parts = [];
        for (const entry of this._entries) {
            let disposition = 'form-data; name="' + entry.name + '"';
            let contentType = null;
            let body;
            if (entry.value instanceof File) {
                const fn = entry.filename || entry.value.name || 'blob';
                disposition += '; filename="' + fn + '"';
                contentType = entry.value.type || 'application/octet-stream';
                body = entry.value._data;
            } else if (entry.value instanceof Blob) {
                const fn = entry.filename || 'blob';
                disposition += '; filename="' + fn + '"';
                contentType = entry.value.type || 'application/octet-stream';
                body = entry.value._data;
            } else {
                body = _latin1FromPart(String(entry.value));
            }
            let head = '--' + boundary + '\r\nContent-Disposition: ' + disposition + '\r\n';
            if (contentType) head += 'Content-Type: ' + contentType + '\r\n';
            head += '\r\n';
            parts.push(_latin1FromPart(head) + body + '\r\n');
        }
        parts.push('--' + boundary + '--\r\n');
        return { boundary: boundary, body: parts.join('') };
    };
})();
"#;


pub fn flush_console(runtime: &mut JsRuntime) -> Result<(), String> {
    let state = runtime.op_state();
    let state = state.borrow();
    if let Some(console_state) = state.try_borrow::<ConsoleLogState>() {
        console_state.flush()?;
    }
    Ok(())
}

pub fn flush_console_snapshot(runtime: &mut deno_core::JsRuntimeForSnapshot) -> Result<(), String> {
    let state = runtime.op_state();
    let state = state.borrow();
    if let Some(console_state) = state.try_borrow::<ConsoleLogState>() {
        console_state.flush()?;
    }
    Ok(())
}
