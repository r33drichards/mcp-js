package mcp.service

# Development example for stdio or an IPv4 loopback HTTP/SSE server.
# Explicitly scope the listener and the storage backends. This example
# assumes the operator controls the selected local directories and binary.
# Guest operations require their own independent grants.
default allow = false

allow if {
    input.caller == "service"
    input.operation == "transport.resolve"
    input.metadata.host == "127.0.0.1"
}

allow if {
    input.caller == "service"
    input.operation == "transport.bind"
    startswith(input.metadata.address, "127.0.0.1:")
}

allow if {
    input.caller == "service"
    input.operation in {
        "transport.accept", "transport.read", "transport.write", "transport.flush",
        "transport.close", "transport.request", "transport.respond",
        "diagnostics.log", "diagnostics.status",
        "runtime.environment", "runtime.executable", "runtime.signal", "runtime.entropy",
        "worker_prepare", "worker_launch", "worker_request", "worker_response",
        "worker_read", "worker_write",
        "execution.register", "execution.read", "execution.persist", "execution.list",
        "execution.retention", "execution.evict", "execution.collect",
        "console.persist", "console.read", "artifact.open", "artifact.grants",
        "ownerRead", "ownerClaim", "ownerFlush",
        "session.append", "session.list", "session.read", "session.flush", "session.retention",
    }
}

allow if {
    input.caller == "service"
    input.metadata.backend in {"file", "cache", "sled", "sqlite"}
    input.operation in {
        "storageOpen", "blobRead", "blobWrite", "blobDelete", "blobList", "blobScope",
        "blobCollect", "blobLease", "metadataGet", "metadataPut", "metadataDelete",
        "metadataScan", "metadataCompareAndSwap", "metadataGenerateId", "metadataTreeNames",
        "metadataFlush",
    }
}

# The CLI runs guest code in a child connected over a dedicated MCP channel.
allow if {
    input.caller == "service"
    input.metadata.server == "execution-worker"
    input.operation in {"mcp.discover", "mcp.send", "mcp.receive", "mcp.call"}
}

allow if {
    input.caller == "service"
    input.operation == "mcp.connect"
    input.metadata.server == "execution-worker"
    input.metadata.transport == "stdio"
}
