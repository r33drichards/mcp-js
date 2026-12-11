import { EventEmitter } from 'node:events';
import { Buffer } from 'node:buffer';

function ops() {
    const bound = globalThis.__mcpV8Http2Ops;
    if (!bound) {
        throw new Error(
            'http2 is not enabled: start mcp-v8 with an "http2" section in --policies-json');
    }
    return bound;
}


function b64FromBytes(bytes) {
    let bin = '';
    const CHUNK = 0x8000;
    for (let i = 0; i < bytes.length; i += CHUNK) {
        bin += String.fromCharCode.apply(null, bytes.subarray(i, i + CHUNK));
    }
    return btoa(bin);
}

function bytesFromB64(b64) {
    const bin = atob(b64 || '');
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i) & 0xff;
    return out;
}


export const sensitiveHeaders = Symbol('nodejs.http2.sensitiveHeaders');

export const constants = Object.freeze({
    NGHTTP2_FLAG_NONE: 0,
    NGHTTP2_FLAG_END_STREAM: 1,
    NGHTTP2_FLAG_ACK: 1,
    NGHTTP2_FLAG_END_HEADERS: 4,
    NGHTTP2_FLAG_PADDED: 8,
    NGHTTP2_FLAG_PRIORITY: 32,

    NGHTTP2_NO_ERROR: 0,
    NGHTTP2_PROTOCOL_ERROR: 1,
    NGHTTP2_INTERNAL_ERROR: 2,
    NGHTTP2_FLOW_CONTROL_ERROR: 3,
    NGHTTP2_SETTINGS_TIMEOUT: 4,
    NGHTTP2_STREAM_CLOSED: 5,
    NGHTTP2_FRAME_SIZE_ERROR: 6,
    NGHTTP2_REFUSED_STREAM: 7,
    NGHTTP2_CANCEL: 8,
    NGHTTP2_COMPRESSION_ERROR: 9,
    NGHTTP2_CONNECT_ERROR: 10,
    NGHTTP2_ENHANCE_YOUR_CALM: 11,
    NGHTTP2_INADEQUATE_SECURITY: 12,
    NGHTTP2_HTTP_1_1_REQUIRED: 13,

    HTTP2_HEADER_STATUS: ':status',
    HTTP2_HEADER_METHOD: ':method',
    HTTP2_HEADER_AUTHORITY: ':authority',
    HTTP2_HEADER_SCHEME: ':scheme',
    HTTP2_HEADER_PATH: ':path',
    HTTP2_HEADER_CONTENT_TYPE: 'content-type',
    HTTP2_HEADER_CONTENT_LENGTH: 'content-length',
    HTTP2_HEADER_ACCEPT_ENCODING: 'accept-encoding',
    HTTP2_HEADER_TE: 'te',
    HTTP2_HEADER_USER_AGENT: 'user-agent',

    HTTP2_METHOD_POST: 'POST',
    HTTP2_METHOD_GET: 'GET',
});


class ClientHttp2Stream extends EventEmitter {
    constructor(session) {
        super();
        this._session = session;
        this._rid = null;
        this._pendingOpen = null;
        this._writeChain = Promise.resolve();
        this._writableEnded = false;
        this._closed = false;
        this._paused = false;
        this._readQueue = [];
        this._readLoopDone = false;
        this.rstCode = undefined;
        this.id = undefined;
    }

    write(chunk, encoding, callback) {
        if (typeof encoding === 'function') {
            callback = encoding;
            encoding = undefined;
        }
        if (this._writableEnded || this._closed) {
            if (callback) callback();
            return true;
        }
        const bytes = toBytes(chunk, encoding);
        const self = this;
        this._writeChain = this._writeChain
            .then(() => self._opened())
            .then(() => ops().sendData(self._rid, b64FromBytes(bytes), false))
            .then(
                () => { if (callback) callback(); },
                (err) => {
                    if (self._closed) { if (callback) callback(); return; }
                    if (callback) callback(err);
                    else self._fail(err);
                });
        return true;
    }

    end(chunk, encoding, callback) {
        if (typeof chunk === 'function') { callback = chunk; chunk = undefined; }
        if (typeof encoding === 'function') { callback = encoding; encoding = undefined; }
        if (this._writableEnded || this._closed) {
            if (callback) callback();
            return this;
        }
        if (chunk !== undefined && chunk !== null) this.write(chunk, encoding);
        this._writableEnded = true;
        const self = this;
        this._writeChain = this._writeChain
            .then(() => self._opened())
            .then(() => ops().sendData(self._rid, '', true))
            .then(
                () => { if (callback) callback(); },
                (_err) => {
                    if (callback) callback();
                });
        return this;
    }

    get destroyed() { return this._closed; }

    pause() { this._paused = true; return this; }

    resume() {
        this._paused = false;
        while (!this._paused && this._readQueue.length > 0) {
            this.emit('data', this._readQueue.shift());
        }
        return this;
    }

    close(code, callback) {
        if (this._closed) {
            if (callback) callback();
            return;
        }
        this.rstCode = code === undefined ? constants.NGHTTP2_NO_ERROR : code;
        const self = this;
        this._opened().then(
            () => {
                if (self._rid !== null) {
                    try { ops().cancelStream(self._rid, self.rstCode); } catch (_e) {}
                }
                self._finishClose();
                if (callback) callback();
            },
            () => { self._finishClose(); if (callback) callback(); });
    }

    destroy(_error) { this.close(constants.NGHTTP2_CANCEL); }

    setTimeout(_ms, _cb) {   }

    _opened() {
        return this._pendingOpen || Promise.reject(new Error('stream not started'));
    }

    _finishClose() {
        if (this._closed) return;
        this._closed = true;
        this.emit('close');
    }

    _fail(err) {
        if (this._closed) return;
        if (this.rstCode === undefined) this.rstCode = constants.NGHTTP2_INTERNAL_ERROR;
        this.emit('error', err instanceof Error ? err : new Error(String(err)));
        this._finishClose();
    }

    _deliverData(bytes) {
        const buf = Buffer.from(bytes);
        if (this._paused) this._readQueue.push(buf);
        else this.emit('data', buf);
    }

    async _run() {
        try {
            await this._pendingOpen;
        } catch (err) {
            this._fail(err);
            return;
        }

        try {
            const response = JSON.parse(await ops().response(this._rid));
            if (response.kind === 'reset') {
                this.rstCode = response.code;
                this._drop();
                const err = new Error('Stream closed with error code ' + response.code);
                err.code = 'ERR_HTTP2_STREAM_ERROR';
                this.emit('error', err);
                this._finishClose();
                return;
            }
            if (response.kind === 'error') {
                this._drop();
                this._fail(new Error(response.message || 'http2 stream error'));
                return;
            }
            const headers = response.headers || {};
            headers[':status'] = response.status;
            this.emit('response', headers, response.endStream ? constants.NGHTTP2_FLAG_END_STREAM : 0);
            if (response.endStream) {
                if (this.rstCode === undefined) this.rstCode = constants.NGHTTP2_NO_ERROR;
                this.emit('end');
                this._drop();
                this._finishClose();
                return;
            }

            for (;;) {
                const event = JSON.parse(await ops().read(this._rid));
                if (event.kind === 'data') {
                    this._deliverData(bytesFromB64(event.data));
                } else if (event.kind === 'trailers') {
                    this.emit('trailers', event.trailers || {}, 0);
                } else if (event.kind === 'end') {
                    if (this.rstCode === undefined) this.rstCode = constants.NGHTTP2_NO_ERROR;
                    this.emit('end');
                    this._drop();
                    this._finishClose();
                    return;
                } else if (event.kind === 'reset') {
                    this.rstCode = event.code;
                    this._drop();
                    const err = new Error('Stream closed with error code ' + event.code);
                    err.code = 'ERR_HTTP2_STREAM_ERROR';
                    this.emit('error', err);
                    this._finishClose();
                    return;
                } else {
                    this._drop();
                    this._fail(new Error(event.message || 'http2 stream error'));
                    return;
                }
            }
        } catch (err) {
            if (!this._closed) {
                this._drop();
                this._fail(err);
            }
        }
    }

    _drop() {
        if (this._rid !== null) {
            try { ops().dropStream(this._rid); } catch (_e) {}
        }
    }
}

function toBytes(chunk, encoding) {
    if (chunk instanceof Uint8Array) return chunk;
    if (chunk instanceof ArrayBuffer) return new Uint8Array(chunk);
    if (ArrayBuffer.isView(chunk)) {
        return new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength);
    }
    return new Uint8Array(Buffer.from(String(chunk), encoding || 'utf8'));
}


class ClientHttp2Session extends EventEmitter {
    constructor(authority, _options) {
        super();
        this._rid = null;
        this._closed = false;
        this._connectPromise = null;
        this.closed = false;
        this.destroyed = false;

        const url = typeof authority === 'string' ? authority : String(authority);
        const host = url.replace(/^https?:\/\//, '').replace(/\/.*$/, '');
        const socket = new EventEmitter();
        socket.remoteAddress = host.replace(/:\d+$/, '');
        socket.remotePort = Number((host.match(/:(\d+)$/) || [])[1]) || undefined;
        socket.localAddress = undefined;
        socket.localPort = undefined;
        socket.destroyed = false;
        socket.setNoDelay = () => socket;
        socket.setKeepAlive = () => socket;
        socket.setTimeout = () => socket;
        socket.ref = () => socket;
        socket.unref = () => socket;
        socket.destroy = () => socket;
        this.socket = socket;
        this.encrypted = /^https:/.test(url);

        const self = this;
        this._connectPromise = (async () => {
            const raw = await ops().connect(url);
            self._rid = JSON.parse(raw).rid;
            self.emit('connect', self);
        })();
        this._connectPromise.catch((err) => {
            self.destroyed = true;
            self.emit('error', err instanceof Error ? err : new Error(String(err)));
            self._finishClose();
        });
    }

    request(headers, options) {
        if (this._closed) throw new Error('session is closed');
        const map = {};
        for (const name of Object.keys(headers || {})) {
            const value = headers[name];
            if (value === undefined || value === null) continue;
            map[name] = Array.isArray(value) ? value.join(', ') : String(value);
        }
        const endStream = !!(options && options.endStream);
        const stream = new ClientHttp2Stream(this);
        const self = this;
        stream._pendingOpen = this._connectPromise.then(async () => {
            const raw = await ops().request(self._rid, JSON.stringify(map), endStream);
            const result = JSON.parse(raw);
            stream._rid = result.rid;
            stream.id = result.rid;
        });
        stream._pendingOpen.catch(() => {});
        stream._run();
        return stream;
    }

    get state() {
        return {
            effectiveLocalWindowSize: 65535,
            effectiveRecvDataLength: 0,
            nextStreamID: 1,
            localWindowSize: 65535,
            lastProcStreamID: 0,
            remoteWindowSize: 65535,
            outboundQueueSize: 0,
            deflateDynamicTableSize: 4096,
            inflateDynamicTableSize: 4096,
        };
    }

    ping(payloadOrCallback, callback) {
        const cb = typeof payloadOrCallback === 'function' ? payloadOrCallback : callback;
        const self = this;
        this._connectPromise
            .then(() => ops().ping(self._rid))
            .then(
                () => { if (cb) cb(null, 0, Buffer.alloc(8)); },
                (err) => { if (cb) cb(err instanceof Error ? err : new Error(String(err)), 0, Buffer.alloc(8)); });
        return true;
    }

    close(callback) {
        if (callback) this.once('close', callback);
        this._teardown();
    }

    destroy(_error, _code) {
        this.destroyed = true;
        this._teardown();
    }

    ref() {}
    unref() {}
    setTimeout(_ms, _cb) {}

    _teardown() {
        if (this._closed) return;
        const self = this;
        this._connectPromise.then(
            () => {
                if (self._rid !== null) {
                    try { ops().closeSession(self._rid); } catch (_e) {}
                }
                self._finishClose();
            },
            () => self._finishClose());
    }

    _finishClose() {
        if (this._closed) return;
        this._closed = true;
        this.closed = true;
        this.destroyed = true;
        this.socket.destroyed = true;
        this.emit('close');
    }
}


export function connect(authority, options, listener) {
    if (typeof options === 'function') {
        listener = options;
        options = undefined;
    }
    const session = new ClientHttp2Session(authority, options);
    if (listener) session.once('connect', listener);
    return session;
}

export function createServer() {
    throw new Error('node:http2 server APIs are not supported in this runtime');
}

export function createSecureServer() {
    throw new Error('node:http2 server APIs are not supported in this runtime');
}

export function getDefaultSettings() {
    return {
        headerTableSize: 4096,
        enablePush: false,
        initialWindowSize: 65535,
        maxFrameSize: 16384,
        maxConcurrentStreams: 4294967295,
        maxHeaderListSize: 65535,
    };
}

export default {
    connect,
    constants,
    sensitiveHeaders,
    createServer,
    createSecureServer,
    getDefaultSettings,
};
