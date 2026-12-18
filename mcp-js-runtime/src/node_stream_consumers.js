import { Buffer } from 'node:buffer';

// Blob normalizes strings and byte views and honors each view's offset.
export async function blob(stream) {
    const parts = [];
    for await (const chunk of stream) parts.push(chunk);
    return new Blob(parts);
}

export async function arrayBuffer(stream) {
    return (await blob(stream)).arrayBuffer();
}

export async function buffer(stream) {
    return Buffer.from(await arrayBuffer(stream));
}

export async function text(stream) {
    return (await blob(stream)).text();
}

export async function json(stream) {
    return JSON.parse(await text(stream));
}

export default { blob, arrayBuffer, buffer, text, json };
