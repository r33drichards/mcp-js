package mcp.modules

default allow = false

allow if {
    input.specifier_type == "url"
    input.resolved_url == "http://sdk:8000/unkernel.mjs"
}
