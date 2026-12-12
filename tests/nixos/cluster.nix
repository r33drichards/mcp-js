{ pkgs, mcp-js, ... }:

let
  # ── Peer list ─────────────────────────────────────────────────────────

  # Ephemeral credentials for this VM test only.
  testTls = pkgs.runCommand "raft-test-tls" { nativeBuildInputs = [ pkgs.openssl ]; } ''
    mkdir "$out"
    openssl req -x509 -newkey rsa:2048 -nodes -subj /CN=raft-test-ca -days 3650 \
      -addext basicConstraints=critical,CA:TRUE -keyout ca.key -out "$out/ca.crt"
    for node in node1 node2 node3 node4 node5; do
      openssl req -newkey rsa:2048 -nodes -subj "/CN=$node" -keyout "$out/$node.key" -out req.csr
      echo "subjectAltName=DNS:$node" > extensions
      openssl x509 -req -in req.csr -CA "$out/ca.crt" -CAkey ca.key -CAcreateserial \
        -extfile extensions -days 3650 -out "$out/$node.crt"
    done
  '';

  allPeerAddrs = [
    "node1@node1:4443"
    "node2@node2:4443"
    "node3@node3:4443"
    "node4@node4:4443"
    "node5@node5:4443"
  ];

  peersFor =
    nodeId:
    builtins.filter (p: !(pkgs.lib.hasPrefix "${nodeId}@" p)) allPeerAddrs;

  # ── Shared node configuration ─────────────────────────────────────────

  nodeConfig =
    nodeId:
    {
      imports = [ ../../nix/module.nix ];

      services.mcp-js = {
        enable = true;
        package = mcp-js;
        settings = {
          node_id = nodeId;
          http_port = 3000;
          cluster_port = 4000;
          cluster_bind_host = "127.0.0.1";
          advertise_addr = "${nodeId}:4443";
          cluster_token = "vm-only-raft";
          heap_store = "dir";
          heap_dir = "/var/lib/mcp-js";
          session_db_path = "/var/lib/mcp-js/sessions";
          peers = peersFor nodeId;
          heartbeat_interval = 200;
          election_timeout_min = 1000;
          election_timeout_max = 2000;
        };
      };

      systemd.services.mcp-js.environment.MCP_V8_CLUSTER_CA_FILE = "${testTls}/ca.crt";
      services.nginx = {
        enable = true;
        virtualHosts."${nodeId}" = {
          onlySSL = true;
          listen = [ { addr = "0.0.0.0"; port = 4443; ssl = true; } ];
          sslCertificate = "${testTls}/${nodeId}.crt";
          sslCertificateKey = "${testTls}/${nodeId}.key";
          locations."/".proxyPass = "http://127.0.0.1:4000";
          extraConfig = "client_max_body_size 16m;";
        };
      };
      networking.firewall.allowedTCPPorts = [ 4443 ];
    };
in

{
  name = "mcp-js-cluster";

  nodes = {
    node1 = { ... }: nodeConfig "node1";
    node2 = { ... }: nodeConfig "node2";
    node3 = { ... }: nodeConfig "node3";
    node4 = { ... }: nodeConfig "node4";
    node5 = { ... }: nodeConfig "node5";
  };

  testScript = ''
    import json
    import time

    all_nodes = [node1, node2, node3, node4, node5]
    node_names = ["node1", "node2", "node3", "node4", "node5"]

    def get_status(node):
        """Query the Raft status endpoint on a node."""
        raw = node.succeed("curl -sf -H 'Authorization: Bearer vm-only-raft' http://localhost:4000/raft/status")
        return json.loads(raw)

    def find_leader(nodes):
        """Return (node, status) of the current leader, or (None, None)."""
        for n in nodes:
            try:
                st = get_status(n)
                if st["role"] == "Leader":
                    return n, st
            except Exception:
                pass
        return None, None

    def wait_for_leader(nodes, timeout=30):
        """Poll until a leader is elected among the given nodes."""
        for _ in range(timeout):
            leader, status = find_leader(nodes)
            if leader is not None:
                return leader, status
            time.sleep(1)
        raise AssertionError("No leader elected within {} seconds".format(timeout))

    # ── Start the 5-node cluster ────────────────────────────────────────

    with subtest("should start all cluster nodes"):
        for node in all_nodes:
            node.start()
        for node in all_nodes:
            node.wait_for_unit("mcp-js.service")

    # ── Verify leader election ──────────────────────────────────────────

    with subtest("should elect a leader"):
        leader, status = wait_for_leader(all_nodes)
        leader_id = status["node_id"]
        print(f"Leader elected: {leader_id} (term {status['term']})")

    # ── Write data and verify replication ────────────────────────────────

    with subtest("should replicate data to all nodes"):
        leader.succeed(
            "curl -sf -H 'Authorization: Bearer vm-only-raft' -X POST http://localhost:4000/data/put "
            "-H 'Content-Type: application/json' "
            "-d '{\"key\":\"foo\",\"value\":\"Hello cluster\"}'"
        )
        leader.succeed(
            "curl -sf -H 'Authorization: Bearer vm-only-raft' -X POST http://localhost:4000/data/put "
            "-H 'Content-Type: application/json' "
            "-d '{\"key\":\"bar\",\"value\":\"42\"}'"
        )

        # Allow time for replication
        time.sleep(3)

        for i, node in enumerate(all_nodes):
            result = node.succeed("curl -sf -H 'Authorization: Bearer vm-only-raft' http://localhost:4000/data/get/foo")
            data = json.loads(result)
            assert data["value"] == "Hello cluster", \
                f"{node_names[i]}: expected 'Hello cluster', got {data}"

            result2 = node.succeed("curl -sf -H 'Authorization: Bearer vm-only-raft' http://localhost:4000/data/get/bar")
            data2 = json.loads(result2)
            assert data2["value"] == "42", \
                f"{node_names[i]}: expected '42', got {data2}"

    # ── Crash the leader and one random follower ─────────────────────────

    with subtest("should survive leader + follower crash"):
        # Identify the leader index
        leader_idx = None
        for i, node in enumerate(all_nodes):
            st = get_status(node)
            if st["role"] == "Leader":
                leader_idx = i
                break
        assert leader_idx is not None

        # Pick a non-leader node to also crash
        random_idx = (leader_idx + 2) % 5
        print(f"Crashing leader {node_names[leader_idx]} and follower {node_names[random_idx]}")

        all_nodes[leader_idx].crash()
        all_nodes[random_idx].crash()

        surviving = [
            n for i, n in enumerate(all_nodes)
            if i != leader_idx and i != random_idx
        ]
        surviving_names = [
            name for i, name in enumerate(node_names)
            if i != leader_idx and i != random_idx
        ]

        # Wait for a new leader among the 3 surviving nodes
        new_leader, new_status = wait_for_leader(surviving, timeout=30)
        print(f"New leader: {new_status['node_id']} (term {new_status['term']})")

        # Verify NO data was lost
        for i, node in enumerate(surviving):
            result = node.succeed("curl -sf -H 'Authorization: Bearer vm-only-raft' http://localhost:4000/data/get/foo")
            data = json.loads(result)
            assert data["value"] == "Hello cluster", \
                f"{surviving_names[i]}: data lost for key 'foo': {data}"

            result2 = node.succeed("curl -sf -H 'Authorization: Bearer vm-only-raft' http://localhost:4000/data/get/bar")
            data2 = json.loads(result2)
            assert data2["value"] == "42", \
                f"{surviving_names[i]}: data lost for key 'bar': {data2}"

        # Write new data to verify the degraded cluster still works
        new_leader.succeed(
            "curl -sf -H 'Authorization: Bearer vm-only-raft' -X POST http://localhost:4000/data/put "
            "-H 'Content-Type: application/json' "
            "-d '{\"key\":\"after-crash\",\"value\":\"still-works\"}'"
        )
        time.sleep(2)

        for i, node in enumerate(surviving):
            result = node.succeed("curl -sf -H 'Authorization: Bearer vm-only-raft' http://localhost:4000/data/get/after-crash")
            data = json.loads(result)
            assert data["value"] == "still-works", \
                f"{surviving_names[i]}: post-crash write not replicated: {data}"

    # ── Bring crashed nodes back and verify recovery ─────────────────────

    with subtest("should recover when crashed nodes rejoin"):
        all_nodes[leader_idx].start()
        all_nodes[random_idx].start()
        all_nodes[leader_idx].wait_for_unit("mcp-js.service")
        all_nodes[random_idx].wait_for_unit("mcp-js.service")

        # Allow time for the rejoined nodes to catch up
        time.sleep(5)

        # Verify all 5 nodes have consistent data (no deadlock)
        for i, node in enumerate(all_nodes):
            st = get_status(node)
            print(f"{node_names[i]}: role={st['role']}, term={st['term']}, commit={st['commit_index']}")

            result = node.succeed("curl -sf -H 'Authorization: Bearer vm-only-raft' http://localhost:4000/data/get/foo")
            data = json.loads(result)
            assert data["value"] == "Hello cluster", \
                f"{node_names[i]}: data inconsistent after rejoin: {data}"

            result2 = node.succeed("curl -sf -H 'Authorization: Bearer vm-only-raft' http://localhost:4000/data/get/after-crash")
            data2 = json.loads(result2)
            assert data2["value"] == "still-works", \
                f"{node_names[i]}: post-crash data missing after rejoin: {data2}"

        # Verify exactly one leader exists
        leaders = []
        for i, node in enumerate(all_nodes):
            st = get_status(node)
            if st["role"] == "Leader":
                leaders.append(node_names[i])
        assert len(leaders) == 1, f"Expected 1 leader, found {len(leaders)}: {leaders}"
  '';
}
