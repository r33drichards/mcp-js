(function () {
    'use strict';
    if (typeof globalThis.structuredClone === 'function' &&
        typeof globalThis.MessageChannel === 'function') {
        return;
    }

    var TypedArray = Object.getPrototypeOf(Uint8Array);

    function makeLazyRef(name) {
        var cached;
        return function () {
            if (cached === undefined) {
                cached = typeof globalThis[name] === 'function' ? globalThis[name] : null;
            }
            return cached;
        };
    }
    var BlobRef = makeLazyRef('Blob');
    var FileRef = makeLazyRef('File');
    var DOMExceptionRef = makeLazyRef('DOMException');
    var ReadableStreamRef = makeLazyRef('ReadableStream');
    var WritableStreamRef = makeLazyRef('WritableStream');
    var TransformStreamRef = makeLazyRef('TransformStream');
    var SharedArrayBufferRef = function () {
        if (typeof SharedArrayBuffer === 'function') return SharedArrayBuffer;
        return null;
    };

    function cloneError(value) {
        var desc;
        try {
            desc = typeof value === 'symbol' ? 'Symbol' :
                typeof value === 'function' ? (value.name || 'function') :
                Object.prototype.toString.call(value);
        } catch (_) { desc = 'value'; }
        return new DOMException(desc + ' could not be cloned.', 'DataCloneError');
    }

    var ERROR_TYPES = {
        Error: Error, EvalError: EvalError, RangeError: RangeError,
        ReferenceError: ReferenceError, SyntaxError: SyntaxError,
        TypeError: TypeError, URIError: URIError,
    };
    if (typeof AggregateError === 'function') ERROR_TYPES.AggregateError = AggregateError;

    function cloneValue(value, memo, transferMap) {
        switch (typeof value) {
            case 'undefined': case 'boolean': case 'number':
            case 'string': case 'bigint':
                return value;
            case 'symbol': case 'function':
                throw cloneError(value);
        }
        if (value === null) return null;

        if (memo.has(value)) return memo.get(value);
        if (transferMap && transferMap.has(value)) {
            var transferred = transferMap.get(value);
            memo.set(value, transferred);
            return transferred;
        }

        var out;

        if (value instanceof Date) {
            out = new Date(value.getTime());
            memo.set(value, out);
            return out;
        }
        if (value instanceof RegExp) {
            out = new RegExp(value.source, value.flags);
            memo.set(value, out);
            return out;
        }
        if (value instanceof ArrayBuffer) {
            if (typeof value.detached === 'boolean' && value.detached) {
                throw cloneError(value);
            }
            if (value.resizable) {
                out = new ArrayBuffer(value.byteLength, { maxByteLength: value.maxByteLength });
                new Uint8Array(out).set(new Uint8Array(value));
            } else {
                out = value.slice(0);
            }
            memo.set(value, out);
            return out;
        }
        if (SharedArrayBufferRef() !== null && value instanceof SharedArrayBufferRef()) {
            throw cloneError(value);
        }
        if (value instanceof TypedArray || value instanceof DataView) {
            try {
                if (value instanceof DataView) {
                    void value.byteLength;
                } else {
                    value.subarray(0, 0);
                }
            } catch (_) {
                throw cloneError(value);
            }
            var buf = cloneValue(value.buffer, memo, transferMap);
            var tracking = value.buffer.resizable === true &&
                value.byteOffset + value.byteLength === value.buffer.byteLength;
            if (value instanceof DataView) {
                out = tracking
                    ? new DataView(buf, value.byteOffset)
                    : new DataView(buf, value.byteOffset, value.byteLength);
            } else {
                out = tracking
                    ? new value.constructor(buf, value.byteOffset)
                    : new value.constructor(buf, value.byteOffset, value.length);
            }
            memo.set(value, out);
            return out;
        }
        if (value instanceof Map) {
            out = new Map();
            memo.set(value, out);
            value.forEach(function (v, k) {
                out.set(cloneValue(k, memo, transferMap), cloneValue(v, memo, transferMap));
            });
            return out;
        }
        if (value instanceof Set) {
            out = new Set();
            memo.set(value, out);
            value.forEach(function (v) {
                out.add(cloneValue(v, memo, transferMap));
            });
            return out;
        }
        if (DOMExceptionRef() !== null && value instanceof DOMExceptionRef()) {
            out = new (DOMExceptionRef())(value.message, value.name);
            memo.set(value, out);
            return out;
        }
        if (value instanceof Error) {
            var Ctor = ERROR_TYPES[value.name] || Error;
            out = value.message === '' || value.message === undefined
                ? new Ctor() : new Ctor(value.message);
            memo.set(value, out);
            try {
                if ('stack' in value) out.stack = value.stack;
                if ('cause' in value) out.cause = cloneValue(value.cause, memo, transferMap);
                if (Ctor === ERROR_TYPES.AggregateError && Array.isArray(value.errors)) {
                    out.errors = cloneValue(value.errors, memo, transferMap);
                }
            } catch (_) {   }
            return out;
        }
        if (BlobRef() !== null && value instanceof BlobRef()) {
            var isFile = FileRef() !== null && value instanceof FileRef();
            out = isFile
                ? new (FileRef())([value], value.name, { type: value.type, lastModified: value.lastModified })
                : value.slice(0, value.size, value.type);
            memo.set(value, out);
            return out;
        }
        var tag = Object.prototype.toString.call(value);
        if (tag === '[object Boolean]') { out = Object(Boolean.prototype.valueOf.call(value)); memo.set(value, out); return out; }
        if (tag === '[object Number]') { out = Object(Number.prototype.valueOf.call(value)); memo.set(value, out); return out; }
        if (tag === '[object String]') { out = Object(String.prototype.valueOf.call(value)); memo.set(value, out); return out; }
        if (tag === '[object BigInt]') { out = Object(BigInt.prototype.valueOf.call(value)); memo.set(value, out); return out; }

        if (value instanceof Promise ||
            (typeof WeakMap === 'function' && value instanceof WeakMap) ||
            (typeof WeakSet === 'function' && value instanceof WeakSet) ||
            (typeof WeakRef === 'function' && value instanceof WeakRef) ||
            (typeof MessagePort === 'function' && value instanceof MessagePort)) {
            throw cloneError(value);
        }

        if (!Array.isArray(value)) {
            var proto = Object.getPrototypeOf(value);
            while (proto !== null && proto !== Object.prototype) {
                if (Object.prototype.hasOwnProperty.call(proto, Symbol.toStringTag)) {
                    throw cloneError(value);
                }
                proto = Object.getPrototypeOf(proto);
            }
        }

        if (Array.isArray(value)) {
            out = new Array(value.length);
            memo.set(value, out);
            var keys = Object.keys(value);
            for (var i = 0; i < keys.length; i++) {
                out[keys[i]] = cloneValue(value[keys[i]], memo, transferMap);
            }
            return out;
        }

        out = {};
        memo.set(value, out);
        var okeys = Object.keys(value);
        for (var j = 0; j < okeys.length; j++) {
            out[okeys[j]] = cloneValue(value[okeys[j]], memo, transferMap);
        }
        return out;
    }

    function prepareTransfer(transfer) {
        var transferMap = new Map();
        var entries = [];
        var transferredPorts = [];
        for (var i = 0; i < transfer.length; i++) {
            var t = transfer[i];
            if (transferMap.has(t)) {
                throw new DOMException(
                    'Transfer list contains duplicate entries.', 'DataCloneError');
            }
            if (t instanceof ArrayBuffer) {
                if (t.detached === true || typeof t.transfer !== 'function') {
                    throw cloneError(t);
                }
                var replacement = (function (src) {
                    var ab = src.resizable
                        ? new ArrayBuffer(src.byteLength, { maxByteLength: src.maxByteLength })
                        : new ArrayBuffer(src.byteLength);
                    new Uint8Array(ab).set(new Uint8Array(src));
                    return ab;
                })(t);
                transferMap.set(t, replacement);
                entries.push({ kind: 'buffer', original: t });
            } else if (typeof MessagePort === 'function' && t instanceof MessagePort) {
                var d = pdata(t);
                if (d.transferred) {
                    throw new DOMException(
                        'MessagePort is already transferred.', 'DataCloneError');
                }
                allowPort = true;
                var fresh;
                try {
                    fresh = new MessagePort();
                } finally {
                    allowPort = false;
                }
                transferMap.set(t, fresh);
                transferredPorts.push(fresh);
                entries.push({ kind: 'port', original: t, fresh: fresh });
            } else if (ReadableStreamRef() !== null && t instanceof ReadableStreamRef()) {
                if (t.locked) throw cloneError(t);
                transferMap.set(t, t.pipeThrough(new (TransformStreamRef())()));
            } else if (WritableStreamRef() !== null && t instanceof WritableStreamRef()) {
                if (t.locked) throw cloneError(t);
                var ts = new (TransformStreamRef())();
                ts.readable.pipeTo(t).catch(function () {   });
                transferMap.set(t, ts.writable);
            } else if (TransformStreamRef() !== null && t instanceof TransformStreamRef()) {
                if (t.readable.locked || t.writable.locked) throw cloneError(t);
                var inTs = new (TransformStreamRef())();
                var outReadable = t.readable.pipeThrough(new (TransformStreamRef())());
                inTs.readable.pipeTo(t.writable).catch(function () {   });
                transferMap.set(t, { readable: outReadable, writable: inTs.writable });
            } else {
                throw cloneError(t);
            }
        }
        return { map: transferMap, entries: entries, ports: transferredPorts };
    }

    function commitTransfer(prepared) {
        for (var i = 0; i < prepared.entries.length; i++) {
            var e = prepared.entries[i];
            if (e.kind === 'buffer') {
                e.original.transfer();
            } else {
                completePortTransfer(e.original, e.fresh);
            }
        }
    }

    function structuredCloneWithTransfer(value, transfer) {
        var prepared = prepareTransfer(transfer);
        var out = cloneValue(value, new Map(), prepared.map.size ? prepared.map : null);
        commitTransfer(prepared);
        return { value: out, transferredPorts: prepared.ports };
    }

    globalThis.structuredClone = function structuredClone(value, options) {
        if (arguments.length < 1) {
            throw new TypeError(
                "Failed to execute 'structuredClone': 1 argument required, but only 0 present.");
        }
        var transfer = [];
        if (options !== undefined && options !== null) {
            if (typeof options !== 'object' && typeof options !== 'function') {
                throw new TypeError(
                    "Failed to execute 'structuredClone': The provided value is not of type 'StructuredSerializeOptions'.");
            }
            if (options.transfer !== undefined) {
                transfer = Array.from(options.transfer);
            }
        }
        return structuredCloneWithTransfer(value, transfer).value;
    };

    var internal = globalThis.__webCompatInternal;
    var portData = new WeakMap();
    var allowPort = false;

    function pdata(port) {
        var d = portData.get(port);
        if (!d) throw new TypeError('Illegal invocation');
        return d;
    }

    function deliver(port, data, ports) {
        var ev = new MessageEvent('message', { data: data, ports: ports || [] });
        var ed = internal.initEventData.get(ev);
        if (ed) ed.isTrusted = true;
        internal.dispatchInternal(port, ev);
    }

    function flush(port) {
        var d = pdata(port);
        if (!d.enabled || d.closed) return;
        while (d.queue.length > 0) {
            var msg = d.queue.shift();
            deliver(port, msg.data, msg.ports);
        }
    }

    function completePortTransfer(port, fresh) {
        var d = pdata(port);
        var fd = portData.get(fresh);
        fd.entangled = d.entangled;
        fd.queue = d.queue;
        if (d.entangled) {
            var od = pdata(d.entangled);
            od.entangled = fresh;
        }
        d.entangled = null;
        d.queue = [];
        d.closed = true;
        d.transferred = true;
    }

    class MessagePort extends EventTarget {
        constructor() {
            if (!allowPort) throw new TypeError('Illegal constructor');
            super();
            portData.set(this, {
                entangled: null, queue: [], enabled: false, closed: false,
            });
        }
        postMessage(message, transferOrOptions) {
            var d = pdata(this);
            var transfer;
            if (Array.isArray(transferOrOptions)) {
                transfer = transferOrOptions;
            } else if (transferOrOptions && typeof transferOrOptions === 'object') {
                transfer = transferOrOptions.transfer;
            }
            var cloned = structuredCloneWithTransfer(
                message, transfer ? Array.from(transfer) : []);
            var data = cloned.value;
            var ports = cloned.transferredPorts;
            var target = d.entangled;
            if (!target || d.closed) return;
            var td = pdata(target);
            if (td.closed) return;
            setTimeout(function () {
                if (td.closed) return;
                if (td.enabled) {
                    deliver(target, data, ports);
                } else {
                    td.queue.push({ data: data, ports: ports });
                }
            }, 0);
        }
        start() {
            var d = pdata(this);
            if (d.enabled) return;
            d.enabled = true;
            var self_ = this;
            setTimeout(function () { flush(self_); }, 0);
        }
        close() {
            var d = pdata(this);
            d.closed = true;
            d.queue.length = 0;
        }
    }
    Object.defineProperty(MessagePort.prototype, Symbol.toStringTag, {
        value: 'MessagePort', configurable: true,
    });
    internal.defineEventHandler(MessagePort.prototype, 'onmessage');
    internal.defineEventHandler(MessagePort.prototype, 'onmessageerror');
    (function () {
        var desc = Object.getOwnPropertyDescriptor(MessagePort.prototype, 'onmessage');
        Object.defineProperty(MessagePort.prototype, 'onmessage', {
            enumerable: true,
            configurable: true,
            get: desc.get,
            set: function (v) {
                desc.set.call(this, v);
                this.start();
            },
        });
    })();
    globalThis.MessagePort = MessagePort;

    var channelData = new WeakMap();
    class MessageChannel {
        constructor() {
            allowPort = true;
            var p1, p2;
            try {
                p1 = new MessagePort();
                p2 = new MessagePort();
            } finally {
                allowPort = false;
            }
            pdata(p1).entangled = p2;
            pdata(p2).entangled = p1;
            channelData.set(this, [p1, p2]);
        }
        get port1() {
            var ports = channelData.get(this);
            if (!ports) throw new TypeError('Illegal invocation');
            return ports[0];
        }
        get port2() {
            var ports = channelData.get(this);
            if (!ports) throw new TypeError('Illegal invocation');
            return ports[1];
        }
    }
    Object.defineProperty(MessageChannel.prototype, Symbol.toStringTag, {
        value: 'MessageChannel', configurable: true,
    });
    globalThis.MessageChannel = MessageChannel;
})();
