package mcp.compose

# Each Compose example selects only the rules it needs, alongside service.rego.
default listener = false
listener if {
    input.caller == "service"
    input.operation == "transport.bind"
    input.metadata.address == "0.0.0.0:3000"
}

default cluster = false
cluster if {
    input.caller == "service"
    input.operation in {
        "cluster_open", "cluster_read", "cluster_scan", "cluster_write", "cluster_flush",
        "cluster_bind", "cluster_accept", "cluster_receive", "cluster_respond", "cluster_rpc",
        "cluster_entropy", "scheduler_reserve", "scheduler_submit", "scheduler_admit",
        "scheduler_cancel", "scheduler_status", "scheduler_read", "scheduler_write",
        "scheduler_flush", "scheduler_open", "scheduler_secret", "scheduler_entropy",
    }
}

default jwks = false
jwks if {
    input.caller == "service"
    input.operation == "identity.jwks"
    input.metadata.origin == "http://127.0.0.1:8080"
}

default oauth = false
oauth if {
    input.operation in {"client_credentials", "refresh_token"}
    input.origin == "http://keycloak:8080"
    lower(input.header) == "authorization"
}

default evaluator = false
evaluator if {
    input.operation == "evaluate"
    input.method == "POST"
    input.url in {
        "http://opa:8181/v1/data/mcp/fetch",
        "http://opa:8181/v1/data/mcp/filesystem",
        "http://opa:8181/v1/data/mcp/modules",
    }
}

default console = false
console if {
    input.operation == "write"
    input.level == 0
}

default runtime = false
runtime if {
    input.operation in {"loadHeap", "saveHeap", "readSession", "appendSession"}
}
