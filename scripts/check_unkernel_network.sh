# Sourced after the guide has started its networked Compose services. Use the
# same HTTP API and polling function, but a test-only private destination.
cat > compose.check.yaml <<'YAML'
services:
  mcp:
    networks: [default, probe]
  wisp:
    networks: [probe]
    command: ["--self-signed", "--allow-any-origin", "--ws-bind", "0.0.0.0:5001", "--allow-loopback", "--allow-host", "mcp"]
networks:
  probe:
    internal: true
YAML
compose=(docker compose -f compose.yaml -f compose.network.yaml -f compose.check.yaml)
"${compose[@]}" up -d --wait --wait-timeout 120
"${compose[@]}" exec -T -d mcp node -e '
  const tcp = require("node:net").createServer(socket => {
    let request = "";
    socket.setEncoding("utf8").on("data", chunk => {
      request += chunk;
      if (request.includes("\n")) socket.end("tcp:" + request);
    });
  });
  const udp = require("node:dgram").createSocket("udp4");
  udp.on("message", (message, peer) => {
    udp.send("udp:" + message, peer.port, peer.address);
  });
  tcp.listen(41239, "0.0.0.0", () => udp.bind(41239, "0.0.0.0", () => {
    require("node:fs").writeFileSync("/tmp/echo-ready", "");
  }));'
for ((tries = 0; tries < 20; tries++)); do
  if "${compose[@]}" exec -T mcp test -f /tmp/echo-ready; then break; fi
  sleep 1
done
"${compose[@]}" exec -T mcp test -f /tmp/echo-ready

cat > check-network.js <<'JS'
const vm = await unkernel.createKernel(vmOptions);
try {
  for (const [protocol, flags] of [["tcp", []], ["udp", ["-u"]]]) {
    const result = await vm.exec("busybox", ["nc", ...flags, "-w", "5", "mcp", "41239"],
      { input: "from guest\n" });
    if (result.exitCode !== 0 || result.stdout !== protocol + ":from guest\n") {
      throw new Error(protocol + " round trip failed: " + JSON.stringify(result));
    }
    console.log(protocol + " round trip passed");
  }
} finally {
  vm.stop();
  await vm.exited;
}
JS
probe_id=$(curl -fsS -H 'Content-Type: application/javascript' \
  --data-binary @check-network.js "$api/exec" | jq -er .execution_id)
wait_for_run "$probe_id" >/dev/null
output=$(curl -fsS "$api/executions/$probe_id/output" | jq -er .data)
grep -Fx 'tcp round trip passed' <<< "$output"
grep -Fx 'udp round trip passed' <<< "$output"
