package mcp.fetch

default allow = false

allow if {
    input.method == "GET"
    input.url_parsed.host == "unpkg.com"
}
