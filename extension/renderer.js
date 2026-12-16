(() => {
  'use strict';
  const { t } = MangaLens;
  /** Decoded restoration patches by data URL, least recently prepared first:
      { pixels, ready, holds }. `ready` settles when the decode does; `pixels`
      is set once it succeeds. An entry is held while a result that uses it is
      drawn or edited, and only entries nobody holds are closed to keep the
      cache small. */
  const patches = new Map();
  const PATCH_CACHE = 512;
  function trimPatches() {
    for (const [key, entry] of patches) {
      if (patches.size <= PATCH_CACHE) return;
      if (entry.holds > 0 || !entry.pixels) continue;
      entry.pixels.close();
      patches.delete(key);
    }
  }
  function translationNotice(result, smallText = 0) {
    const warnings = Array.isArray(result?.warnings)
      ? result.warnings.filter(v => typeof v === 'string' && v.trim())
      : [];
    if (result?.restoration && result.restorationEnabled === false)
      warnings.push(t('backgroundRestorationOffEditor'));
    else if (
      result?.restoration
      && !result.restoration.patches?.length
      && result?.regions?.some(r => r.automatic && r.translated?.trim())
    )
      warnings.push(t('backgroundRestorationReturnedNoPatches'));
    else if (
      !result?.restoration
      && result?.operation !== 'ocr'
      && result?.regions?.some(r => r.automatic && r.translated?.trim())
      && !warnings.some(v => /phục hồi nền|background restoration/i.test(v))
    )
      warnings.push(t('noBackgroundRestorationTranslationSits'));
    if (smallText) warnings.push(t('someTextRegionsSmallOpen'));
    return [...new Set(warnings)].join('\n');
  }
  /** Decodes the result's restoration patches, one at a time, and holds them
      until the returned function is called: until then `render` can draw the
      result. The release can be called more than once. The first patch that
      fails ends it, and then nothing stays held. */
  async function prepareResult(result) {
    const held = [];
    let released = false;
    const release = () => {
      if (released) return;
      released = true;
      for (const entry of held) entry.holds--;
      trimPatches();
    };
    try {
      for (const patch of result.restoration?.patches || []) {
        const key = patch.image;
        let entry = patches.get(key);
        if (entry) patches.delete(key);
        else {
          entry = { pixels: null, ready: null, holds: 0 };
          const created = entry;
          // A failed decode leaves the cache, so a later result tries again.
          created.ready = decodeImage(key).then(
            pixels => { created.pixels = pixels; },
            error => {
              if (patches.get(key) === created) patches.delete(key);
              throw error;
            }
          );
          // Its failure is reported to whoever awaits it, not as unhandled.
          created.ready.catch(() => {});
        }
        patches.set(key, entry);
        entry.holds++;
        held.push(entry);
        await entry.ready;
      }
    } catch (error) {
      release();
      throw error;
    }
    trimPatches();
    return release;
  }
  function wrapText(ctx, text, maxWidth) {
    const lines = [];
    for (const paragraph of text.replace(/\r/g, '').split('\n')) {
      let line = '';
      const tokens = paragraph.match(/\S+\s*/gu) || [''];
      for (const token of tokens) {
        if (ctx.measureText(line + token).width <= maxWidth) {
          line += token;
          continue;
        }
        if (line.trim()) {
          lines.push(line.trim());
          line = '';
        }
        if (ctx.measureText(token.trim()).width <= maxWidth) {
          line = token;
          continue;
        }
        // Long unbroken words and languages without spaces still wrap.
        const graphemes = typeof Intl.Segmenter === 'function'
          ? Array.from(
            new Intl.Segmenter(undefined, { granularity: 'grapheme' }).segment(token),
            v => v.segment
          )
          : Array.from(token);
        for (const char of graphemes) {
          if (line && ctx.measureText(line + char).width > maxWidth) {
            lines.push(line.trim());
            line = '';
          }
          line += char;
        }
      }
      lines.push(line.trim());
    }
    return lines;
  }
  const HEADER_MIMES = new Set([
    'image/png',
    'image/apng',
    'image/jpeg',
    'image/jpg',
    'image/pjpeg',
    'image/gif',
    'image/webp',
    'image/bmp',
    'image/x-ms-bmp',
    'image/avif'
  ]);
  const MAX_PIXELS = 40_000_000, MAX_DIM = 16384;
  const ascii4 = (bytes, offset) => String.fromCharCode(
    bytes[offset],
    bytes[offset + 1],
    bytes[offset + 2],
    bytes[offset + 3]
  );
  const withinLimits = (width, height) => width > 0
    && height > 0
    && width <= MAX_DIM
    && height <= MAX_DIM
    && width * height <= MAX_PIXELS;

  function pngSize(bytes, view) {
    if (bytes.length < 29) return null;
    if (bytes[0] !== 0x89 || bytes[1] !== 0x50 || bytes[2] !== 0x4e || bytes[3] !== 0x47
      || bytes[4] !== 0x0d || bytes[5] !== 0x0a || bytes[6] !== 0x1a || bytes[7] !== 0x0a) return null;
    if (view.getUint32(8, false) !== 13 || ascii4(bytes, 12) !== 'IHDR') return null;
    const width = view.getUint32(16, false), height = view.getUint32(20, false);
    return width > 0 && height > 0 ? { width, height } : null;
  }

  function jpegSize(bytes, view) {
    if (bytes.length < 4 || bytes[0] !== 0xff || bytes[1] !== 0xd8) return null;
    let offset = 2;
    while (offset < bytes.length) {
      if (bytes[offset] !== 0xff) return null;
      while (offset < bytes.length && bytes[offset] === 0xff) offset += 1;
      if (offset >= bytes.length) return null;
      const marker = bytes[offset++];
      if (marker === 0x00 || marker === 0xd9 || marker === 0xda) return null;
      if (marker === 0x01 || (marker >= 0xd0 && marker <= 0xd8)) continue;
      if (offset + 2 > bytes.length) return null;
      const segLen = view.getUint16(offset, false);
      if (segLen < 2 || offset + segLen > bytes.length) return null;
      if (marker >= 0xc0 && marker <= 0xcf && marker !== 0xc4 && marker !== 0xc8 && marker !== 0xcc) {
        if (segLen < 7) return null;
        const height = view.getUint16(offset + 3, false), width = view.getUint16(offset + 5, false);
        return width > 0 && height > 0 ? { width, height } : null;
      }
      offset += segLen;
    }
    return null;
  }

  function gifSize(bytes, view) {
    if (bytes.length < 14) return null;
    const sig = ascii4(bytes, 0) + String.fromCharCode(bytes[4], bytes[5]);
    if (sig !== 'GIF87a' && sig !== 'GIF89a') return null;
    const screenW = view.getUint16(6, true), screenH = view.getUint16(8, true);
    if (screenW <= 0 || screenH <= 0) return null;
    let offset = 13;
    if ((bytes[10] & 0x80) !== 0) offset += 3 * (1 << ((bytes[10] & 0x07) + 1));
    if (offset > bytes.length) return null;
    const skipSubBlocks = pos => {
      while (pos < bytes.length) {
        const len = bytes[pos++];
        if (len === 0) return pos;
        pos += len;
      }
      return -1;
    };
    let frames = 0, sawTrailer = false;
    while (offset < bytes.length) {
      const intro = bytes[offset++];
      if (intro === 0x3b) {
        sawTrailer = true;
        break;
      }
      if (intro === 0x2c) {
        if (offset + 9 > bytes.length) return null;
        const left = view.getUint16(offset, true), top = view.getUint16(offset + 2, true);
        const fw = view.getUint16(offset + 4, true), fh = view.getUint16(offset + 6, true);
        const packed = bytes[offset + 8];
        offset += 9;
        if (fw <= 0 || fh <= 0 || left + fw > screenW || top + fh > screenH) return null;
        if ((packed & 0x80) !== 0) offset += 3 * (1 << ((packed & 0x07) + 1));
        offset += 1; // LZW minimum code size
        if (offset > bytes.length) return null;
        offset = skipSubBlocks(offset);
        if (offset < 0) return null;
        frames += 1;
      } else if (intro === 0x21) {
        if (offset >= bytes.length) return null;
        offset += 1; // extension label
        offset = skipSubBlocks(offset);
        if (offset < 0) return null;
      } else {
        return null;
      }
    }
    return frames > 0 && sawTrailer ? { width: screenW, height: screenH } : null;
  }

  function webpSize(bytes, view) {
    if (bytes.length < 20 || ascii4(bytes, 0) !== 'RIFF' || ascii4(bytes, 8) !== 'WEBP') return null;
    const chunk = ascii4(bytes, 12), chunkSize = view.getUint32(16, true);
    if (20 + chunkSize > bytes.length) return null;
    if (chunk === 'VP8 ') {
      if (chunkSize < 10 || bytes.length < 30) return null;
      if ((bytes[20] & 1) !== 0 || bytes[23] !== 0x9d || bytes[24] !== 0x01 || bytes[25] !== 0x2a) return null;
      const width = view.getUint16(26, true) & 0x3fff, height = view.getUint16(28, true) & 0x3fff;
      return width > 0 && height > 0 ? { width, height } : null;
    }
    if (chunk === 'VP8L') {
      if (chunkSize < 5 || bytes.length < 25 || bytes[20] !== 0x2f) return null;
      const packed = view.getUint32(21, true);
      const width = (packed & 0x3fff) + 1, height = ((packed >>> 14) & 0x3fff) + 1;
      return { width, height };
    }
    if (chunk === 'VP8X') {
      if (chunkSize < 10 || bytes.length < 30) return null;
      const width = (bytes[24] | (bytes[25] << 8) | (bytes[26] << 16)) + 1;
      const height = (bytes[27] | (bytes[28] << 8) | (bytes[29] << 16)) + 1;
      return { width, height };
    }
    return null;
  }

  function bmpSize(bytes, view) {
    if (bytes.length < 26 || bytes[0] !== 0x42 || bytes[1] !== 0x4d) return null;
    const dibSize = view.getUint32(14, true);
    if (dibSize === 12) {
      const width = view.getUint16(18, true), height = view.getUint16(20, true);
      return width > 0 && height > 0 ? { width, height } : null;
    }
    if (dibSize >= 40) {
      if (14 + dibSize > bytes.length) return null;
      const width = view.getInt32(18, true), rawHeight = view.getInt32(22, true);
      if (width <= 0 || rawHeight === 0 || rawHeight === -2147483648) return null;
      return { width, height: Math.abs(rawHeight) };
    }
    return null;
  }

  function avifSize(bytes, view) {
    const readBox = (start, end) => {
      if (start + 8 > end) return null;
      let size = view.getUint32(start, false);
      const type = ascii4(bytes, start + 4);
      let headerSize = 8;
      if (size === 1) {
        if (start + 16 > end) return null;
        if (view.getUint32(start + 8, false) !== 0) return null;
        size = view.getUint32(start + 12, false);
        headerSize = 16;
      } else if (size === 0) {
        size = end - start;
      }
      if (size < headerSize || start + size > end) return null;
      return { type, payloadStart: start + headerSize, end: start + size };
    };
    const ftyp = readBox(0, bytes.length);
    if (!ftyp || ftyp.type !== 'ftyp' || ftyp.payloadStart + 8 > ftyp.end) return null;
    let hasAvif = false, hasAvis = false;
    const checkBrand = brand => {
      if (brand === 'avif') hasAvif = true;
      if (brand === 'avis') hasAvis = true;
    };
    checkBrand(ascii4(bytes, ftyp.payloadStart));
    for (let pos = ftyp.payloadStart + 8; pos + 4 <= ftyp.end; pos += 4) checkBrand(ascii4(bytes, pos));
    if (!hasAvif || hasAvis) return null;

    let metaBox = null;
    for (let pos = ftyp.end; pos < bytes.length;) {
      const b = readBox(pos, bytes.length);
      if (!b) return null;
      if (b.type === 'moov') return null; // image sequence
      if (b.type === 'meta' && !metaBox) metaBox = b;
      pos = b.end;
    }
    if (!metaBox || metaBox.payloadStart + 4 > metaBox.end) return null;

    let best = null, overLimit = null;
    for (let pos = metaBox.payloadStart + 4; pos < metaBox.end;) {
      const child = readBox(pos, metaBox.end);
      if (!child) return null;
      if (child.type === 'iinf') {
        if (child.payloadStart + 6 > child.end) return null;
        const ver = bytes[child.payloadStart];
        let ipos = child.payloadStart + (ver === 0 ? 6 : 8);
        if (ipos > child.end) return null;
        while (ipos < child.end) {
          const infe = readBox(ipos, child.end);
          if (!infe) return null;
          if (infe.type === 'infe') {
            if (infe.payloadStart + 1 > infe.end) return null;
            const iv = bytes[infe.payloadStart];
            const typeOffset = iv === 2 ? 8 : iv >= 3 ? 10 : -1;
            if (typeOffset < 0 || infe.payloadStart + typeOffset + 4 > infe.end) return null;
            const itemType = ascii4(bytes, infe.payloadStart + typeOffset);
            if (itemType === 'grid' || itemType === 'tmap') return null;
          }
          ipos = infe.end;
        }
      } else if (child.type === 'iprp') {
        for (let ppos = child.payloadStart; ppos < child.end;) {
          const prop = readBox(ppos, child.end);
          if (!prop) return null;
          if (prop.type === 'ipco') {
            for (let cpos = prop.payloadStart; cpos < prop.end;) {
              const entry = readBox(cpos, prop.end);
              if (!entry) return null;
              if (entry.type === 'ispe') {
                if (entry.payloadStart + 12 > entry.end) return null;
                const width = view.getUint32(entry.payloadStart + 4, false);
                const height = view.getUint32(entry.payloadStart + 8, false);
                if (width <= 0 || height <= 0) return null;
                if (!withinLimits(width, height)) overLimit = { width, height };
                if (!best || width * height > best.width * best.height) best = { width, height };
              }
              cpos = entry.end;
            }
          }
          ppos = prop.end;
        }
      }
      pos = child.end;
    }
    return overLimit || best;
  }

  /** Reads pixel dimensions from the file header of an allowlisted format before
      decoding. Returns { width, height } or null when unsupported or invalid. */
  function imageSize(bytes, mime) {
    if (!(bytes instanceof Uint8Array) || bytes.length < 4) return null;
    const type = typeof mime === 'string' ? mime.split(';')[0].trim().toLowerCase() : '';
    if (type && !HEADER_MIMES.has(type)) return null;
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    if (bytes[0] === 0x89 && bytes[1] === 0x50 && bytes[2] === 0x4e && bytes[3] === 0x47) return pngSize(bytes, view);
    if (bytes[0] === 0xff && bytes[1] === 0xd8) return jpegSize(bytes, view);
    if (bytes[0] === 0x47 && bytes[1] === 0x49 && bytes[2] === 0x46 && bytes[3] === 0x38) return gifSize(bytes, view);
    if (bytes[0] === 0x52 && bytes[1] === 0x49 && bytes[2] === 0x46 && bytes[3] === 0x46) return webpSize(bytes, view);
    if (bytes[0] === 0x42 && bytes[1] === 0x4d) return bmpSize(bytes, view);
    if (bytes.length >= 12 && ascii4(bytes, 4) === 'ftyp') return avifSize(bytes, view);
    return null;
  }

  async function decodeImage(dataUrl) {
    if (
      typeof dataUrl !== 'string'
      || dataUrl.length > 29_000_000
      || !/^data:image\/[a-z0-9.+-]+;base64,/i.test(dataUrl)
    ) throw new Error(t('invalidImageData'));
    const split = dataUrl.indexOf(',');
    const mime = dataUrl.slice(5, dataUrl.indexOf(';')).toLowerCase();
    let binary;
    try { binary = atob(dataUrl.slice(split + 1)); }
    catch { throw new Error(t('invalidImageData')); }
    const bytes = Uint8Array.from(binary, c => c.charCodeAt(0));
    const size = imageSize(bytes, mime);
    if (!size) throw new Error(t('couldNotReadImageDimensions'));
    checkSize(size.width, size.height);
    let bitmap;
    try { bitmap = await createImageBitmap(new Blob([bytes], { type: mime })); }
    catch { throw new Error(t('couldNotDecodeImagePng')); }
    try {
      checkSize(bitmap.width, bitmap.height);
      const matches = (bitmap.width === size.width && bitmap.height === size.height)
        || (bitmap.width === size.height && bitmap.height === size.width);
      if (!matches) throw new Error(t('imageDoesNotMatchIts'));
      return bitmap;
    } catch (error) {
      bitmap.close();
      throw error;
    }
  }
  function checkSize(width, height) {
    if (width * height > MAX_PIXELS || width > MAX_DIM || height > MAX_DIM) throw new Error(t('imageTooLargeMost40'));
  }
  function render(bitmap, regions, options = {}) {
    checkSize(bitmap.width, bitmap.height);
    const canvas = document.createElement('canvas');
    canvas.width = bitmap.width;
    canvas.height = bitmap.height;
    const ctx = canvas.getContext('2d');
    ctx.drawImage(bitmap, 0, 0);
    if (options.restoration && options.restorationEnabled !== false) {
      for (const patch of options.restoration.patches) {
        const pixels = patches.get(patch.image)?.pixels;
        if (!pixels) throw new Error(t('backgroundRestorationLayerHasNot'));
        const [x, y, w, h] = patch.box;
        ctx.drawImage(
          pixels,
          Math.round(x / 1000 * canvas.width),
          Math.round(y / 1000 * canvas.height),
          Math.round(w / 1000 * canvas.width),
          Math.round(h / 1000 * canvas.height)
        );
      }
    }
    let smallText = 0;
    const font = (MangaLens.FONTS[options.fontFamily] || MangaLens.FONTS.sans).css;
    for (const region of regions) {
      if (!region.translated?.trim()) continue;
      const [bx, by, bw, bh] = region.box;
      const x = bx * canvas.width / 1000,
        y = by * canvas.height / 1000,
        w = bw * canvas.width / 1000,
        h = bh * canvas.height / 1000;
      if (![x, y, w, h].every(Number.isFinite) || w <= 0 || h <= 0) throw new Error(t('invalidTextRegion'));
      const pad = Math.max(1, Math.min(w, h) * 0.045),
        innerWidth = Math.max(1, w - 2 * pad),
        innerHeight = Math.max(1, h - 2 * pad);
      let cap = region.sourceFontSize
        ? region.sourceFontSize * canvas.height / 1000 * .85
        : region.automatic
          ? canvas.width * .025
          : 80;
      // Keep ordinary Latin words/names intact in narrow former vertical columns.
      if (region.automatic && /\p{Script=Latin}/u.test(region.translated) && /\s/u.test(region.translated)) {
        ctx.font = `500 1px ${font}`;
        const words = region.translated.split(/\s+/u).filter(word => word.length <= 32);
        const longest = Math.max(1, ...words.map(word => ctx.measureText(word).width));
        cap = Math.min(cap, Math.max(8, innerWidth / longest));
      }
      let low = 1, high = Math.min(80, cap, Math.max(8, h * 0.55)), fontSize = 1, lines = [];
      for (let i = 0; i < 12; i++) {
        const size = (low + high) / 2;
        ctx.font = `500 ${size}px ${font}`;
        const candidate = wrapText(ctx, region.translated, innerWidth);
        if (
          candidate.length * size * 1.22 <= innerHeight
          && candidate.every(line => ctx.measureText(line).width <= innerWidth + 0.5)
        ) {
          fontSize = size;
          lines = candidate;
          low = size;
        } else high = size;
      }
      if (!lines.length) {
        ctx.font = `500 1px ${font}`;
        lines = wrapText(ctx, region.translated, innerWidth);
      }
      if (fontSize < 10) smallText++;
      ctx.save();
      ctx.beginPath();
      ctx.rect(x, y, w, h);
      ctx.clip();
      ctx.fillStyle = /^#[0-9a-f]{6}$/i.test(region.background) ? region.background : '#ffffff';
      if (
        region.paintBackground === true
        || (region.paintBackground === undefined && !region.automatic && !options.restoration)
      ) ctx.fillRect(x, y, w, h);
      ctx.fillStyle = /^#[0-9a-f]{6}$/i.test(region.color) ? region.color : '#171717';
      ctx.font = `500 ${fontSize}px ${font}`;
      ctx.textAlign = 'center';
      ctx.textBaseline = 'middle';
      const lineHeight = fontSize * 1.22, top = y + (h - lines.length * lineHeight) / 2;
      if (region.automatic || options.restoration) {
        ctx.strokeStyle = '#ffffff';
        ctx.lineWidth = Math.max(2, fontSize * .12);
        ctx.lineJoin = 'round';
      }
      lines.forEach((line, index) => {
        const y = top + (index + .5) * lineHeight;
        if (region.automatic || options.restoration) ctx.strokeText(line, x + w / 2, y);
        ctx.fillText(line, x + w / 2, y);
      });
      ctx.restore();
    }
    return { canvas, smallText };
  }
  MangaLens.renderer = {
    wrapText,
    imageSize,
    decodeImage,
    checkSize,
    render,
    prepareResult,
    translationNotice
  };
})();
