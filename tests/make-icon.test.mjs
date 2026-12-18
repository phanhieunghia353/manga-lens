import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
  existsSync,
  mkdtempSync,
  readdirSync,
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
  const dir = mkdtempSync(join(tmpdir(), 'make-icon-test-'));
  try {
    return fn(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function makePngFixture(width, height, { signature = PNG_SIGNATURE, chunkType = 'IHDR', extra = Buffer.alloc(0), iend = PNG_IEND } = {}) {
  const buf = Buffer.alloc(24 + extra.length + iend.length);
  signature.copy(buf, 0);
  buf.writeUInt32BE(13, 8);
  buf.write(chunkType, 12, 4, 'ascii');
  buf.writeUInt32BE(width, 16);
  buf.writeUInt32BE(height, 20);
  extra.copy(buf, 24);
  iend.copy(buf, 24 + extra.length);
  return buf;
}

function runMakeIcon(args) {
  return spawnSync(process.execPath, [scriptPath, ...args], {
    timeout: 30000,
    encoding: 'utf8',
  });
}

test('packs multiple PNG sizes into a little-endian ICO', () => {
  withTempDir((dir) => {
    const sizes = [16, 24, 32, 48, 64, 128, 256];
    const pngs = sizes.map((size, index) => {
      // Vary both content and length per size so slice boundaries are distinguishable.
      const filler = Buffer.alloc(4 + (index % 5), size & 0xff);
      filler[0] = (size >> 8) & 0xff;
      return makePngFixture(size, size, { extra: filler });
    });
    const paths = sizes.map((size, i) => {
      const p = join(dir, `icon-${size}.png`);
      writeFileSync(p, pngs[i]);
      return p;
    });
    const target = join(dir, 'app.ico');

    const res = runMakeIcon([target, ...paths]);
    assert.equal(res.status, 0, res.stderr);

    const ico = readFileSync(target);
    assert.equal(ico.readUInt16LE(0), 0);
    assert.equal(ico.readUInt16LE(2), 1);
    assert.equal(ico.readUInt16LE(4), sizes.length);

    let expectedOffset = 6 + 16 * sizes.length;
    for (let i = 0; i < sizes.length; i += 1) {
      const entry = 6 + i * 16;
      const expectedDim = sizes[i] === 256 ? 0 : sizes[i];
      assert.equal(ico.readUInt8(entry), expectedDim);
      assert.equal(ico.readUInt8(entry + 1), expectedDim);
      assert.equal(ico.readUInt8(entry + 2), 0);
      assert.equal(ico.readUInt8(entry + 3), 0);
      assert.equal(ico.readUInt16LE(entry + 4), 1);
      assert.equal(ico.readUInt16LE(entry + 6), 32);
      assert.equal(ico.readUInt32LE(entry + 8), pngs[i].length);
      assert.equal(ico.readUInt32LE(entry + 12), expectedOffset);
      assert.deepEqual(ico.subarray(expectedOffset, expectedOffset + pngs[i].length), pngs[i]);
      expectedOffset += pngs[i].length;
    }

    assert.equal(ico.length, expectedOffset);
  });
});

test('packs a single PNG', () => {
  withTempDir((dir) => {
    const png = makePngFixture(32, 32, { extra: Buffer.from([1, 2, 3, 4]) });
    const pngPath = join(dir, 'single.png');
    const target = join(dir, 'single.ico');
    writeFileSync(pngPath, png);

    const res = runMakeIcon([target, pngPath]);
    assert.equal(res.status, 0, res.stderr);

    const ico = readFileSync(target);
    assert.equal(ico.readUInt16LE(0), 0);
    assert.equal(ico.readUInt16LE(2), 1);
    assert.equal(ico.readUInt16LE(4), 1);
    assert.equal(ico.readUInt8(6), 32);
    assert.equal(ico.readUInt8(7), 32);
    assert.equal(ico.readUInt32LE(14), png.length);
    assert.equal(ico.readUInt32LE(18), 22);
    assert.equal(ico.length, 22 + png.length);
    assert.deepEqual(ico.subarray(22), png);
  });
});

test('produces byte-identical output across two runs', () => {
  withTempDir((dir) => {
    const sizes = [16, 48, 256];
    const paths = sizes.map((size) => {
      const p = join(dir, `det-${size}.png`);
      writeFileSync(p, makePngFixture(size, size, { extra: Buffer.from([size & 0xff, 0x42]) }));
      return p;
    });
    const out1 = join(dir, 'first.ico');
    const out2 = join(dir, 'second.ico');

    assert.equal(runMakeIcon([out1, ...paths]).status, 0);
    assert.equal(runMakeIcon([out2, ...paths]).status, 0);
    assert.deepEqual(readFileSync(out1), readFileSync(out2));
  });
});

test('rejects invalid inputs without creating the target file', async (t) => {
  await t.test('missing target', () => {
    const res = runMakeIcon([]);
    assert.notEqual(res.status, 0);
  });

  const cases = [
    {
      name: 'no PNG given',
      args: () => [],
    },
    {
      name: 'bad PNG signature',
      args: (dir) => {
        const p = join(dir, 'bad-sig.png');
        writeFileSync(p, makePngFixture(16, 16, { signature: Buffer.from('NOTAPNG!') }));
        return [p];
      },
    },
    {
      name: 'first chunk is not IHDR',
      args: (dir) => {
        const p = join(dir, 'not-ihdr.png');
        writeFileSync(p, makePngFixture(16, 16, { chunkType: 'tEXt' }));
        return [p];
      },
    },
    {
      name: 'missing IEND chunk',
      args: (dir) => {
        const p = join(dir, 'no-iend.png');
        writeFileSync(p, makePngFixture(16, 16, { iend: Buffer.alloc(0) }));
        return [p];
      },
    },
    {
      name: 'non-square dimensions',
      args: (dir) => {
        const p = join(dir, 'rect.png');
        writeFileSync(p, makePngFixture(16, 32));
        return [p];
      },
    },
    {
      name: 'zero size',
      args: (dir) => {
        const p = join(dir, 'zero.png');
        writeFileSync(p, makePngFixture(0, 0));
        return [p];
      },
    },
    {
      name: 'size above 256',
      args: (dir) => {
        const p = join(dir, 'large.png');
        writeFileSync(p, makePngFixture(257, 257));
        return [p];
      },
    },
    {
      name: 'duplicate sizes',
      args: (dir) => {
        const p1 = join(dir, 'a16.png');
        const p2 = join(dir, 'b16.png');
        writeFileSync(p1, makePngFixture(16, 16));
        writeFileSync(p2, makePngFixture(16, 16));
        return [p1, p2];
      },
    },
    {
      name: 'decreasing sizes',
      args: (dir) => {
        const p32 = join(dir, 's32.png');
        const p16 = join(dir, 's16.png');
        writeFileSync(p32, makePngFixture(32, 32));
        writeFileSync(p16, makePngFixture(16, 16));
        return [p32, p16];
      },
    },
    {
      name: 'unreadable PNG file',
      args: (dir) => [join(dir, 'does-not-exist.png')],
    },
  ];

  for (const c of cases) {
    await t.test(c.name, () => {
      withTempDir((dir) => {
        const target = join(dir, 'rejected.ico');
        const res = runMakeIcon([target, ...c.args(dir)]);
        assert.notEqual(res.status, 0);
        assert.equal(existsSync(target), false);
      });
    });
  }
});

test('extension icons match the corresponding brand PNGs byte-for-byte', () => {
  for (const size of [16, 48, 128]) {
    const extBytes = readFileSync(join(repoRoot, 'extension', 'icons', `${size}.png`));
    const brandBytes = readFileSync(join(repoRoot, 'ui-kit', 'brand', `manga-lens-${size}.png`));
    assert.deepEqual(extBytes, brandBytes, `extension/icons/${size}.png differs from ui-kit/brand/manga-lens-${size}.png`);
  }
});

test('every brand PNG has an IHDR matching its filename size', () => {
  const brandDir = join(repoRoot, 'ui-kit', 'brand');
  const files = readdirSync(brandDir)
    .filter((name) => /^manga-lens-\d+\.png$/.test(name))
    .sort();
  assert.ok(files.length > 0, 'Expected manga-lens-<N>.png files in ui-kit/brand');

  for (const file of files) {
    const expectedSize = Number(file.match(/^manga-lens-(\d+)\.png$/)[1]);
    const bytes = readFileSync(join(brandDir, file));
    assert.deepEqual(bytes.subarray(0, 8), PNG_SIGNATURE, `${file} missing PNG signature`);
    assert.equal(bytes.subarray(12, 16).toString('ascii'), 'IHDR', `${file} missing IHDR chunk`);
    assert.equal(bytes.readUInt32BE(16), expectedSize, `${file} width mismatch`);
    assert.equal(bytes.readUInt32BE(20), expectedSize, `${file} height mismatch`);
  }
});

test('build-windows-release.ps1 passes target then all brand PNG sizes to make-icon.mjs', () => {
  const ps1 = readFileSync(join(repoRoot, 'scripts', 'build-windows-release.ps1'), 'utf8');
  const lines = ps1.split(/\r?\n/).filter((line) => line.includes('make-icon.mjs'));
  assert.equal(lines.length, 1, 'Expected exactly one line calling make-icon.mjs');

  const line = lines[0];
  const makeIconPos = line.indexOf('make-icon.mjs');
  const targetPos = line.indexOf('MangaLens.ico', makeIconPos);
  assert.ok(targetPos > makeIconPos, 'Expected MangaLens.ico target after make-icon.mjs');

  let prevPos = targetPos;
  for (const size of [16, 24, 32, 48, 64, 128, 256]) {
    const expectedArg = `ui-kit/brand/manga-lens-${size}.png`;
    const pos = line.indexOf(expectedArg, prevPos);
    assert.ok(pos > prevPos, `Expected ${expectedArg} after previous argument on make-icon.mjs line`);
    prevPos = pos;
  }
});
