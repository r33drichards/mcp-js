// The build-time startup snapshot and live isolates must use the same V8 flags.
pub(super) fn configure() {
    // Snapshot creators and live isolates share V8's read-only heap. Keep
    // it sealed when producing a custom snapshot alongside live executions.
    deno_core::v8::V8::set_flags_from_string("--js-defer-import-eval --no-extensible-ro-snapshot");
}
