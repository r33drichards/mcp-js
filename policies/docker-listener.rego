package mcp.docker

# Packaged-image listener grant, selected alongside service.rego by
# docker/policies.json (baked into the image at /etc/mcp-v8/).
#
# service.rego is the loopback/stdio development profile; it only allows
# binding 127.0.0.1. The packaged image instead serves HTTP on $PORT
# (default 8080) bound to all interfaces, because publishing a container
# port is already the decision to serve a network -- the same rationale as
# the image's MCP_V8_ALLOWED_HOSTS=* default. The port stays variable so
# hosted platforms that inject their own $PORT keep working; narrow this to
# an exact address (see policies/compose.rego) by mounting your own
# /etc/mcp-v8/policies.json when the listener must be pinned.
# Guest operations still require their own independent grants.
default allow = false

allow if {
    input.caller == "service"
    input.operation == "transport.bind"
    startswith(input.metadata.address, "0.0.0.0:")
}

# Dual-stack IPv6 listener (MCP_V8_BIND_HOST=::), e.g. Railway private
# networking.
allow if {
    input.caller == "service"
    input.operation == "transport.bind"
    startswith(input.metadata.address, "[::]:")
}
