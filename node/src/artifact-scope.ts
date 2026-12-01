import { Engine } from "./server.js";
import "./engine-dispose.js";

/** Run one answer with an isolated artifact store and release it on exit. */
export async function withArtifactScope<T>(
  heapMemoryMaxMb: bigint,
  executionTimeoutSecs: bigint,
  run: (engine: ReturnType<typeof Engine.createArtifactScope>) => T | Promise<T>,
): Promise<T> {
  const engine = Engine.createArtifactScope(heapMemoryMaxMb, executionTimeoutSecs);
  try {
    return await run(engine);
  } finally {
    engine.dispose();
  }
}
