// Run inside the packaged mcp service on the CI-only internal Compose network.
import { spawn } from "node:child_process";
import { createSocket } from "node:dgram";
import { once } from "node:events";
import { createServer } from "node:net";

const port = 41239;
const tcp = createServer(socket => {
  socket.setEncoding("utf8");
  let request = "";
  socket.on("data", chunk => {
    request += chunk;
    if (request.includes("\n")) socket.end("tcp:" + request);
  });
});
const udp = createSocket("udp4");
udp.on("message", (packet, peer) => {
  udp.send(Buffer.concat([Buffer.from("udp:"), packet]), peer.port, peer.address);
});

const ready = Promise.all([once(tcp, "listening"), once(udp, "listening")]);
tcp.listen(port, "0.0.0.0");
udp.bind(port, "0.0.0.0");
await ready;

try {
  const client = spawn(process.execPath, ["/opt/unkernel/client.mjs"], {
    stdio: ["pipe", "inherit", "inherit"],
  });
  const exited = once(client, "close");
  client.stdin.end(`
    const vm = await unkernel.createKernel(vmOptions);
    try {
      for (const [protocol, flags] of [["tcp", []], ["udp", ["-u"]]]) {
        const result = await vm.exec("busybox", [
          "nc", ...flags, "-w", "5", "mcp", "${port}"
        ], { input: "from guest\\n" });
        if (result.exitCode !== 0 || result.stdout !== protocol + ":from guest\\n") {
          throw new Error(protocol + " round trip failed: " + JSON.stringify(result));
        }
        console.log(protocol + " round trip passed");
      }
    } finally {
      vm.stop();
      await vm.exited;
    }
  `);
  const [code] = await exited;
  if (code !== 0) throw new Error("The guest network check failed");
} finally {
  udp.close();
  tcp.close();
}
