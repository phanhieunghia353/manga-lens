import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const repoRoot = resolve(fileURLToPath(new URL('..', import.meta.url)));
const scriptPath = join(repoRoot, 'scripts', 'make-icon.mjs');
const PNG_SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
const PNG_IEND = Buffer.from([0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82]);

function withTempDir(fn) {
  const dir = mkdtempSync(join(tmpdir(), 'make-icon-temp-test-'));
  try {
    return fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function makePngFixture(width, height, extra = Buffer.alloc(0)) {
  const buf = Buffer.alloc(24 + extra.length + PNG_IEND.length);
  PNG_SIGNATURE.copy(buf, 0);
  buf.writeUInt32BE(13, 8);
  buf.write('IHDR', 12, 4, 'ascii');
  buf.writeUInt32BE(width, 16);
  buf.writeUInt32BE(height, 20);
  extra.copy(buf, 24);
  PNG_IEND.copy(buf, 24 + extra.length);
  return buf;
}

function runMakeIcon(args) {
  return spawnSync(process.execPath, [scriptPath, ...args], {
    timeout: 30000,
    encoding: 'utf8',
  });
}

test('refuses to overwrite an existing .partial file', () => {
  withTempDir((dir) => {
    const pngPath = join(dir, 'icon-16.png');
    writeFileSync(pngPath, makePngFixture(16, 16, Buffer.from([1, 2, 3, 4])));
    const target = join(dir, 'app.ico');
    const partial = `${target}.partial`;
    const sentinel = Buffer.from('existing-partial-bytes');
    writeFileSync(partial, sentinel);

    const res = runMakeIcon([target, pngPath]);
    assert.notEqual(res.status, 0);
    assert.equal(existsSync(target), false);
    assert.equal(existsSync(partial), true);
    assert.deepEqual(readFileSync(partial), sentinel);
  });
});

test('leaves no .partial file after a normal run', () => {
  withTempDir((dir) => {
    const pngPath = join(dir, 'icon-16.png');
    writeFileSync(pngPath, makePngFixture(16, 16, Buffer.from([1, 2, 3, 4])));
    const target = join(dir, 'app.ico');
    const partial = `${target}.partial`;

    const res = runMakeIcon([target, pngPath]);
    assert.equal(res.status, 0, res.stderr);
    assert.equal(existsSync(target), true);
    assert.equal(existsSync(partial), false);
  });
});

test('removes .partial when renaming to target fails', () => {
  withTempDir((dir) => {
    const pngPath = join(dir, 'icon-16.png');
    writeFileSync(pngPath, makePngFixture(16, 16, Buffer.from([1, 2, 3, 4])));
    const target = join(dir, 'app.ico');
    const partial = `${target}.partial`;
    mkdirSync(target);
    writeFileSync(join(target, 'keep.txt'), 'non-empty');

    const res = runMakeIcon([target, pngPath]);
    assert.notEqual(res.status, 0);
    assert.equal(existsSync(partial), false);
  });
});
