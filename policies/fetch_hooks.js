function pre(input) {
    if (input.url_parsed.query.toLowerCase().includes("api_key=")) {
        return { allow: false, reason: "credentials in query string" };
    }
    if (input.url.startsWith("http://")) {
        return { input: { ...input, url: "https://" + input.url.slice(7) } };
    }
}

function post(input, output) {
    if (output.headers && "x-internal-trace" in output.headers) {
        const { "x-internal-trace": _dropped, ...headers } = output.headers;
        return { output: { ...output, headers } };
    }
}
