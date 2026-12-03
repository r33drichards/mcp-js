package mcp.filesystem

default allow = false

allow if {
    input.operation == "mkdir"
    input.path == "/work"
}

allow if {
    input.operation in {"readFile", "writeFile"}
    input.path == "/work/guest.snap"
}
