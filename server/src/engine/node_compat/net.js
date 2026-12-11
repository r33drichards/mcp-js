import { EventEmitter } from 'node:events';
import { Duplex } from 'node:stream';
import { Buffer } from 'node:buffer';
import { existsSync } from 'node:fs';

const ops = globalThis.__mcpV8NetOps;

function netHandleRegistry() {
    if (!globalThis.__mcpV8NetHandleCount) {
        try {
            Object.defineProperty(globalThis, '__mcpV8NetHandleCount', {
                value: { refed: 0 },
                writable: false, enumerable: false, configurable: false,
            });
        } catch {
            return { refed: 0 };
        }
    }
    return globalThis.__mcpV8NetHandleCount;
}
const handleRegistry = netHandleRegistry();

const pipeRegistry = new Map();

function syncHandle(self, open) {
    self._handleOpen = open;
    const contribution =
        (self._handleOpen && !self._unrefed && !self._loopReleased
            && !self._explicitPaused) ? 1 : 0;
    handleRegistry.refed += contribution - (self._handleContrib || 0);
    self._handleContrib = contribution;
}

const V4_SEG = '(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])';
const V4_RE = new RegExp(`^${V4_SEG}\\.${V4_SEG}\\.${V4_SEG}\\.${V4_SEG}$`);

export function isIPv4(input) {
    return V4_RE.test(String(input));
}

export function isIPv6(value) {
    let input = String(value);
    if (input.length === 0) return false;
    const pct = input.indexOf('%');
    if (pct !== -1) {
        const zone = input.slice(pct + 1);
        if (zone.length === 0 || !/^[0-9a-zA-Z.:-]+$/.test(zone)) return false;
        input = input.slice(0, pct);
    }
    if (input.includes('.')) {
        const lastColon = input.lastIndexOf(':');
        if (lastColon === -1) return false;
        if (!isIPv4(input.slice(lastColon + 1))) return false;
        input = input.slice(0, lastColon + 1) + '0:0';
    }
    const parts = input.split('::');
    if (parts.length > 2) return false;
    const groups = (side) => (side === '' ? [] : side.split(':'));
    const head = groups(parts[0]);
    const tail = parts.length === 2 ? groups(parts[1]) : [];
    if (head.some((g) => !/^[0-9a-fA-F]{1,4}$/.test(g))) return false;
    if (tail.some((g) => !/^[0-9a-fA-F]{1,4}$/.test(g))) return false;
    const total = head.length + tail.length;
    if (parts.length === 2) return total < 8;
    return total === 8;
}

export function isIP(input) {
    if (isIPv4(input)) return 4;
    if (isIPv6(input)) return 6;
    return 0;
}

let defaultAutoSelectFamilyAttemptTimeout = 2500;

export function getDefaultAutoSelectFamilyAttemptTimeout() {
    return defaultAutoSelectFamilyAttemptTimeout;
}

export function setDefaultAutoSelectFamilyAttemptTimeout(value) {
    if (typeof value !== 'number') {
        const error = new TypeError(
            `The "value" argument must be of type number. Received type ${typeof value}`);
        error.code = 'ERR_INVALID_ARG_TYPE';
        throw error;
    }
    if (!Number.isInteger(value)) {
        const error = new RangeError(
            `The value of "value" is out of range. It must be an integer. Received ${value}`);
        error.code = 'ERR_OUT_OF_RANGE';
        throw error;
    }
    if (value < 1 || value > 0x7fffffff) {
        const error = new RangeError(
            `The value of "value" is out of range. It must be >= 1 && <= 2147483647. Received ${value}`);
        error.code = 'ERR_OUT_OF_RANGE';
        throw error;
    }
    defaultAutoSelectFamilyAttemptTimeout = Math.max(10, value);
}

function receivedRepr(value) {
    if (value === undefined) return 'undefined';
    if (value === null) return 'null';
    const type = typeof value;
    if (type === 'string') return `type string ('${value}')`;
    if (type === 'object') {
        const name = value.constructor && value.constructor.name;
        return `an instance of ${name || 'Object'}`;
    }
    return `type ${type} (${String(value)})`;
}

export function validatePort(port, name = 'options.port') {
    if (typeof port !== 'number' && typeof port !== 'string') {
        const err = new TypeError(
            `The "${name}" property must be of type number or string. Received ${receivedRepr(port)}`);
        err.code = 'ERR_INVALID_ARG_TYPE';
        throw err;
    }
    if ((typeof port === 'string' && port.trim().length === 0)
        || +port !== (+port >>> 0) || +port > 0xFFFF) {
        const err = new RangeError(
            `${name} should be >= 0 and < 65536. Received ${receivedRepr(port)}.`);
        err.code = 'ERR_SOCKET_BAD_PORT';
        throw err;
    }
    return +port;
}

function opError(message) {
    const match = /\((E[A-Z]+)\)/.exec(message);
    const err = new Error(message);
    if (match) err.code = match[1];
    else if (message.includes('ECONNREFUSED')) err.code = 'ECONNREFUSED';
    return err;
}

function validateConnectOptions(options) {
    for (const key of ['objectMode', 'readableObjectMode', 'writableObjectMode']) {
        if (key in options) {
            const err = new TypeError(
                `The property 'options.${key}' is not supported. Received ${String(options[key])}`);
            err.code = 'ERR_INVALID_ARG_VALUE';
            throw err;
        }
    }
    if (options.host !== undefined && typeof options.host !== 'string') {
        const err = new TypeError(
            `The "options.host" property must be of type string. Received ${receivedRepr(options.host)}`);
        err.code = 'ERR_INVALID_ARG_TYPE';
        throw err;
    }
    for (const key of ['path', 'socketPath']) {
        if (options[key] !== undefined && typeof options[key] !== 'string') {
            const err = new TypeError(
                `The "options.${key}" property must be of type string. Received ${receivedRepr(options[key])}`);
            err.code = 'ERR_INVALID_ARG_TYPE';
            throw err;
        }
    }
    if (typeof options.host === 'string' && options.host.includes('\u0000')) {
        const err = new TypeError(
            "The property 'options.host' must be a string without null bytes. " +
            `Received '${options.host}'`);
        err.code = 'ERR_INVALID_ARG_VALUE';
        throw err;
    }
    if (options.lookup !== undefined && typeof options.lookup !== 'function') {
        const err = new TypeError(
            `The "options.lookup" property must be of type function. Received ${receivedRepr(options.lookup)}`);
        err.code = 'ERR_INVALID_ARG_TYPE';
        throw err;
    }
    if (options.autoSelectFamily !== undefined
        && typeof options.autoSelectFamily !== 'boolean') {
        const err = new TypeError(
            `The "options.autoSelectFamily" property must be of type boolean. Received ${receivedRepr(options.autoSelectFamily)}`);
        err.code = 'ERR_INVALID_ARG_TYPE';
        throw err;
    }
    if (options.autoSelectFamilyAttemptTimeout !== undefined) {
        const value = options.autoSelectFamilyAttemptTimeout;
        if (typeof value !== 'number') {
            const err = new TypeError(
                `The "options.autoSelectFamilyAttemptTimeout" property must be of type number. Received ${receivedRepr(value)}`);
            err.code = 'ERR_INVALID_ARG_TYPE';
            throw err;
        }
        if (!Number.isInteger(value) || value < 1) {
            const err = new RangeError(
                `The value of "options.autoSelectFamilyAttemptTimeout" is out of range. Received ${value}`);
            err.code = 'ERR_OUT_OF_RANGE';
            throw err;
        }
    }
    if (options.localAddress !== undefined
        && (typeof options.localAddress !== 'string' || !isIP(options.localAddress))) {
        const err = new TypeError(
            `Invalid IP address: ${options.localAddress}`);
        err.code = 'ERR_INVALID_IP_ADDRESS';
        throw err;
    }
    if (options.localPort !== undefined && typeof options.localPort !== 'number') {
        const err = new TypeError(
            `The "options.localPort" property must be of type number. Received ${receivedRepr(options.localPort)}`);
        err.code = 'ERR_INVALID_ARG_TYPE';
        throw err;
    }
    if (options.hints !== undefined) {
        const err = new TypeError(
            `The argument 'hints' is invalid. Received ${String(options.hints)}`);
        if (typeof options.hints !== 'number'
            || (options.hints & ~7) !== 0) {
            err.code = 'ERR_INVALID_ARG_VALUE';
            throw err;
        }
    }
}

function normalizeConnectArgs(args) {
    let options = {};
    let cb;
    if (args.length === 0
        || (typeof args[0] === 'object' && args[0] !== null
            && args[0].port === undefined && args[0].path === undefined
            && args[0].socketPath === undefined)) {
        const err = new TypeError(
            'The "options" or "port" or "path" argument must be specified');
        err.code = 'ERR_MISSING_ARGS';
        throw err;
    }
    if (typeof args[0] === 'object' && args[0] !== null) {
        options = args[0];
        cb = args[1];
    } else if (typeof args[0] === 'string' && !/^\d+$/.test(args[0].trim())) {
        options = { path: args[0] };
        cb = args[1];
    } else {
        options = { port: args[0] };
        if (typeof args[1] === 'string') {
            options.host = args[1];
            cb = args[2];
        } else {
            cb = args[1];
        }
    }
    return [options, typeof cb === 'function' ? cb : undefined];
}

function callable(Cls) {
    return new Proxy(Cls, {
        apply: (target, _thisArg, args) => new target(...args),
    });
}

class SocketImpl extends Duplex {
    constructor(_options) {
        super({ highWaterMark: _options && _options.highWaterMark });
        if (_options && _options.fd !== undefined) {
            if (typeof _options.fd !== 'number') {
                const err = new TypeError(
                    `The "options.fd" property must be of type number. Received ${receivedRepr(_options.fd)}`);
                err.code = 'ERR_INVALID_ARG_TYPE';
                throw err;
            }
            if (_options.fd < 0) {
                const err = new RangeError(
                    `The value of "options.fd" is out of range. It must be >= 0. Received ${_options.fd}`);
                err.code = 'ERR_OUT_OF_RANGE';
                throw err;
            }
        }
        this.connecting = false;
        this.pending = true;
        this.destroyed = false;
        this.readable = true;
        this.writable = true;
        this.remoteAddress = undefined;
        this.remotePort = undefined;
        this.remoteFamily = undefined;
        this.localAddress = undefined;
        this.localPort = undefined;
        this.bytesRead = 0;
        this.bytesWritten = 0;
        this._rid = null;
        this._handle = (_options && _options.handle) || null;
        this.server = null;
        this._noDelay = false;
        this._onread = (_options && _options.onread) || null;
        if (this._onread && this._readableState) this._readableState.paused = true;
        this._endSent = false;
        this._eofReceived = false;
        this._loopReleased = false;
        this._connGen = 0;
        this._timeoutMs = 0;
        this._timeoutTimer = null;
        this._server = null;
        this.allowHalfOpen = Boolean(_options && _options.allowHalfOpen);
        if (_options && _options.readable !== undefined) {
            this.readable = Boolean(_options.readable);
        }
        if (_options && _options.writable !== undefined) {
            this.writable = Boolean(_options.writable);
        }
        this.on('close', () => this._teardown());
        this.on('finish', () => this._maybeDestroyAfterEof());
        if (_options && _options.signal) {
            const signal = _options.signal;
            const abort = () => {
                const err = new Error('The operation was aborted');
                err.name = 'AbortError';
                err.code = 'ABORT_ERR';
                this.destroy(err);
            };
            if (signal.aborted) Promise.resolve().then(abort);
            else {
                const onAbort = () => abort();
                signal.addEventListener('abort', onAbort, { once: true });
                this.once('close', () =>
                    signal.removeEventListener('abort', onAbort));
            }
        }
        if (!this.allowHalfOpen) {
            this.on('end', function onReadableStreamEnd() {});
        }
    }

    _maybeDestroyAfterEof() {
        if (!this._eofReceived || this._loopReleased) return;
        this._loopReleased = true;
        syncHandle(this, this._handleOpen);
    }

    _teardown() {
        this._clearTimeout();
        this.pending = true;
        syncHandle(this, false);
        const rid = this._rid;
        this._rid = null;
        this._handle = null;
        if (rid !== null && ops) ops.closeStream(rid);
        if (this._server) {
            const server = this._server;
            this._server = null;
            server._socketClosed(this);
        }
    }

    _createHandle() {
        const self = this;
        return {
            close() {
                if (self._rid !== null && ops) ops.closeStream(self._rid);
                self._loopReleased = true;
                syncHandle(self, self._handleOpen);
            },
        };
    }

    _adopt(info, server) {
        syncHandle(this, true);
        this._rid = info.rid;
        this._connGen = (this._connGen || 0) + 1;
        if (!this._handle) this._handle = this._createHandle();
        this.server = server || null;
        this.pending = false;
        this.connecting = false;
        this.readable = true;
        this.writable = true;
        this.remoteAddress = info.remoteAddress;
        this.remotePort = info.remotePort;
        this.remoteFamily = info.remoteFamily;
        this.localAddress = info.localAddress;
        this.localPort = info.localPort;
        this.localFamily = info.localFamily;
        this._server = server || null;
        if (this._timeoutMs > 0) this._touchTimeout();
        this._startReading();
    }

    _resetForReconnect() {
        if (this._rid !== null || this.connecting) return;
        const rs = this._readableState;
        const ws = this._writableState;
        const used = this._closeEmitted || this.destroyed
            || (rs && rs.ended) || (ws && ws.ended);
        if (!used) return;
        this.destroyed = false;
        this.errored = null;
        this._closeEmitted = false;
        this._endSent = false;
        this._eofReceived = false;
        this._loopReleased = false;
        this.readable = true;
        this.writable = true;
        this.bytesRead = 0;
        this.bytesWritten = 0;
        if (rs) {
            rs.queue = [];
            rs.ended = false;
            rs.endEmitted = false;
            rs.destroyed = false;
            rs.reading = false;
        }
        if (ws) {
            ws.queue = [];
            ws.ended = false;
            ws.finished = false;
            ws.destroyed = false;
            ws.writing = false;
            ws.pendingBytes = 0;
        }
    }

    connect(...args) {
        if (!ops) {
            Promise.resolve().then(() => {
                this.emit('error', new Error(
                    'net.Socket.connect is not supported in this runtime: use the ' +
                    'policy-gated fetch / WebSocket / node:http2 capabilities instead'));
            });
            return this;
        }
        const [options, cb] = normalizeConnectArgs(args);
        validateConnectOptions(options);
        this._resetForReconnect();
        if (options.onread && typeof options.onread === 'object') {
            this._onread = options.onread;
            if (this._readableState) this._readableState.paused = true;
        }
        const pipePath = options.path || options.socketPath;
        let port;
        if (pipePath !== undefined) {
            if (!pipeRegistry.has(String(pipePath))) {
                let exists = false;
                try {
                    exists = existsSync(String(pipePath));
                } catch {
                    exists = false;
                }
                const code = exists ? 'ECONNREFUSED' : 'ENOENT';
                const err = new Error(`connect ${code} ${pipePath}`);
                err.code = code;
                err.syscall = 'connect';
                err.address = String(pipePath);
                Promise.resolve().then(() => this.destroy(err));
                return this;
            }
            port = pipeRegistry.get(String(pipePath));
        } else {
            port = validatePort(options.port, 'options.port');
        }
        const host = options.host || options.hostname || '127.0.0.1';
        if (typeof options.lookup === 'function' && !isIPv4(host) && !isIPv6(host)) {
            this.connecting = true;
            options.lookup(host, { family: options.family || 4 }, (error, address, family) => {
                if (this.destroyed) return;
                if (error) {
                    this.connecting = false;
                    this.emit('lookup', error, undefined, undefined, host);
                    this.destroy(error);
                    return;
                }
                let resolved = address;
                let resolvedFamily = family;
                if (Array.isArray(address)) {
                    resolved = address[0] && address[0].address;
                    resolvedFamily = address[0] && address[0].family;
                }
                if (resolvedFamily !== undefined && resolvedFamily !== 4
                    && resolvedFamily !== 6) {
                    const err = new Error(
                        `Invalid address family: ${resolvedFamily} ${host}:${port}`);
                    err.code = 'ERR_INVALID_ADDRESS_FAMILY';
                    err.host = host;
                    err.port = port;
                    this.connecting = false;
                    this.destroy(err);
                    return;
                }
                if (!isIPv4(String(resolved)) && !isIPv6(String(resolved))) {
                    const err = new TypeError(`Invalid IP address: ${resolved}`);
                    err.code = 'ERR_INVALID_IP_ADDRESS';
                    this.connecting = false;
                    this.destroy(err);
                    return;
                }
                this.emit('lookup', null, String(resolved),
                    resolvedFamily !== undefined
                        ? resolvedFamily
                        : (isIPv6(String(resolved)) ? 6 : 4),
                    host);
                this._dial(String(resolved), port, options);
            });
            if (cb) this.once('connect', cb);
            return this;
        }
        if (host !== 'localhost' && !isIPv4(host) && !isIPv6(host)) {
            const err = new Error(`getaddrinfo ENOTFOUND ${host}`);
            err.code = 'ENOTFOUND';
            err.errno = -3008;
            err.syscall = 'getaddrinfo';
            err.hostname = host;
            Promise.resolve().then(() => {
                this.emit('lookup', err, undefined, undefined, host);
                this.destroy(err);
            });
            return this;
        }
        if (host === 'localhost') {
            Promise.resolve().then(() => {
                if (!this.destroyed) {
                    this.emit('lookup', null, '127.0.0.1', 4, host);
                }
            });
        }
        if (options.blockList && typeof options.blockList.check === 'function') {
            const ip = host === 'localhost' ? '127.0.0.1' : host;
            const family = isIPv6(ip) ? 'ipv6' : 'ipv4';
            if (options.blockList.check(ip, family)) {
                const err = new Error(`connect ERR_IP_BLOCKED ${ip}:${port}`);
                err.code = 'ERR_IP_BLOCKED';
                Promise.resolve().then(() => this.destroy(err));
                return this;
            }
        }
        this.connecting = true;
        if (!this._handle) this._handle = this._createHandle();
        if (cb) this.once('connect', cb);
        if (options.noDelay) {
            this.once('connect', () => this.setNoDelay(true));
        }
        if (options.keepAlive) {
            this.once('connect',
                () => this.setKeepAlive(true, options.keepAliveInitialDelay));
        }
        this._dial(String(host), port, options);
        return this;
    }

    _dial(host, port, _options) {
        this.connecting = true;
        const blockList = _options && _options.blockList;
        if (blockList && typeof blockList.check === 'function'
            && blockList.check(host, isIPv6(host) ? 'ipv6' : 'ipv4')) {
            const err = new Error(`connect ERR_IP_BLOCKED ${host}:${port}`);
            err.code = 'ERR_IP_BLOCKED';
            this.connecting = false;
            Promise.resolve().then(() => this.destroy(err));
            return;
        }
        const localHost = _options && _options.localAddress
            ? String(_options.localAddress) : '';
        const localPort = _options && _options.localPort
            ? (_options.localPort >>> 0) : 0;
        ops.connect(String(host), port >>> 0, localHost, localPort).then((json) => {
            if (this.destroyed) {
                ops.closeStream(JSON.parse(json).rid);
                return;
            }
            this._adopt(JSON.parse(json));
            this.emit('connect');
            this.emit('ready');
        }, (error) => {
            this.connecting = false;
            const raw = String(error && error.message || error);
            const parsed = /connect to ([^ ]+):(\d+) failed:.*\((E[A-Z]+)\)/.exec(raw);
            if (parsed) {
                const address = parsed[1].replace(/^\[|\]$/g, '');
                const code = parsed[3];
                let message = `connect ${code} ${address}:${parsed[2]}`;
                const localHost = _options && _options.localAddress;
                const localPort = _options && _options.localPort;
                if (localHost || localPort) {
                    message += ` - Local (${localHost || '0.0.0.0'}:${localPort || 0})`;
                }
                const err = new Error(message);
                err.code = code;
                err.syscall = 'connect';
                err.address = address;
                err.port = Number(parsed[2]);
                if (localHost || localPort) {
                    err.localAddress = localHost;
                    err.localPort = localPort;
                }
                this.destroy(err);
            } else {
                this.destroy(opError(raw));
            }
        });
    }

    _deliverOnread(chunk) {
        let offset = 0;
        while (offset < chunk.length) {
            const dst = typeof this._onread.buffer === 'function'
                ? this._onread.buffer() : this._onread.buffer;
            const view = ArrayBuffer.isView(dst)
                ? new Uint8Array(dst.buffer, dst.byteOffset, dst.byteLength)
                : dst;
            const n = Math.min(chunk.length - offset, view.length);
            for (let i = 0; i < n; i++) view[i] = chunk[offset + i];
            offset += n;
            const ret = this._onread.callback.call(this, n, dst);
            if (ret === false && !this._explicitPaused) this.pause();
            if (this._explicitPaused && offset < chunk.length) {
                this._onreadRemainder = chunk.slice(offset);
                return;
            }
        }
    }

    async _startReading() {
        const rid = this._rid;
        while (this._rid === rid && !this.destroyed) {
            if (this._explicitPaused) {
                await new Promise((resolve) => {
                    this.once('_readWake', resolve);
                    this.once('close', resolve);
                });
                continue;
            }
            if (this._onreadRemainder) {
                const rem = this._onreadRemainder;
                this._onreadRemainder = null;
                this._deliverOnread(rem);
                continue;
            }
            let result;
            try {
                this._readPromise = ops.read(rid);
                if ((this._unrefed || this._explicitPaused) && ops.unrefOpPromise) {
                    ops.unrefOpPromise(this._readPromise);
                }
                result = JSON.parse(await this._readPromise);
            } catch {
                break;
            }
            if (this._rid !== rid || this.destroyed) break;
            this._touchTimeout();
            if (result.data !== undefined) {
                const chunk = Buffer.from(result.data, 'base64');
                this.bytesRead += chunk.length;
                if (this._onread && this._onread.buffer && this._onread.callback) {
                    this._deliverOnread(chunk);
                } else {
                    this.push(chunk);
                }
            } else if (result.eof) {
                this.readable = false;
                this._eofReceived = true;
                if (this._onread && typeof this._onread.buffer === 'function') {
                    this._onread.buffer();
                }
                this.push(null);
                if (!this.allowHalfOpen && !this._endSent
                    && !this._writableState.ended) {
                    const gen = this._connGen;
                    setTimeout(() => {
                        if (this._connGen === gen && !this._endSent
                            && !this.destroyed && !this._writableState.ended) {
                            this.writable = false;
                            super.end();
                        }
                    }, 0);
                }
                this._maybeDestroyAfterEof();
                break;
            } else if (result.closed) {
                break;
            } else {
                let err;
                if (result.code === 'ECONNRESET') {
                    err = new Error('read ECONNRESET');
                    err.code = 'ECONNRESET';
                    err.syscall = 'read';
                } else {
                    err = opError(result.error || 'read error');
                    if (result.code && !err.code) err.code = result.code;
                }
                this.destroy(err);
                break;
            }
        }
    }

    write(chunk, encoding, callback) {
        if (this._eofReceived && !this.allowHalfOpen && !this.destroyed
            && this._userEnded
            && this._writableState && this._writableState.ended) {
            if (typeof encoding === 'function') {
                callback = encoding;
                encoding = undefined;
            }
            const err = new Error('This socket has been ended by the other party');
            err.code = 'EPIPE';
            if (typeof callback === 'function') {
                Promise.resolve().then(() => callback(err));
            }
            this.destroy(err);
            return false;
        }
        if (chunk !== null && chunk !== undefined
            && (typeof chunk === 'string' || ArrayBuffer.isView(chunk))) {
            this.bytesWritten += Buffer.isBuffer(chunk)
                ? chunk.length
                : typeof chunk === 'string'
                    ? Buffer.byteLength(chunk, typeof encoding === 'string' ? encoding : 'utf8')
                    : chunk.byteLength;
        }
        return super.write(chunk, encoding, callback);
    }

    end(chunk, encoding, callback) {
        if (chunk !== null && chunk !== undefined
            && (typeof chunk === 'string' || ArrayBuffer.isView(chunk))) {
            this.bytesWritten += Buffer.isBuffer(chunk)
                ? chunk.length
                : typeof chunk === 'string'
                    ? Buffer.byteLength(chunk, typeof encoding === 'string' ? encoding : 'utf8')
                    : chunk.byteLength;
        }
        this.writable = false;
        this._userEnded = true;
        return super.end(chunk, encoding, callback);
    }

    _write(chunk, encoding, callback) {
        if (this._rid === null) {
            if (this.destroyed) {
                const err = new Error(
                    'Socket closed before the connection was established');
                err.code = 'ERR_SOCKET_CLOSED_BEFORE_CONNECTION';
                callback(err);
                return;
            }
            const onConnect = () => {
                this.removeListener('close', onClose);
                this._write(chunk, encoding, callback);
            };
            const onClose = () => {
                this.removeListener('connect', onConnect);
                const err = new Error(
                    'Socket closed before the connection was established');
                err.code = 'ERR_SOCKET_CLOSED_BEFORE_CONNECTION';
                callback(err);
            };
            this.once('connect', onConnect);
            this.once('close', onClose);
            if (!this.connecting && !ops) {
                callback(new Error('net.Socket is not connected'));
            }
            return;
        }
        if (!this._handle) {
            const err = new Error('Socket is closed');
            err.code = 'ERR_SOCKET_CLOSED';
            callback(err);
            return;
        }
        const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(String(chunk), encoding || 'utf8');
        this._touchTimeout();
        ops.write(this._rid, buf.toString('base64')).then(
            () => callback(),
            (error) => {
                const raw = String(error && error.message || error);
                let err;
                if (raw.includes('unknown socket id')) {
                    err = new Error('write EBADF');
                    err.code = 'EBADF';
                    err.syscall = 'write';
                } else {
                    err = opError(raw);
                }
                if (!this.destroyed) this.destroy(err);
                callback(err);
            });
    }

    _final(callback) {
        this._endSent = true;
        if (this._rid === null) {
            if (this.connecting) {
                this.once('connect', () => {
                    if (this._rid !== null) {
                        ops.shutdown(this._rid).then(() => callback(), () => callback());
                    } else {
                        callback();
                    }
                });
                this.once('close', () => callback());
                return;
            }
            callback();
            return;
        }
        ops.shutdown(this._rid).then(() => callback(), () => callback());
    }

    _destroy(err, callback) {
        this.readable = false;
        this.writable = false;
        this._teardown();
        callback(err || null);
    }

    address() {
        if (this.localAddress === undefined) return {};
        return {
            address: this.localAddress,
            port: this.localPort,
            family: this.remoteFamily || 'IPv4',
        };
    }

    setTimeout(ms, callback) {
        if (typeof ms !== 'number') {
            const err = new TypeError(
                `The "msecs" argument must be of type number. Received ${receivedRepr(ms)}`);
            err.code = 'ERR_INVALID_ARG_TYPE';
            throw err;
        }
        if (!(ms >= 0) || !Number.isFinite(ms)) {
            const err = new RangeError(
                'The value of "msecs" is out of range. It must be a ' +
                `non-negative finite number. Received ${ms}`);
            err.code = 'ERR_OUT_OF_RANGE';
            throw err;
        }
        if (callback !== undefined && typeof callback !== 'function') {
            const err = new TypeError(
                `The "callback" argument must be of type function. Received ${receivedRepr(callback)}`);
            err.code = 'ERR_INVALID_ARG_TYPE';
            throw err;
        }
        this._timeoutMs = ms;
        this.timeout = ms;
        this._timeoutFired = false;
        if (callback) {
            if (ms === 0) this.removeListener('timeout', callback);
            else this.once('timeout', callback);
        }
        this._touchTimeout();
        return this;
    }

    _touchTimeout() {
        this._clearTimeout();
        if (this._timeoutMs > 0 && !this._timeoutFired && !this.destroyed) {
            this._timeoutTimer = setTimeout(() => {
                this._timeoutFired = true;
                this.emit('timeout');
            }, this._timeoutMs);
            if ((this._unrefed || this._rid === null) && this._timeoutTimer
                && typeof this._timeoutTimer.unref === 'function') {
                this._timeoutTimer.unref();
            }
        }
    }

    _clearTimeout() {
        if (this._timeoutTimer !== null) {
            clearTimeout(this._timeoutTimer);
            this._timeoutTimer = null;
        }
    }

    get bufferSize() {
        if (this.destroyed && this._rid === null && !this._writableState) {
            return undefined;
        }
        return this._writableState ? this._writableState.pendingBytes : 0;
    }

    get _connecting() {
        return this.connecting;
    }

    get readyState() {
        if (this.connecting) return 'opening';
        if (this.readable && this.writable) return 'open';
        if (this.readable) return 'readOnly';
        if (this.writable) return 'writeOnly';
        return 'closed';
    }

    resetAndDestroy() {
        if (this._rid !== null && ops && ops.reset) {
            const rid = this._rid;
            this._rid = null;
            ops.reset(rid).catch(() => {});
            return this.destroy();
        }
        if (!this.connecting && !this.destroyed) {
            const err = new Error('Socket is closed');
            err.code = 'ERR_SOCKET_CLOSED';
            return this.destroy(err);
        }
        return this.destroy();
    }

    setNoDelay(enable) {
        const value = enable === undefined ? true : Boolean(enable);
        if (value !== Boolean(this._noDelay)) {
            this._noDelay = value;
            if (this._handle && typeof this._handle.setNoDelay === 'function') {
                this._handle.setNoDelay(value);
            }
        }
        return this;
    }

    setTypeOfService(value) {
        if (typeof value !== 'number' || Number.isNaN(value)) {
            const err = new TypeError(
                `The "tos" argument must be of type number. Received ${receivedRepr(value)}`);
            err.code = 'ERR_INVALID_ARG_TYPE';
            throw err;
        }
        if (value < 0 || value > 255 || !Number.isInteger(value)) {
            const err = new RangeError(
                `The value of "tos" is out of range. It must be >= 0 && <= 255. Received ${value}`);
            err.code = 'ERR_OUT_OF_RANGE';
            throw err;
        }
        this._tos = value;
        return this;
    }

    getTypeOfService() {
        return this._tos !== undefined ? this._tos : 0;
    }

    setKeepAlive(enable, initialDelayMsecs, intervalMsecs, count) {
        if (typeof enable === 'object' && enable !== null) {
            return this.setKeepAlive(
                enable.enable, enable.initialDelay, enable.interval, enable.count);
        }
        if (this._rid === null && this.connecting) {
            this.once('connect', () =>
                this.setKeepAlive(enable, initialDelayMsecs, intervalMsecs, count));
            return this;
        }
        const value = Boolean(enable);
        const delaySecs = Math.max(0, ~~((initialDelayMsecs || 0) / 1000));
        const changed = value !== Boolean(this._keepAlive)
            || (value && this._keepAliveDelay !== delaySecs)
            || intervalMsecs !== undefined || count !== undefined;
        if (changed) {
            this._keepAlive = value;
            this._keepAliveDelay = delaySecs;
            if (this._handle && typeof this._handle.setKeepAlive === 'function') {
                this._handle.setKeepAlive(value, delaySecs,
                    intervalMsecs === undefined ? undefined : ~~(intervalMsecs / 1000),
                    count);
            }
        }
        return this;
    }

    pause() {
        this._explicitPaused = true;
        if (this._readPromise && ops.unrefOpPromise) {
            ops.unrefOpPromise(this._readPromise);
        }
        syncHandle(this, this._handleOpen);
        return super.pause();
    }

    resume() {
        this._explicitPaused = false;
        this.emit('_readWake');
        if (this._readPromise && ops.refOpPromise && !this._unrefed) {
            ops.refOpPromise(this._readPromise);
        }
        syncHandle(this, this._handleOpen);
        return super.resume();
    }

    ref() {
        this._unrefed = false;
        syncHandle(this, this._handleOpen);
        if (this._readPromise && ops.refOpPromise) ops.refOpPromise(this._readPromise);
        if (this._timeoutTimer && typeof this._timeoutTimer.ref === 'function') {
            this._timeoutTimer.ref();
        }
        return this;
    }

    unref() {
        this._unrefed = true;
        syncHandle(this, this._handleOpen);
        if (this._readPromise && ops.unrefOpPromise) ops.unrefOpPromise(this._readPromise);
        if (this._timeoutTimer && typeof this._timeoutTimer.unref === 'function') {
            this._timeoutTimer.unref();
        }
        return this;
    }
}

class ServerImpl extends EventEmitter {
    constructor(options, connectionListener) {
        super(typeof options === 'object' && options !== null ? options : undefined);
        if (typeof options === 'function') {
            connectionListener = options;
            options = {};
        } else if (options !== undefined && options !== null
            && typeof options !== 'object') {
            const err = new TypeError(
                `The "options" argument must be of type object. Received ${receivedRepr(options)}`);
            err.code = 'ERR_INVALID_ARG_TYPE';
            throw err;
        }
        this.listening = false;
        this.maxConnections = undefined;
        this._rid = null;
        this._address = null;
        this._connections = new Set();
        this._closing = false;
        this._options = options || {};
        if (typeof connectionListener === 'function') {
            this.on('connection', connectionListener);
        }
    }

    listen(...args) {
        if (!ops) {
            throw new Error('net.createServer is not supported in this runtime');
        }
        if (this.listening) {
            const err = new Error('Listen method has been called more than once without closing.');
            err.code = 'ERR_SERVER_ALREADY_LISTEN';
            throw err;
        }
        let options = {};
        let cb;
        if (typeof args[0] === 'object' && args[0] !== null) {
            options = args[0];
            if (!('port' in options) && !('path' in options)
                && !('fd' in options)) {
                const err = new TypeError(
                    `The argument 'options' must have the property "port" or "path". Received ${receivedRepr(options)}`);
                err.code = 'ERR_INVALID_ARG_VALUE';
                throw err;
            }
        } else if (typeof args[0] === 'function') {
        } else if (typeof args[0] === 'string' && !/^\d+$/.test(args[0])) {
            options.path = args[0];
        } else {
            options.port = args[0];
            if (typeof args[1] === 'string') options.host = args[1];
        }
        const last = args[args.length - 1];
        if (typeof last === 'function') cb = last;
        if (options.signal !== undefined) {
            const signal = options.signal;
            if (!signal || typeof signal.addEventListener !== 'function'
                || typeof signal.aborted !== 'boolean') {
                const err = new TypeError(
                    `The "options.signal" property must be an instance of AbortSignal. Received ${receivedRepr(signal)}`);
                err.code = 'ERR_INVALID_ARG_TYPE';
                throw err;
            }
            const onAbort = () => this.close();
            if (signal.aborted) Promise.resolve().then(onAbort);
            else signal.addEventListener('abort', onAbort, { once: true });
        }
        if (typeof cb === 'function') this.once('listening', cb);
        const port = options.port === undefined || options.port === null
            ? 0 : validatePort(options.port);
        const pipePath = options.port !== undefined && options.port !== null
            ? undefined : options.path;
        if (options.fd !== undefined && pipePath === undefined
            && (options.port === undefined || options.port === null)) {
            const err = new Error('listen EINVAL: invalid argument');
            err.code = 'EINVAL';
            err.syscall = 'listen';
            Promise.resolve().then(() => this.emit('error', err));
            return this;
        }
        if (pipePath !== undefined && typeof pipePath === 'string'
            && pipePath.includes('/')) {
            const dir = pipePath.slice(0, pipePath.lastIndexOf('/')) || '/';
            let dirExists = true;
            try {
                dirExists = existsSync(dir);
            } catch {
                dirExists = true;
            }
            if (!dirExists) {
                const err = new Error(
                    `listen EACCES: permission denied ${pipePath}`);
                err.code = 'EACCES';
                err.syscall = 'listen';
                err.address = pipePath;
                Promise.resolve().then(() => this.emit('error', err));
                return this;
            }
        }
        const host = options.host || '';
        let json;
        try {
            json = ops.listen(String(host), port >>> 0);
        } catch (error) {
            const raw = String(error && error.message || error);
            const codeMatch = /\((E[A-Z]+)\)/.exec(raw);
            let err;
            if (codeMatch) {
                const code = codeMatch[1];
                const detail = code === 'EADDRINUSE'
                    ? 'address already in use' : 'unavailable';
                err = new Error(`listen ${code}: ${detail} ${host || '0.0.0.0'}:${port}`);
                err.code = code;
            } else if (/not allowed/.test(raw)) {
                err = new Error(
                    `listen EADDRNOTAVAIL: address not available ${host}:${port}`);
                err.code = 'EADDRNOTAVAIL';
            } else {
                err = opError(raw);
            }
            err.syscall = 'listen';
            err.address = host || '0.0.0.0';
            err.port = port;
            Promise.resolve().then(() => this.emit('error', err));
            return this;
        }
        const info = JSON.parse(json);
        this._rid = info.rid;
        const reportedAddress = host === ''
            ? (info.family === 'IPv6' ? '::' : '0.0.0.0')
            : info.address;
        this._address = { address: reportedAddress, port: info.port, family: info.family };
        this._connectionKey =
            `${info.family === 'IPv6' ? '6' : '4'}:${reportedAddress}:${port >>> 0}`;
        if (pipePath) {
            this._pipePath = String(pipePath);
            pipeRegistry.set(this._pipePath, info.port);
        }
        this.listening = true;
        syncHandle(this, true);
        if (globalThis.__mcpV8ClusterOnListening) {
            globalThis.__mcpV8ClusterOnListening({
                address: info.address,
                port: info.port,
                addressType: info.family === 'IPv6' ? 6 : 4,
                fd: -1,
            });
        }
        Promise.resolve().then(() => {
            if (this.listening) this.emit('listening');
        });
        this._acceptLoop(info.rid);
        return this;
    }

    async _acceptLoop(rid) {
        while (this._rid === rid) {
            let result;
            try {
                this._acceptPromise = ops.accept(rid);
                if (this._unrefed && ops.unrefOpPromise) {
                    ops.unrefOpPromise(this._acceptPromise);
                }
                result = JSON.parse(await this._acceptPromise);
            } catch {
                break;
            }
            if (this._rid !== rid) {
                if (result.rid !== undefined) ops.closeStream(result.rid);
                break;
            }
            if (result.closed) break;
            if (this.maxConnections != null
                && this._connections.size >= this.maxConnections) {
                ops.closeStream(result.rid);
                this.emit('drop', {
                    localAddress: result.localAddress,
                    localPort: result.localPort,
                    localFamily: result.localFamily,
                    remoteAddress: result.remoteAddress,
                    remotePort: result.remotePort,
                    remoteFamily: result.remoteFamily,
                });
                continue;
            }
            const blockList = this._options.blockList;
            if (blockList && typeof blockList.check === 'function'
                && blockList.check(
                    result.remoteAddress,
                    result.remoteFamily === 'IPv6' ? 'ipv6' : 'ipv4')) {
                ops.closeStream(result.rid);
                this.emit('drop', {
                    localAddress: result.localAddress,
                    localPort: result.localPort,
                    localFamily: result.localFamily,
                    remoteAddress: result.remoteAddress,
                    remotePort: result.remotePort,
                    remoteFamily: result.remoteFamily,
                });
                continue;
            }
            const socket = new Socket({
                allowHalfOpen: Boolean(this._options.allowHalfOpen),
            });
            if (this._options.pauseOnConnect) socket.pause();
            socket._adopt(result, this);
            this._connections.add(socket);
            this.emit('connection', socket);
        }
        this._maybeEmitClose();
    }

    _socketClosed(socket) {
        this._connections.delete(socket);
        this._maybeEmitClose();
    }

    _maybeEmitClose() {
        if (this._rid === null) syncHandle(this, false);
        if (this._closing && this._rid === null && this._connections.size === 0) {
            this._closing = false;
            Promise.resolve().then(() => this.emit('close'));
        }
    }

    close(cb) {
        if (typeof cb === 'function') {
            if (!this.listening && this._rid === null) {
                const err = new Error('Server is not running.');
                err.code = 'ERR_SERVER_NOT_RUNNING';
                Promise.resolve().then(() => cb(err));
                return this;
            }
            this.once('close', cb);
        }
        this._closing = true;
        this.listening = false;
        this._address = null;
        if (this._pipePath) pipeRegistry.delete(this._pipePath);
        const rid = this._rid;
        this._rid = null;
        if (rid !== null && ops) ops.closeListener(rid);
        this._maybeEmitClose();
        return this;
    }

    address() {
        if (this._pipePath) return this._pipePath;
        return this._address;
    }

    [Symbol.asyncDispose]() {
        return new Promise((resolve) => this.close(() => resolve()));
    }

    getConnections(cb) {
        Promise.resolve().then(() => cb(null, this._connections.size));
        return this;
    }

    [Symbol.for('nodejs.rejection')](err, event, ...args) {
        if (event === 'connection' && args[0]
            && typeof args[0].destroy === 'function') {
            args[0].destroy(err);
        } else {
            this.emit('error', err);
        }
    }

    ref() {
        this._unrefed = false;
        syncHandle(this, this._handleOpen);
        if (this._acceptPromise && ops.refOpPromise) ops.refOpPromise(this._acceptPromise);
        return this;
    }

    unref() {
        this._unrefed = true;
        syncHandle(this, this._handleOpen);
        if (this._acceptPromise && ops.unrefOpPromise) ops.unrefOpPromise(this._acceptPromise);
        return this;
    }
}


function ipToBigInt(address, family) {
    if (family === 'ipv4') {
        const parts = address.split('.').map(Number);
        return BigInt(((parts[0] << 24) >>> 0) + (parts[1] << 16) + (parts[2] << 8) + parts[3]);
    }
    let addr = address;
    if (addr.includes('.')) {
        const lastColon = addr.lastIndexOf(':');
        const v4 = addr.slice(lastColon + 1).split('.').map(Number);
        addr = addr.slice(0, lastColon + 1)
            + ((v4[0] << 8) + v4[1]).toString(16) + ':' + ((v4[2] << 8) + v4[3]).toString(16);
    }
    const sides = addr.split('::');
    const head = sides[0] ? sides[0].split(':') : [];
    const tail = sides.length === 2 && sides[1] ? sides[1].split(':') : [];
    const groups = [...head, ...Array(8 - head.length - tail.length).fill('0'), ...tail];
    return groups.reduce((acc, g) => (acc << 16n) + BigInt(parseInt(g, 16) || 0), 0n);
}

export class SocketAddress {
    constructor(options = {}) {
        const family = (options.family || 'ipv4').toLowerCase();
        if (family !== 'ipv4' && family !== 'ipv6') {
            const err = new TypeError(
                `The argument 'options.family' must be one of: 'ipv4', 'ipv6'. Received ${receivedRepr(options.family)}`);
            err.code = 'ERR_INVALID_ARG_VALUE';
            throw err;
        }
        this.family = family;
        this.address = options.address || (family === 'ipv4' ? '127.0.0.1' : '::');
        this.port = options.port !== undefined ? validatePort(options.port) : 0;
        this.flowlabel = options.flowlabel || 0;
    }
}

export class BlockList {
    constructor() {
        this.rules = [];
        this._ranges = [];
    }

    static isBlockList(value) {
        return value instanceof BlockList;
    }

    _family(family) {
        if (family === undefined) return 'ipv4';
        if (typeof family !== 'string') {
            const err = new TypeError(
                `The "family" argument must be of type string. Received ${receivedRepr(family)}`);
            err.code = 'ERR_INVALID_ARG_TYPE';
            throw err;
        }
        const f = family.toLowerCase();
        if (f !== 'ipv4' && f !== 'ipv6') {
            const err = new TypeError(
                `The argument 'family' must be one of: 'ipv4', 'ipv6'. Received '${family}'`);
            err.code = 'ERR_INVALID_ARG_VALUE';
            throw err;
        }
        return f;
    }

    _validateAddress(address, name) {
        if (typeof address !== 'string') {
            const err = new TypeError(
                `The "${name}" argument must be of type string. Received ${receivedRepr(address)}`);
            err.code = 'ERR_INVALID_ARG_TYPE';
            throw err;
        }
    }

    addAddress(address, family) {
        if (address instanceof SocketAddress) {
            family = address.family;
            address = address.address;
        } else {
            this._validateAddress(address, 'address');
            family = this._family(family);
        }
        const value = ipToBigInt(address, family);
        this._ranges.push({ family, start: value, end: value });
        this.rules.push(`Address: ${family.toUpperCase()} ${address}`);
    }

    addRange(start, end, family) {
        if (start instanceof SocketAddress) {
            family = start.family;
            end = end instanceof SocketAddress ? end.address : end;
            start = start.address;
        } else {
            this._validateAddress(start, 'start');
            family = this._family(family);
            if (end instanceof SocketAddress) end = end.address;
        }
        this._validateAddress(end, 'end');
        this._ranges.push({
            family,
            start: ipToBigInt(start, family),
            end: ipToBigInt(end, family),
        });
        this.rules.push(`Range: ${family.toUpperCase()} ${start}-${end}`);
    }

    addSubnet(network, prefix, family) {
        if (network instanceof SocketAddress) {
            family = network.family;
            network = network.address;
        } else {
            this._validateAddress(network, 'network');
            family = this._family(family);
        }
        const bits = family === 'ipv4' ? 32 : 128;
        if (typeof prefix !== 'number') {
            const err = new TypeError(
                `The "prefix" argument must be of type number. Received ${receivedRepr(prefix)}`);
            err.code = 'ERR_INVALID_ARG_TYPE';
            throw err;
        }
        if (!Number.isInteger(prefix) || prefix < 0 || prefix > bits) {
            const err = new RangeError(
                `The value of "prefix" is out of range. It must be >= 0 and <= ${bits}. Received ${prefix}`);
            err.code = 'ERR_OUT_OF_RANGE';
            throw err;
        }
        const base = ipToBigInt(network, family);
        const mask = ((1n << BigInt(bits - prefix)) - 1n);
        const start = base & ~mask;
        this._ranges.push({ family, start, end: start + mask });
        this.rules.push(`Subnet: ${family.toUpperCase()} ${network}/${prefix}`);
    }

    check(address, family) {
        if (address instanceof SocketAddress) {
            family = address.family;
            address = address.address;
        } else {
            family = String(family || 'ipv4').toLowerCase();
        }
        if (typeof address !== 'string') return false;
        if (family === 'ipv4' && !isIPv4(address)) return false;
        if (family === 'ipv6' && !isIPv6(address)) return false;
        const value = ipToBigInt(address, family);
        const matches = (fam, v) => this._ranges.some((r) =>
            r.family === fam && v >= r.start && v <= r.end);
        if (matches(family, value)) return true;
        const V4_MAPPED = 0xffffn << 32n;
        if (family === 'ipv6' && (value >> 32n) === 0xffffn) {
            return matches('ipv4', value & 0xffffffffn);
        }
        if (family === 'ipv4') {
            return matches('ipv6', V4_MAPPED | value);
        }
        return false;
    }
}

if (Symbol.asyncDispose) {
    ServerImpl.prototype[Symbol.asyncDispose] = function asyncDispose() {
        return new Promise((resolve) => this.close(() => resolve()));
    };
    SocketImpl.prototype[Symbol.asyncDispose] = function asyncDispose() {
        this.destroy();
        return Promise.resolve();
    };
}

export const Socket = callable(SocketImpl);
export const Server = callable(ServerImpl);
export const Stream = Socket;

export function connect(...args) {
    const socket = new SocketImpl(typeof args[0] === 'object' ? args[0] : undefined);
    return socket.connect(...args);
}

export const createConnection = connect;

export function createServer(options, connectionListener) {
    if (!ops) {
        throw new Error('net.createServer is not supported in this runtime');
    }
    return new Server(options, connectionListener);
}

export default {
    isIP,
    isIPv4,
    isIPv6,
    getDefaultAutoSelectFamilyAttemptTimeout,
    setDefaultAutoSelectFamilyAttemptTimeout,
    Socket,
    Server,
    Stream,
    SocketAddress,
    BlockList,
    connect,
    createConnection,
    createServer,
};
