package mcp.modules

default allow = false

allow if {
    input.specifier_type == "url"
    input.resolved_url == "http://127.0.0.1:8000/unkernel.mjs"
}
