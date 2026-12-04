import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

globalThis.Deno = { core: { ops: {} } };
const source = await readFile(new URL('../server/src/engine/node_compat/process.js', import.meta.url));
const { nextTick } = await import(`data:text/javascript;base64,${source.toString('base64')}`);

const order = [];
const release = globalThis.__mcpV8DeferNextTickDrain();
nextTick((first) => {
    order.push(first);
    nextTick(() => order.push(3));
}, 1);
nextTick(() => order.push(2));
await Promise.resolve();
assert.deepEqual(order, []);
release();
await new Promise(resolve => setImmediate(resolve));
assert.deepEqual(order, [1, 2, 3]);

async function measure(size) {
    let count = 0;
    const increment = () => { count++; };
    const start = performance.now();
    for (let index = 0; index < size; index++) nextTick(increment);
    await Promise.resolve();
    const elapsed = performance.now() - start;
    assert.equal(count, size);
    return elapsed;
}

for (const size of [1000, 10000, 100000]) {
    await measure(size);
    const samples = [];
    for (let iteration = 0; iteration < 5; iteration++) samples.push(await measure(size));
    samples.sort((left, right) => left - right);
    console.log(`${size} callbacks: ${samples[2].toFixed(3)} ms median enqueue + drain`);
}
