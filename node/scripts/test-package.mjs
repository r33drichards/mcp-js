import assert from 'node:assert/strict';
import { mkdtempSync, writeFileSync, readFileSync, cpSync, rmSync, renameSync, existsSync, mkdirSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { execFileSync } from 'node:child_process';
import {
  checkDependencies, checkElf, checkTarball, nativeDependencies, nativePackages,
  packResult, sdkPackage, tarballFiles,
} from './packaging.mjs';
const root = fileURLToPath(new URL('..', import.meta.url));
const temp = mkdtempSync(join(tmpdir(), 'mcp-node-consumer-'));
const registry = process.env.TEST_SDK_REGISTRY;
const run = (cmd, args, cwd = temp) => execFileSync(cmd, args, {
  cwd, encoding: 'utf8', timeout: 180000,
  env: {
    ...process.env, MCP_JS_TRUSTED_IN_PROCESS: '1', NODE_PATH: '', NODE_OPTIONS: '', LD_LIBRARY_PATH: '', LD_PRELOAD: '',
    ...(registry && { npm_config_cache: join(temp, 'npm-cache'), BUN_INSTALL_CACHE_DIR: join(temp, 'bun-cache') }),
  },
});

function writeConsumer(directory, dependency) {
  writeFileSync(join(directory, 'package.json'), JSON.stringify({
    private: true, type: 'module', dependencies: { [sdkPackage]: dependency },
  }));
  if (registry) {
    writeFileSync(join(directory, '.npmrc'), `@wholelottahoopla:registry=${registry}\n`);
  }
}

function platformLibrary(installed, version, libc, license) {
  const requireFromSdk = createRequire(join(installed, 'package.json'));
  const libraryManifest = requireFromSdk.resolve(`${nativePackages[libc]}/package.json`);
  const manifest = JSON.parse(readFileSync(libraryManifest, 'utf8'));
  assert.equal(manifest.version, version, 'Installed engine matches the SDK version');
  assert.deepEqual(manifest.libc, [libc], 'Installed engine matches the host libc');
  const otherLibc = libc === 'musl' ? 'glibc' : 'musl';
  assert.throws(() => requireFromSdk.resolve(`${nativePackages[otherLibc]}/package.json`),
    { code: 'MODULE_NOT_FOUND' }, 'The other libc package should be skipped');
  const directory = dirname(libraryManifest);
  assert.equal(readFileSync(join(directory, 'LICENSE'), 'utf8'), license, 'Installed engine license differs');
  return join(directory, 'libserver.so');
}

try {
  let dependency;
  if (registry) {
    dependency = process.argv[2];
    assert.ok(dependency, 'Specify the SDK version to install from the test registry');
  } else if (process.argv[2]) {
    const tarball = resolve(process.argv[2]);
    checkTarball(tarballFiles(tarball));
    dependency = `file:${tarball}`;
  } else {
    const result = packResult(JSON.parse(run('npm', ['pack', '--json', '--pack-destination', temp], root)));
    checkTarball(result.files);
    dependency = `file:${join(temp, result.filename)}`;
  }
  writeConsumer(temp, dependency);
  run('npm', ['install', '--ignore-scripts', '--no-audit', '--no-fund']);
  const installed = join(temp, 'node_modules', sdkPackage);
  const expectedLibc = registry ? ['glibc', 'musl'] :
    JSON.parse(readFileSync(join(root, 'package.json'), 'utf8')).libc;
  const manifest = JSON.parse(readFileSync(join(installed, 'package.json'), 'utf8'));
  assert.deepEqual(manifest.libc, expectedLibc, 'Installed SDK targets the expected libc');
  const license = readFileSync(join(root, '../LICENSE'), 'utf8');
  assert.equal(readFileSync(join(installed, 'LICENSE'), 'utf8'), license, 'Installed SDK license differs');
  const libc = registry && !process.report.getReport().header.glibcVersionRuntime ? 'musl' : expectedLibc[0];
  if (registry) {
    assert.equal(manifest.version, dependency);
    assert.deepEqual(manifest.optionalDependencies, nativeDependencies(dependency));
  }
  const installedLibrary = registry ? platformLibrary(installed, dependency, libc, license) :
    join(installed, 'dist', 'libserver.so');
  checkElf(readFileSync(installedLibrary));
  checkDependencies(run('readelf', ['-d', installedLibrary]), run('ldd', [installedLibrary]), libc);
  cpSync(join(root, 'tests/consumer.mjs'), join(temp, 'consumer.mjs'));
  writeFileSync(join(temp, 'consumer.ts'), `
import { Engine, ToolRuntimeBuilder } from "@wholelottahoopla/mcp-js-node";
const engine = Engine.createStateless(64n, 1n);
engine.callTool("run_js", "{}", undefined, undefined);
const runtime = new ToolRuntimeBuilder(engine).server("host").build();
await runtime.runJs("console.log(42)");
engine.dispose();
`);
  run(process.execPath, [join(root, 'node_modules/typescript/bin/tsc'), '--noEmit', '--strict', '--skipLibCheck', '--target', 'ES2022', '--module', 'NodeNext', '--moduleResolution', 'NodeNext', 'consumer.ts']);
  // Hide source outputs: loading must use only the installed tarball, not the checkout.
  const hidden = [];
  const backup = mkdtempSync(join(root, '.package-test-'));
  try {
    for (const directory of ['generated', 'dist']) {
      const source = join(root, directory);
      const destination = join(backup, directory);
      if (existsSync(source)) { renameSync(source, destination); hidden.push([source, destination]); }
    }
    console.log(run(process.execPath, ['consumer.mjs']));
    if (process.env.TEST_WITH_BUN === '1') {
      const bunConsumer = join(temp, 'bun-consumer');
      mkdirSync(bunConsumer);
      writeConsumer(bunConsumer, dependency);
      cpSync(join(temp, 'consumer.mjs'), join(bunConsumer, 'consumer.mjs'));
      run('bun', ['install', '--ignore-scripts'], bunConsumer);
      if (registry) platformLibrary(join(bunConsumer, 'node_modules', sdkPackage), dependency, libc, license);
      console.log(run('bun', ['consumer.mjs'], bunConsumer));
    }
  } finally {
    for (const [source, destination] of hidden.reverse()) renameSync(destination, source);
    // Keep backups if restoration fails rather than deleting checkout outputs.
    rmSync(backup, { recursive: true });
  }
} finally {
  rmSync(temp, { recursive: true, force: true });
}
