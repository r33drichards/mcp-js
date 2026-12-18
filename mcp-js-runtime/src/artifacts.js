// Normalize views without losing their offset or exposing the host callback.
(function (write) {
    const encoder = new TextEncoder();
    globalThis.artifact = function artifact(key, mime, data) {
        let bytes;
        if (typeof data === 'string') {
            bytes = encoder.encode(data);
        } else if (data instanceof ArrayBuffer) {
            bytes = new Uint8Array(data);
        } else if (ArrayBuffer.isView(data)) {
            bytes = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
        } else {
            throw new TypeError('artifact expects a string, ArrayBuffer or typed array');
        }
        write(key, mime, bytes);
    };
})
