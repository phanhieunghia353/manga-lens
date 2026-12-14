// Packs square PNG images into one Windows .ico, smallest first:
//   node scripts/make-icon.mjs <target.ico> <png> [<png> ...]
// Windows picks the entry closest to the size it needs, so each size stays sharp.
import { readFile, writeFile, rename, rm } from 'node:fs/promises';

const SIGNATURE = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

function sizeOf(png, file) {
  if (png.length < 24 || !png.subarray(0, 8).equals(SIGNATURE) || png.toString('latin1', 12, 16) !== 'IHDR') throw new Error(`${file}: not a PNG`);
  const width = png.readUInt32BE(16), height = png.readUInt32BE(20);
  if (width !== height || width < 1 || width > 256) throw new Error(`${file}: must be square, 1 to 256 px`);
  return width;
}

const [target, ...sources] = process.argv.slice(2);
if (!target || !sources.length) throw new Error('usage: make-icon.mjs <target.ico> <png> [<png> ...]');
const images = [];
for (const file of sources) {
  const png = await readFile(file), size = sizeOf(png, file);
  if (images.length && size <= images.at(-1).size) throw new Error(`${file}: sizes must go up`);
  images.push({ png, size });
}

const header = Buffer.alloc(6 + 16 * images.length);
header.writeUInt16LE(1, 2);
header.writeUInt16LE(images.length, 4);
let offset = header.length;
images.forEach(({ png, size }, index) => {
  const entry = 6 + 16 * index;
  header[entry] = header[entry + 1] = size % 256; // 256 is stored as 0
  header.writeUInt16LE(1, entry + 4);
  header.writeUInt16LE(32, entry + 6);
  header.writeUInt32LE(png.length, entry + 8);
  header.writeUInt32LE(offset, entry + 12);
  offset += png.length;
});

// Write beside the target and rename, so a failed write never leaves a partial icon.
const temporary = `${target}.partial`;
try {
  await writeFile(temporary, Buffer.concat([header, ...images.map(image => image.png)]));
  await rename(temporary, target);
} finally {
  await rm(temporary, { force: true });
}
