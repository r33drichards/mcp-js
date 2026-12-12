# Cluster transport

The built-in HTTP listener now binds only to loopback. For each remote peer,
configure a TLS reverse proxy on the advertised address forwarding to the
local listener. The advertised hostname must match the certificate and peers
must trust the issuing CA. Use literal loopback IPs for local HTTP peers.
Upgrade all peers together and rotate any bearer formerly sent over HTTP.

## Docker Compose

Provide a directory outside the Docker build context with a PEM CA bundle
named `ca.crt` and a matching certificate chain and private key for each
node, named `node1.crt`, `node1.key`, and so on. Each certificate needs the
corresponding DNS name in its subject alternative names. Set
`MCP_JS_RAFT_TLS_DIR` to that directory's absolute path. The nginx sidecars
terminate TLS on port 4443 and forward to port 4000 over loopback. Each
sidecar receives only its own key. Keep the CA signing key offline.

Outside Compose, set `MCP_V8_CLUSTER_CA_FILE` to the PEM bundle for private
deployments. This replaces the built-in trust roots for cluster RPC only.
Without it the client uses the default WebPKI roots.
