package mcp.tools

default allow = false




allowed_tools := set()

allow if {"server": input.server, "tool": input.tool} in allowed_tools

allow if {"server": input.server, "tool": "*"} in allowed_tools
