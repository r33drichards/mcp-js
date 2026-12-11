const LOG = "/var/log/mcp-js/fs-audit.log";
const WRITE_OPS = new Set([
    "writeFile", "appendFile", "mkdir", "remove", "rename", "copyFile",
    "symlink", "truncate", "chmod", "utimes",
]);

async function pre(input) {
    if (WRITE_OPS.has(input.operation)) {
        const dest = input.destination ? " -> " + input.destination : "";
        await fs.appendFile(
            LOG,
            new Date().toISOString() + " " + input.operation + " " + input.path + dest + "\n"
        );
    }
}
