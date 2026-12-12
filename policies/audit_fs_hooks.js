// Observer only. Use a separate filesystem policy for the guest and a
// hook_filesystem policy allowing appendFile to LOG for the hook.
// See site-docs/how-to/policies.md for the complete configuration.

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
    // No return value: observe and abstain — the operation proceeds
    // unchanged to the rest of the chain (and the policy, if configured).
}
