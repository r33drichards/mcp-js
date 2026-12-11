import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';

export const sdkPackage = '@wholelottahoopla/mcp-js-node';
export const nativePackages = {
  glibc: `${sdkPackage}-linux-x64-gnu`,
  musl: `${sdkPackage}-linux-x64-musl`,
};

export function nativeDependencies(version) {
  return Object.fromEntries(Object.values(nativePackages).map(name => [name, version]));
}

export function packResult(json, name = sdkPackage) {
  const result = Array.isArray(json) ? json[0] : json[name];
  assert.ok(result?.filename && Array.isArray(result.files), 'Unrecognized npm pack --json output');
  return result;
}

export function checkElf(bytes) {
  assert.ok(bytes.length >= 64, 'Native library is missing or truncated');
  assert.equal(bytes.subarray(0, 4).toString('hex'), '7f454c46', 'Native library must be ELF');
  assert.equal(bytes[4], 2, 'Native library must be 64-bit');
  assert.equal(bytes[5], 1, 'Native library must be little-endian');
  assert.equal(bytes.readUInt16LE(16), 3, 'Native library must be a shared object');
  assert.equal(bytes.readUInt16LE(18), 62, 'Native library must be x86-64');
}

export function checkDependencies(dynamic, dependencies, libc = 'glibc') {
  assert.ok(libc === 'glibc' || libc === 'musl', `Unsupported libc: ${libc}`);
  assert.doesNotMatch(dynamic, /\((?:RPATH|RUNPATH)\)/, 'Remove build-host RPATH/RUNPATH before packaging');
  assert.doesNotMatch(dynamic, /Shared library: \[[^\]]*\//, 'Absolute/path-based DT_NEEDED is not portable');
  assert.doesNotMatch(dependencies, /not found|\/nix\/store\/|not a dynamic executable|statically linked/i,
    'Native dependencies must resolve outside the Nix store');
  if (libc === 'musl') {
    assert.match(dynamic, /Shared library: \[libc(?:\.musl-x86_64)?\.so(?:\.1)?\]/,
      'Expected a dynamic musl libc dependency');
    assert.doesNotMatch(`${dynamic}\n${dependencies}`, /libc\.so\.6|ld-linux/,
      'The musl package must not depend on glibc');
    assert.match(dependencies, /ld-musl-x86_64\.so\.1|libc(?:\.musl-x86_64)?\.so(?:\.1)?[ \t]/,
      'Expected the Alpine musl loader');
  } else {
    assert.match(dependencies, /libc\.so\.6/, 'Expected Linux glibc dynamic dependency report');
  }
  assert.doesNotMatch(`${dynamic}\n${dependencies}`, /\/nix\/store\/|\/home\/runner\/work\//,
    'Native runtime metadata must not reference the Nix store or CI workspace');
}

export function tarballFiles(tarball) {
  return execFileSync('tar', ['-tzf', tarball], { encoding: 'utf8', timeout: 90000 })
    .trimEnd().split('\n').map(path => {
      assert.ok(path.startsWith('package/'), `Unexpected tarball path: ${path}`);
      return { path: path.slice('package/'.length) };
    });
}

export function tarballManifest(tarball) {
  return JSON.parse(execFileSync('tar', ['-xOf', tarball, 'package/package.json'], {
    encoding: 'utf8', timeout: 90000,
  }));
}

export function checkTarball(files, { standalone = true } = {}) {
  const paths = files.map(f => f.path);
  const required = ['package.json', 'LICENSE', 'README.md', 'dist/index.js', 'dist/index.d.ts'];
  if (standalone) required.push('dist/libserver.so');
  for (const path of required) {
    assert.ok(paths.includes(path), `Tarball missing ${path}`);
  }
  assert.equal(new Set(paths).size, paths.length, 'Duplicate tarball paths');
  assert.ok(paths.every(p => required.includes(p) ||
    /^dist\/[\w-]+\.(?:js|d\.ts)$/.test(p)), 'Unexpected tarball payload');
}

export function checkNativeTarball(files) {
  assert.deepEqual(files.map(f => f.path).sort(), ['LICENSE', 'README.md', 'libserver.so', 'package.json'],
    'Unexpected platform package payload');
}
