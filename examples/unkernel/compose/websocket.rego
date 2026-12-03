package mcp.websocket

default allow = false

allow if {
    input.url == "ws://wisp:5001/"
}
