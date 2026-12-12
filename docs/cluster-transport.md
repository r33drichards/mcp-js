# Cluster transport

The built-in HTTP listener now binds only to loopback. For each remote peer,
configure a TLS reverse proxy on the advertised address forwarding to the
local listener. The advertised hostname must match the certificate and peers
must trust the issuing CA. Use literal loopback IPs for local HTTP peers.
Upgrade all peers together and rotate any bearer formerly sent over HTTP.
