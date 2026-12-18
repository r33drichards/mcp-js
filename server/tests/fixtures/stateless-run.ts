const n: number = await Promise.resolve(21);
globalThis.saved = n;
console.log("answer", n * 2);
await new Promise(resolve => setTimeout(resolve, 5));
console.info("done");
