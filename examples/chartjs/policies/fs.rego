package mcp.filesystem

default allow = false

allow if {
    startswith(input.path, "/tmp/chart-out/")
}
