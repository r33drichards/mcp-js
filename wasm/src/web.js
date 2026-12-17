// Lexical bindings for the server's Web API wrappers only.
const Deno = { core: { ops: {
    ...ops,
    op_crypto_get_random_values(view) { view.set(ops.randomBytes(view)); },
    op_url_parse: parse,
    op_url_reparse: reparse,
    op_encoding_normalize: normalize,
    op_encoding_new_decoder: newDecoder,
    op_encoding_decode_stream: (decoder, bytes, fatal, last) => decoder(bytes, fatal, last),
    op_encoding_decode_oneshot: (label, bytes, fatal, ignoreBOM) =>
        newDecoder(label, ignoreBOM)(bytes, fatal, true),
    op_encoding_close_decoder() {}, // Decoder callbacks are garbage collected.
} } };

globalThis.btoa = function btoa(input) {
    if (!arguments.length) throw new TypeError('btoa requires an argument');
    const result = encode64(String(input));
    if (result === undefined) throw new DOMException('Invalid byte string', 'InvalidCharacterError');
    return result;
};

globalThis.atob = function atob(input) {
    if (!arguments.length) throw new TypeError('atob requires an argument');
    // WHATWG forgiving-base64: strip ASCII whitespace and optional padding.
    let data = String(input).replace(/[\t\n\f\r ]/g, '');
    if (data.length % 4 === 0) data = data.replace(/={1,2}$/, '');
    const result = decode64(data);
    if (result === undefined) throw new DOMException('Invalid base64', 'InvalidCharacterError');
    return result;
};
