// The WASIX adapter performs one synchronous HTTP exchange. It checks the
// origin, policy and byte limits itself, and never follows a redirect.
(function (request) {
    const maxUpload = 256 * 1024;
    const maxDownload = 1024 * 1024;

    // Limit streamed uploads as they arrive. Request.bytes() would buffer
    // the entire stream before we could reject an oversized body.
    async function readBody(req) {
        if (req.body === null) return new Uint8Array(0);
        if (req.bodyUsed) throw new TypeError('Request body has already been consumed');
        if (req.method === 'GET' || req.method === 'HEAD') {
            throw new TypeError('GET and HEAD requests cannot have a body');
        }
        const reader = req.body.getReader();
        const cancel = () => reader.cancel(req.signal.reason).catch(() => {});
        req.signal.addEventListener('abort', cancel, { once: true });
        try {
            const bytes = new Uint8Array(maxUpload);
            let size = 0;
            for (;;) {
                const { done, value } = await reader.read();
                req.signal.throwIfAborted();
                if (done) return bytes.subarray(0, size);
                if (!(value instanceof Uint8Array)) throw new TypeError('Expected byte chunks');
                if (size + value.length > maxUpload) throw new RangeError('Request exceeds 256 KiB');
                bytes.set(value, size);
                size += value.length;
            }
        } catch (error) {
            reader.cancel(error).catch(() => {});
            throw error;
        } finally {
            req.signal.removeEventListener('abort', cancel);
        }
    }

    function decodeBody(base64) {
        if (base64.length > 4 * Math.ceil(maxDownload / 3)) {
            throw new RangeError('Response exceeds 1 MiB');
        }
        const binary = atob(base64);
        if (binary.length > maxDownload) throw new RangeError('Response exceeds 1 MiB');
        const bytes = new Uint8Array(binary.length);
        for (let i = 0; i < bytes.length; i++) bytes[i] = binary.charCodeAt(i);
        return bytes;
    }

    // The shared Response constructor accepts no URL or response type.
    // Preserve both on clones while leaving body handling to the web shim.
    function withMetadata(response, url) {
        Object.defineProperties(response, {
            url: { value: url },
            type: { value: 'basic' },
            clone: { value() { return withMetadata(Response.prototype.clone.call(this), url); } },
        });
        return response;
    }

    globalThis.fetch = async function fetch(input, init) {
        const req = input instanceof Request && init === undefined ? input : new Request(input, init);
        req.signal.throwIfAborted();
        if (!['follow', 'manual', 'error'].includes(req.redirect)) {
            throw new TypeError('Invalid redirect mode');
        }
        const headers = JSON.stringify(Array.from(req.headers));
        const body = await readBody(req);
        // JS cannot interrupt the host callback. Honor aborts until dispatch.
        req.signal.throwIfAborted();
        const result = JSON.parse(request(req.url, req.method, headers, body));
        // Treat the default "follow" as "error". Only an explicit "manual"
        // exposes the original redirect response, without contacting its target.
        if (req.redirect !== 'manual' && [301, 302, 303, 307, 308].includes(result.status)) {
            throw new TypeError('Redirects are disabled');
        }
        const noBody = req.method === 'HEAD' || [204, 205, 304].includes(result.status);
        const bytes = noBody ? null : decodeBody(result.body);
        return withMetadata(new Response(bytes, result), result.url);
    };
})
