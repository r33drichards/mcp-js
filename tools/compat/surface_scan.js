(function () {
  var MIN_COMMON_API = [
    "AbortController", "AbortSignal", "Event", "EventTarget", "CustomEvent",
    "ErrorEvent", "MessageChannel", "MessageEvent", "MessagePort",
    "PromiseRejectionEvent", "DOMException",
    "fetch", "Headers", "Request", "Response", "FormData",
    "Blob", "File",
    "ReadableStream", "ReadableStreamDefaultReader", "ReadableStreamBYOBReader",
    "WritableStream", "WritableStreamDefaultWriter", "TransformStream",
    "ByteLengthQueuingStrategy", "CountQueuingStrategy",
    "CompressionStream", "DecompressionStream",
    "TextEncoder", "TextDecoder", "TextEncoderStream", "TextDecoderStream",
    "atob", "btoa",
    "URL", "URLSearchParams", "URLPattern",
    "crypto", "Crypto", "CryptoKey", "SubtleCrypto",
    "performance", "Performance",
    "WebAssembly",
    "console", "navigator", "self",
    "setTimeout", "clearTimeout", "setInterval", "clearInterval",
    "queueMicrotask", "structuredClone", "reportError",
  ];

  var EXTRAS = [
    "Buffer", "process", "require", "global",
    "SharedArrayBuffer", "Atomics",
    "fs", "child_process", "mcp", "McpToolError", "Deno",
  ];

  function probe(name) {
    try {
      var t = typeof globalThis[name];
      return t === "undefined" ? null : t;
    } catch (e) {
      return "throws:" + e.name;
    }
  }

  function probeList(names) {
    var out = {};
    for (var i = 0; i < names.length; i++) {
      out[names[i]] = probe(names[i]);
    }
    return out;
  }

  var wasmMembers = [
    "Module", "Instance", "Memory", "Table", "Global", "Tag", "Exception",
    "CompileError", "LinkError", "RuntimeError",
    "compile", "instantiate", "validate",
    "compileStreaming", "instantiateStreaming",
  ];
  var wasm = {};
  if (typeof WebAssembly !== "undefined") {
    for (var i = 0; i < wasmMembers.length; i++) {
      var t = typeof WebAssembly[wasmMembers[i]];
      wasm[wasmMembers[i]] = t === "undefined" ? null : t;
    }
  }

  var dump = {};
  var names = Object.getOwnPropertyNames(globalThis).sort();
  for (var j = 0; j < names.length; j++) {
    dump[names[j]] = probe(names[j]);
  }

  var minCommon = probeList(MIN_COMMON_API);
  var present = 0;
  var missing = [];
  for (var k in minCommon) {
    if (minCommon[k] !== null) present++;
    else missing.push(k);
  }

  var report = {
    minCommonApi: {
      total: MIN_COMMON_API.length,
      present: present,
      missing: missing,
      detail: minCommon,
    },
    webAssembly: wasm,
    extras: probeList(EXTRAS),
    globals: dump,
  };
  console.log("__SURFACE__" + JSON.stringify(report));
})();
