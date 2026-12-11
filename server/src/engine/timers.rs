use deno_core::{JsRuntime, op2};
use deno_error::JsErrorBox;


#[op2]
async fn op_timer_sleep(#[number] delay_ms: u64) -> Result<(), JsErrorBox> {
    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    Ok(())
}


deno_core::extension!(timers_ext, ops = [op_timer_sleep],);

pub fn create_extension() -> deno_core::Extension {
    timers_ext::init()
}


pub fn inject_timers(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<timers-setup>", TIMERS_JS_WRAPPER.to_string())
        .map_err(|e| format!("Failed to install timers wrapper: {}", e))?;
    Ok(())
}

const TIMERS_JS_WRAPPER: &str = r#"
(function() {
    var _sleep = Deno.core.ops.op_timer_sleep;
    var _unrefOp = Deno.core.unrefOpPromise;
    var _refOp = Deno.core.refOpPromise;
    var _geval = eval;
    var _nextId = 1;
    var _active = new Map();
    var _nestingLevel = 0;

    function Timeout(id, timer) {
        this._id = id;
        this._timer = timer;
    }
    Timeout.prototype.unref = function unref() {
        this._timer.refed = false;
        if (this._timer.promise && _unrefOp) _unrefOp(this._timer.promise);
        return this;
    };
    Timeout.prototype.ref = function ref() {
        if (this._timer.cancelled) return this;
        this._timer.refed = true;
        if (this._timer.promise && _refOp) _refOp(this._timer.promise);
        return this;
    };
    Timeout.prototype.hasRef = function hasRef() { return this._timer.refed; };
    Timeout.prototype.refresh = function refresh() { return this; };
    Object.defineProperty(Timeout.prototype, '_destroyed', {
        get: function () { return this._timer.cancelled; },
        configurable: true, enumerable: false,
    });
    Timeout.prototype.valueOf = function valueOf() { return this._id; };
    Timeout.prototype.toString = function toString() { return String(this._id); };
    Timeout.prototype[Symbol.toPrimitive] = function (hint) {
        return hint === 'string' ? String(this._id) : this._id;
    };

    function scheduleTimer(handler, timeout, args, repeat, resourceType) {
        var handlerFn, code;
        if (typeof handler === 'function') {
            handlerFn = handler;
        } else {
            code = String(handler);
            args = [];
        }
        var ms = Number(timeout) | 0;
        if (ms < 0) ms = 0;

        var id = _nextId++;
        var timer = {
            cancelled: false, nesting: _nestingLevel + 1, refed: true,
            promise: null, resourceType: resourceType, resourceTracked: true,
        };
        _active.set(id, timer);

        function run(delay) {
            if (timer.nesting > 5 && delay < 4) delay = 4;
            var pending = _sleep(delay);
            timer.promise = pending;
            if (!timer.refed && _unrefOp) _unrefOp(pending);
            pending.then(function () {
                if (timer.cancelled) return;
                if (!repeat && timer.resourceType === 'Immediate') _active.delete(id);
                var prevNesting = _nestingLevel;
                _nestingLevel = timer.nesting;
                try {
                    if (handlerFn) {
                        handlerFn.apply(globalThis, args);
                    } else {
                        _geval(code);
                    }
                } finally {
                    _nestingLevel = prevNesting;
                }
                if (repeat && !timer.cancelled) {
                    timer.nesting++;
                    run(ms);
                } else {
                    _active.delete(id);
                }
            });
        }
        run(ms);
        return new Timeout(id, timer);
    }

    function clearTimer(id) {
        var timer = _active.get(id);
        if (timer) {
            timer.cancelled = true;
            if (timer.promise && _unrefOp) _unrefOp(timer.promise);
            _active.delete(id);
        }
    }

    globalThis.setTimeout = function setTimeout(handler, timeout) {
        if (arguments.length < 1) {
            throw new TypeError(
                "Failed to execute 'setTimeout': 1 argument required, but only 0 present.");
        }
        return scheduleTimer(handler, timeout, Array.prototype.slice.call(arguments, 2), false, 'Timeout');
    };

    globalThis.setInterval = function setInterval(handler, timeout) {
        if (arguments.length < 1) {
            throw new TypeError(
                "Failed to execute 'setInterval': 1 argument required, but only 0 present.");
        }
        return scheduleTimer(handler, timeout, Array.prototype.slice.call(arguments, 2), true, 'Timeout');
    };

    globalThis.clearTimeout = function clearTimeout(id) { clearTimer(Number(id) | 0); };
    globalThis.clearInterval = function clearInterval(id) { clearTimer(Number(id) | 0); };

    Object.defineProperty(globalThis, '__mcpV8GetActiveResourcesInfo', {
        value: function getActiveResourcesInfo() {
            var resources = [];
            _active.forEach(function (timer) {
                if (!timer.cancelled && timer.refed && timer.resourceTracked) {
                    resources.push(timer.resourceType);
                }
            });
            return resources;
        },
        writable: false, enumerable: false, configurable: false,
    });
    Object.defineProperty(globalThis, '__mcpV8SetTimerResourceTracked', {
        value: function setTimerResourceTracked(handle, tracked) {
            if (handle && handle._timer) handle._timer.resourceTracked = Boolean(tracked);
        },
        writable: false, enumerable: false, configurable: false,
    });

    globalThis.setImmediate = function setImmediate(handler) {
        return scheduleTimer(handler, 0, Array.prototype.slice.call(arguments, 1), false, 'Immediate');
    };
    globalThis.clearImmediate = function clearImmediate(id) { clearTimer(Number(id) | 0); };
    if (typeof globalThis.queueMicrotask !== 'function') {
        globalThis.queueMicrotask = function queueMicrotask(callback) {
            if (typeof callback !== 'function') {
                throw new TypeError('queueMicrotask: callback must be a function');
            }
            Promise.resolve().then(function () { callback(); });
        };
    }
})();
"#;
