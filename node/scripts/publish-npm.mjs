import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import {
  checkNativeTarball, checkTarball, nativeDependencies, nativePackages, sdkPackage,
  tarballFiles, tarballManifest,
} from './packaging.mjs';
import { parseReleaseTag } from './release-tag.mjs';

const [tag, nodeDirectory, clientDirectory] = process.argv.slice(2);
assert.ok(tag && nodeDirectory && clientDirectory,
  'Usage: node node/scripts/publish-npm.mjs <tag> <Node-tarball-directory> <client-tarball-directory>');
const { version, npmTag } = parseReleaseTag(tag);
const registry = 'https://registry.npmjs.org/';
const packages = [
  ...Object.entries(nativePackages).map(([libc, name]) => ({ name, libc, directory: nodeDirectory })),
  { name: '@wholelottahoopla/mcp-js-client', directory: clientDirectory },
  { name: sdkPackage, directory: nodeDirectory },
];

const archives = packages.map(({ name, libc, directory }) => {
  const filename = `${name.slice(1).replace('/', '-')}-${version}.tgz`;
  const archive = join(directory, filename);
  const manifest = tarballManifest(archive);
  const files = tarballFiles(archive);
  assert.equal(manifest.name, name, `Package name mismatch in ${filename}`);
  assert.equal(manifest.version, version, `Package version mismatch in ${filename}`);
  assert.equal(manifest.repository?.url, 'https://github.com/r33drichards/mcp-js');
  if (libc) {
    checkNativeTarball(files);
    assert.deepEqual(manifest.os, ['linux']);
    assert.deepEqual(manifest.cpu, ['x64']);
    assert.deepEqual(manifest.libc, [libc]);
  } else if (name === sdkPackage) {
    checkTarball(files, { standalone: false });
    assert.deepEqual(manifest.libc, ['glibc', 'musl']);
    assert.deepEqual(manifest.optionalDependencies, nativeDependencies(version));
  } else {
    assert.ok(files.some(file => file.path === 'README.md'), `Missing README.md in ${filename}`);
  }
  return { name, archive };
});

// Check every version before publishing. A retry can pick up after an earlier
// package publish if the registry already has the exact artifact with provenance.
const pending = await Promise.all(archives.map(async entry => {
  const versionUrl = new URL(`${entry.name.replace('/', '%2f')}/${version}`, registry);
  const response = await fetch(versionUrl, {
    headers: { 'Cache-Control': 'no-cache' }, signal: AbortSignal.timeout(30000),
  });
  if (response.status === 404) return entry;
  assert.ok(response.ok, `Registry lookup failed for ${entry.name}: ${response.status}`);
  const published = await response.json();
  const integrity = 'sha512-' + createHash('sha512').update(readFileSync(entry.archive)).digest('base64');
  assert.equal(published.dist?.integrity, integrity, `Published bytes differ for ${entry.name}@${version}`);
  assert.ok(published.dist?.attestations?.provenance, `Published provenance missing for ${entry.name}@${version}`);
  console.log(`Already published with matching integrity: ${entry.name}@${version}`);
  return null;
}));

// Publish the engines first so the SDK never advertises an unpublished version.
for (const entry of pending.filter(Boolean)) {
  execFileSync('npm', ['publish', entry.archive, '--access', 'public', '--provenance', '--tag', npmTag],
    { stdio: 'inherit', timeout: 240000 });
}
