package mcp.subprocess

default allow = false




allowed_commands := set()

allow if {
    input.operation == "command_output"
    input.command in allowed_commands
}



allowed_exec_patterns := set()

allow if {
    input.operation == "exec"
    strings.any_prefix_match(input.args[1], allowed_exec_patterns)
}
