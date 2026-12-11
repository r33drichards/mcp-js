import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { lstatSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { checkTarball, packResult, tarballFiles } from './packaging.mjs';
import { parseReleaseTag } from './release-tag.mjs';

const [version, glibcTarball, muslTarball, outputDirectory] = process.argv.slice(2);
assert.ok(version && glibcTarball && muslTarball && outputDirectory,
  'Usage: node node/scripts/package-npm.mjs <version> <glibc.tgz> <musl.tgz> <output-directory>');
parseReleaseTag(`v${version}`);
const stage = mkdtempSync(join(tmpdir(), 'mcp-node-npm-'));
const output = resolve(outputDirectory);

function unpack(tarball, libc) {
  const files = tarballFiles(tarball);
  checkTarball(files);
  const directory = join(stage, libc);
  mkdirSync(directory);
  execFileSync('tar', ['-xzf', tarball, '-C', directory], { timeout: 90000 });
  const root = join(directory, 'package');
  const paths = files.map(file => file.path).sort();
  for (const path of paths) {
    assert.ok(lstatSync(join(root, path)).isFile(), `Expected a regular file in SDK tarball: ${path}`);
  }
  const manifest = JSON.parse(readFileSync(join(root, 'package.json'), 'utf8'));
  assert.equal(manifest.name, '@wholelottahoopla/mcp-js-node');
  assert.equal(manifest.version, version);
  assert.deepEqual(manifest.os, ['linux']);
  assert.deepEqual(manifest.cpu, ['x64']);
  assert.deepEqual(manifest.libc, [libc]);
  return { root, paths, manifest };
}

try {
  const glibc = unpack(glibcTarball, 'glibc');
  const musl = unpack(muslTarball, 'musl');
  assert.deepEqual(glibc.paths, musl.paths, 'SDK tarballs must have the same file list');
  assert.deepEqual(musl.manifest, {
    ...glibc.manifest, libc: ['musl'], description: musl.manifest.description,
  }, 'SDK tarballs must have the same package metadata');
  for (const path of glibc.paths) {
    if (path === 'package.json' || path === 'dist/libserver.so') continue;
    assert.ok(readFileSync(join(glibc.root, path)).equals(readFileSync(join(musl.root, path))),
      `SDK tarballs disagree on ${path}`);
  }
  renameSync(join(musl.root, 'dist/libserver.so'), join(glibc.root, 'dist/libserver-musl.so'));

  const bindingsPath = join(glibc.root, 'dist/server-ffi.js');
  const bindings = readFileSync(bindingsPath, 'utf8');
  const crate = 'crateName: "server",';
  assert.equal(bindings.split(crate).length, 2, 'Expected one generated server library lookup');
  // Match the libc detection used by the pinned @ubjs/node native addon.
  writeFileSync(bindingsPath, bindings.replace(crate,
    'crateName: process.report.getReport().header.glibcVersionRuntime ? "server" : "server-musl",'));
  writeFileSync(join(glibc.root, 'package.json'), JSON.stringify({
    ...glibc.manifest,
    description: 'Native embedded mcp-js engine for Node.js (Linux x64 glibc and musl)',
    libc: ['glibc', 'musl'],
  }, null, 2) + '\n');

  mkdirSync(output, { recursive: true });
  const result = packResult(JSON.parse(execFileSync('npm', [
    'pack', '--ignore-scripts', '--json', '--pack-destination', output,
  ], { cwd: glibc.root, encoding: 'utf8', timeout: 180000 })));
  checkTarball(result.files, true);
  console.log(join(output, result.filename));
} finally {
  rmSync(stage, { recursive: true, force: true });
}
