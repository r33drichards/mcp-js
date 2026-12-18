import { Buffer } from 'node:buffer';

// Keep a decoder per stream. Node treats the UTF-8 BOM as text.
class Utf8Decoder {
    #decoder = new TextDecoder('utf-8', { ignoreBOM: true });
    write(bytes) { return this.#decoder.decode(bytes, { stream: true }); }
    finish() { return this.#decoder.decode(); }
}

// For fixed-width conversions, only the unfinished final group needs
// to survive a write. Copy that tail so callers can reuse their buffer.
class BlockDecoder {
    #pending = Buffer.alloc(0);
    constructor(encoding, complete = bytes => bytes.length) {
        this.encoding = encoding;
        this.complete = complete;
    }
    write(bytes) {
        const chunk = Buffer.concat([this.#pending, bytes]);
        const end = this.complete(chunk);
        this.#pending = Buffer.from(chunk.subarray(end));
        return chunk.toString(this.encoding, 0, end);
    }
    finish() {
        const tail = this.#pending;
        this.#pending = Buffer.alloc(0);
        return tail.toString(this.encoding);
    }
}

const triples = bytes => bytes.length - bytes.length % 3;
const utf16 = bytes => {
    const n = bytes.length;
    // Defer an incomplete code unit or a high surrogate at the boundary.
    if (n % 2) return n - 1;
    return n >= 2 && (bytes[n - 1] & 0xfc) === 0xd8 ? n - 2 : n;
};
const decoders = new Map([
    ['utf8', () => new Utf8Decoder()],
    ['utf16le', () => new BlockDecoder('utf16le', utf16)],
    ['base64', () => new BlockDecoder('base64', triples)],
    ['base64url', () => new BlockDecoder('base64url', triples)],
    ...['hex', 'ascii', 'latin1'].map(name => [name, () => new BlockDecoder(name)]),
]);
const aliases = new Map([
    ['utf-8', 'utf8'], ['utf-16le', 'utf16le'], ['ucs-2', 'utf16le'],
    ['ucs2', 'utf16le'], ['binary', 'latin1'],
]);

export class StringDecoder {
    #decoder;
    constructor(encoding = 'utf8') {
        const label = String(encoding).toLowerCase();
        this.encoding = aliases.get(label) ?? label;
        const create = decoders.get(this.encoding);
        if (!create) {
            throw Object.assign(new TypeError('Unknown encoding: ' + encoding),
                { code: 'ERR_UNKNOWN_ENCODING' });
        }
        this.#decoder = create();
    }
    write(chunk) {
        if (typeof chunk === 'string') return chunk;
        if (!ArrayBuffer.isView(chunk)) throw new TypeError('Expected a buffer or byte view');
        return this.#decoder.write(Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength));
    }
    end(chunk) {
        return (chunk === undefined ? '' : this.write(chunk)) + this.#decoder.finish();
    }
}

export default { StringDecoder };
