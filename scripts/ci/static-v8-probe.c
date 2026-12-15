#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>

extern bool mcp_js_v8_sandbox_enabled(void);

int main(void) {
    if (!mcp_js_v8_sandbox_enabled()) {
        fputs("Static library has no full V8 sandbox reservation\n", stderr);
        return 1;
    }
    // libc owns memory allocated for the caller by realpath.
    char *directory = realpath(".", NULL);
    if (!directory) return 1;
    free(directory);
    return 0;
}
