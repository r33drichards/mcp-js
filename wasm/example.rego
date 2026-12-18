package mcp.wasi

# Run small scripts and return text files. Only allow reads under /data/public.
default allow := false

allow if { input.capability in {"list_executions", "get_execution", "get_execution_output"} }

allow if {
    input.capability == "run_js"
    input.code_bytes <= 16384
}

allow if {
    input.capability == "module"
    input.specifier in {"node:assert", "node:util", "node:buffer"}
}

allow if {
    input.capability == "artifact"
    input.operation == "write"
    startswith(input.mime, "text/")
}

allow if {
    input.capability == "artifact"
    input.operation in {"list", "meta", "read"}
}

allow if {
    input.capability == "filesystem"
    input.operation == "readFile"
    startswith(input.path, "/data/public/")
}
