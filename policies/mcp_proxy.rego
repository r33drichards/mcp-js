package mcp.proxy

# Example caller policy for one local stdio client. The host also grants
# mcp.proxy for the listed methods and transport access to the east source.
default allow = false

local_reader if {
    input.caller.transport == "stdio"
    input.surface == "mcp"
    input.server == "east"
}

# A list requires a page decision and a decision for each returned item.
allow if {
    local_reader
    input.operation in {"resources/list", "skills/list"}
    not input.uri
}

allow if {
    local_reader
    input.operation in {"resources/list", "resources/read"}
    input.uri in {
        "docs://readme",
        "skill://review/SKILL.md",
        "skill://review/references/checklist.md",
    }
}

allow if {
    local_reader
    input.operation in {"skills/list", "skills/get"}
    input.uri == "skill://review/SKILL.md"
}
