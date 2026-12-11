import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { cpSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import {
  checkNativeTarball, checkTarball, nativeDependencies, nativePackages, packResult, sdkPackage, tarballFiles,
} from './packaging.mjs';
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
  assert.equal(manifest.name, sdkPackage);
  assert.equal(manifest.version, version);
  assert.deepEqual(manifest.os, ['linux']);
  assert.deepEqual(manifest.cpu, ['x64']);
  assert.deepEqual(manifest.libc, [libc]);
  return { root, paths, manifest };
}

function pack(directory, name) {
  const result = packResult(JSON.parse(execFileSync('npm', [
    'pack', '--ignore-scripts', '--json', '--pack-destination', output,
  ], { cwd: directory, encoding: 'utf8', timeout: 180000 })), name);
  console.log(join(output, result.filename));
  return result.files;
}

function packNative(variant, libc, name) {
  const directory = join(stage, `native-${libc}`);
  mkdirSync(directory);
  cpSync(join(variant.root, 'LICENSE'), join(directory, 'LICENSE'));
  renameSync(join(variant.root, 'dist/libserver.so'), join(directory, 'libserver.so'));
  writeFileSync(join(directory, 'README.md'),
    `# ${name}\n\nLinux x64 ${libc} engine for [${sdkPackage}](https://www.npmjs.com/package/${sdkPackage}).\n`);
  const { license, repository, os, cpu, publishConfig } = variant.manifest;
  writeFileSync(join(directory, 'package.json'), JSON.stringify({
    name, version, description: `Native mcp-js engine for Linux x64 ${libc}`,
    license, repository, os, cpu, libc: [libc], files: ['libserver.so'], publishConfig,
  }, null, 2) + '\n');
  checkNativeTarball(pack(directory, name));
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
  mkdirSync(output, { recursive: true });
  packNative(glibc, 'glibc', nativePackages.glibc);
  packNative(musl, 'musl', nativePackages.musl);

  const bindingsPath = join(glibc.root, 'dist/server-ffi.js');
  const bindings = readFileSync(bindingsPath, 'utf8');
  const caller = 'callerUrl: import.meta.url,';
  assert.equal(bindings.split(caller).length, 2, 'Expected one generated server library lookup');
  // The pinned UniFFI loader appends the Node platform triple to npmPackageBase.
  writeFileSync(bindingsPath, bindings.replace(caller,
    `${caller}\n            npmPackageBase: "${sdkPackage}-",\n            tripleStyle: "node",`));
  writeFileSync(join(glibc.root, 'package.json'), JSON.stringify({
    ...glibc.manifest,
    description: 'Native embedded mcp-js engine for Node.js (Linux x64 glibc and musl)',
    libc: ['glibc', 'musl'],
    optionalDependencies: nativeDependencies(version),
  }, null, 2) + '\n');

  checkTarball(pack(glibc.root, sdkPackage), { standalone: false });
} finally {
  rmSync(stage, { recursive: true, force: true });
}
