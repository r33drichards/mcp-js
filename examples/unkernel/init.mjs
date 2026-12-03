import * as unkernel from "unkernel/web";
import alpine from "./alpine.erofs";

globalThis.unkernel = unkernel;
globalThis.vmOptions = {
  kernel: __wasm_linux,
  memoryMiB: 96,
  distro: new unkernel.BaseDisk({
    size: alpine.length,
    identity: "sha256:2826402c876e22d1ac0fa07d9324eb66273234aaaf8e81b8b8521db517e3c395",
    read: (offset, length) => alpine.subarray(offset, offset + length),
  }),
  net: { kind: "net", backend: { kind: "wisp", servers: "ws://wisp:5001/" } },
};
