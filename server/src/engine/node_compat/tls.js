import { Socket } from 'node:net';

export function createSecureContext(options) {
    return { context: options || {} };
}

export function checkServerIdentity(_hostname, _cert) {
    return undefined;
}

export const rootCertificates = Object.freeze([]);

export class TLSSocket extends Socket {
    getPeerCertificate() { return {}; }
    getCipher() { return undefined; }
    alpnProtocol = false;
}

export function connect() {
    return new TLSSocket().connect();
}

export default {
    createSecureContext,
    checkServerIdentity,
    rootCertificates,
    TLSSocket,
    connect,
    CLIENT_RENEG_LIMIT: 3,
    CLIENT_RENEG_WINDOW: 600,
};
