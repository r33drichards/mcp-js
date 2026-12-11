globalThis.self = globalThis;

globalThis.GLOBAL = {
  isWindow: function () { return false; },
  isWorker: function () { return false; },
  isShadowRealm: function () { return false; },
};

(function () {
  var path = globalThis.__WPT_TEST_PATH__ || "/unknown.any.js";
  var href = "http://web-platform.test:8000" + path;
  globalThis.location = {
    href: href,
    pathname: path,
    search: "",
    hash: "",
    toString: function () { return href; },
  };
})();

(function () {
  var resources = globalThis.__WPT_RESOURCES__ || {};
  var assets = globalThis.__WPT_ASSETS__ || {};
  if (Object.keys(resources).length === 0 && Object.keys(assets).length === 0) return;
  var realFetch = globalThis.fetch;
  function embeddedResponse(text) {
    return Promise.resolve({
      ok: true,
      status: 200,
      json: function () { return Promise.resolve(JSON.parse(text)); },
      text: function () { return Promise.resolve(text); },
      bytes: function () { return Promise.resolve(new TextEncoder().encode(text)); },
      arrayBuffer: function () {
        return Promise.resolve(new TextEncoder().encode(text).buffer);
      },
    });
  }
  function resolveKey(key) {
    if (key.indexOf("../") !== 0 && key.indexOf("./") !== 0) return key;
    var base = String(globalThis.location.pathname).split("/").slice(0, -1);
    var parts = key.split("/");
    for (var i = 0; i < parts.length; i++) {
      if (parts[i] === "..") base.pop();
      else if (parts[i] !== ".") base.push(parts[i]);
    }
    return base.join("/");
  }
  var LARGE_ASSET = "/media/test-av-384k-44100Hz-1ch-320x240-30fps-10kfr.webm";
  function largeAssetBytes() {
    var out = new Uint8Array(1 << 20);
    for (var i = 0; i < out.length; i++) {
      out[i] = (i >> 6) & 0xff;
    }
    return out;
  }
  globalThis.fetch = function fetch(input, init) {
    var key = String(input);
    if (Object.prototype.hasOwnProperty.call(resources, key)) {
      return embeddedResponse(resources[key]);
    }
    var resolved = resolveKey(key);
    if (Object.prototype.hasOwnProperty.call(assets, resolved)) {
      return embeddedResponse(assets[resolved]);
    }
    if (resolved === LARGE_ASSET) {
      var bytes = largeAssetBytes();
      return Promise.resolve({
        ok: true,
        status: 200,
        bytes: function () { return Promise.resolve(bytes.slice(0)); },
        arrayBuffer: function () { return Promise.resolve(bytes.slice(0).buffer); },
        text: function () { return Promise.resolve(new TextDecoder().decode(bytes)); },
        json: function () { return Promise.reject(new TypeError("not json")); },
      });
    }
    if (typeof realFetch === "function") {
      return realFetch.apply(this, arguments);
    }
    return Promise.reject(new TypeError("fetch is not available"));
  };
})();
