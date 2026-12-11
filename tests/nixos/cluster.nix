{ pkgs, mcp-js, ... }:

let

  allPeerAddrs = [
    "node1@node1:4000"
    "node2@node2:4000"
    "node3@node3:4000"
    "node4@node4:4000"
    "node5@node5:4000"
  ];

  peersFor =
    nodeId:
    builtins.filter (p: !(pkgs.lib.hasPrefix "${nodeId}@" p)) allPeerAddrs;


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
          cluster_bind_host = "0.0.0.0";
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

      networking.firewall.allowedTCPPorts = [ 4000 ];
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


    with subtest("should start all cluster nodes"):
        for node in all_nodes:
            node.start()
        for node in all_nodes:
            node.wait_for_unit("mcp-js.service")


    with subtest("should elect a leader"):
        leader, status = wait_for_leader(all_nodes)
        leader_id = status["node_id"]
        print(f"Leader elected: {leader_id} (term {status['term']})")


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


    with subtest("should survive leader + follower crash"):
        leader_idx = None
        for i, node in enumerate(all_nodes):
            st = get_status(node)
            if st["role"] == "Leader":
                leader_idx = i
                break
        assert leader_idx is not None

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

        new_leader, new_status = wait_for_leader(surviving, timeout=30)
        print(f"New leader: {new_status['node_id']} (term {new_status['term']})")

        for i, node in enumerate(surviving):
            result = node.succeed("curl -sf -H 'Authorization: Bearer vm-only-raft' http://localhost:4000/data/get/foo")
            data = json.loads(result)
            assert data["value"] == "Hello cluster", \
                f"{surviving_names[i]}: data lost for key 'foo': {data}"

            result2 = node.succeed("curl -sf -H 'Authorization: Bearer vm-only-raft' http://localhost:4000/data/get/bar")
            data2 = json.loads(result2)
            assert data2["value"] == "42", \
                f"{surviving_names[i]}: data lost for key 'bar': {data2}"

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


    with subtest("should recover when crashed nodes rejoin"):
        all_nodes[leader_idx].start()
        all_nodes[random_idx].start()
        all_nodes[leader_idx].wait_for_unit("mcp-js.service")
        all_nodes[random_idx].wait_for_unit("mcp-js.service")

        time.sleep(5)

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

        leaders = []
        for i, node in enumerate(all_nodes):
            st = get_status(node)
            if st["role"] == "Leader":
                leaders.append(node_names[i])
        assert len(leaders) == 1, f"Expected 1 leader, found {len(leaders)}: {leaders}"
  '';
}
