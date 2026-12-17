(function (access) {
    function readFileSync(path, options) {
        const enc = typeof options === "string" ? options : options?.encoding;
        if (enc != null && enc !== "utf8" && enc !== "utf-8" && enc !== "buffer") {
            throw new TypeError("Only UTF-8 or binary reads are supported");
        }
        return access("readFile", path, enc === "utf8" || enc === "utf-8");
    }

    function writeFileSync(path, data) {
        if (typeof data !== "string" && !(data instanceof Uint8Array)) {
            throw new TypeError("Expected a string or Uint8Array");
        }
        access("writeFile", path, data);
    }

    function statSync(path) {
        const { directory, size } = access("stat", path, null);
        return { size, isDirectory: () => directory, isFile: () => !directory };
    }

    function mkdirSync(path, options) {
        if (options?.recursive) throw new TypeError("Create one directory at a time");
        access("mkdir", path, null);
    }

    function readdirSync(path) {
        return access("readdir", path, null);
    }

    const promises = {
        readFile: async (path, options) => readFileSync(path, options),
        writeFile: async (path, data) => writeFileSync(path, data),
        stat: async path => statSync(path),
        mkdir: async (path, options) => mkdirSync(path, options),
        readdir: async path => readdirSync(path)
    };
    globalThis.fs = {
        ...promises, promises, readFileSync, writeFileSync, statSync, mkdirSync, readdirSync
    };
})
