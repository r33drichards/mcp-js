import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { createReadStream, readFileSync, readdirSync, statSync } from 'node:fs';
import { createServer } from 'node:http';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { nativePackages, sdkPackage, tarballManifest } from './packaging.mjs';

const directory = process.argv[2];
assert.ok(directory, 'Usage: node node/scripts/test-npm-packages.mjs <tarball-directory>');
const packages = new Map();
const archives = new Map();
for (const filename of readdirSync(directory).filter(name => name.endsWith('.tgz'))) {
  const archive = join(directory, filename);
  const manifest = tarballManifest(archive);
  assert.ok([sdkPackage, ...Object.values(nativePackages)].includes(manifest.name));
  assert.ok(!packages.has(manifest.name), `Duplicate test package: ${manifest.name}`);
  const bytes = readFileSync(archive);
  packages.set(manifest.name, {
    manifest, filename,
    integrity: 'sha512-' + createHash('sha512').update(bytes).digest('base64'),
    shasum: createHash('sha1').update(bytes).digest('hex'),
  });
  archives.set(`/tarballs/${filename}`, archive);
}
assert.equal(packages.size, 3, 'The registry fixture requires the SDK and both native packages');
const { version } = packages.get(sdkPackage).manifest;
for (const { manifest } of packages.values()) assert.equal(manifest.version, version);

// Serve the exact release archives over a loopback registry. A file install
// cannot exercise npm and Bun's optional dependency metadata selection.
const downloaded = new Set();
const server = createServer((req, res) => {
  const path = decodeURIComponent(req.url);
  const entry = packages.get(path.slice(1));
  if (entry) {
    const { manifest, filename, integrity, shasum } = entry;
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({
      name: manifest.name,
      'dist-tags': { latest: version },
      versions: { [version]: {
        ...manifest, dist: { tarball: `${registry}/tarballs/${filename}`, integrity, shasum },
      } },
    }));
  } else if (archives.has(path)) {
    const archive = archives.get(path);
    downloaded.add(path);
    res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': statSync(archive).size });
    createReadStream(archive).pipe(res);
  } else {
    res.writeHead(404);
    res.end();
  }
});
server.listen(0, '127.0.0.1');
await once(server, 'listening');
const registry = `http://127.0.0.1:${server.address().port}`;
try {
  const test = spawn(process.execPath, [fileURLToPath(new URL('test-package.mjs', import.meta.url)), version], {
    env: { ...process.env, TEST_SDK_REGISTRY: registry, TEST_WITH_BUN: '1' },
    stdio: 'inherit',
  });
  const [code, signal] = await once(test, 'exit');
  assert.equal(code, 0, `Registry consumer failed${signal ? ` with signal ${signal}` : ''}`);
  const libc = process.report.getReport().header.glibcVersionRuntime ? 'glibc' : 'musl';
  const expected = [sdkPackage, nativePackages[libc]].map(name => `/tarballs/${packages.get(name).filename}`);
  assert.deepEqual(downloaded, new Set(expected), 'The consumer should download only the matching engine');
} finally {
  server.closeAllConnections();
  server.close();
}
