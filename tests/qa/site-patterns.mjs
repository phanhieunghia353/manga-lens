// A local test site with one page per way comic sites present their page
// images, for patterns.mjs. Listens on 127.0.0.1 only. Every picture is drawn
// here (a checkerboard), so no comic image is needed.
import http from 'node:http';
import zlib from 'node:zlib';

/** A grey checkerboard PNG of the given size. */
function png(width, height, shade) {
  const rows = [];
  for (let y = 0; y < height; y++) {
    const line = Buffer.alloc(1 + width * 3);
    for (let x = 0; x < width; x++) {
      const ink = (Math.floor(x / 40) + Math.floor(y / 40)) % 2 ? shade : 255 - (y % 255) / 4;
      line[1 + x * 3] = line[2 + x * 3] = line[3 + x * 3] = ink;
    }
    rows.push(line);
  }
  const chunk = (type, data) => {
    const length = Buffer.alloc(4);
    length.writeUInt32BE(data.length);
    const body = Buffer.concat([Buffer.from(type), data]);
    const crc = Buffer.alloc(4);
    crc.writeUInt32BE(zlib.crc32(body));
    return Buffer.concat([length, body, crc]);
  };
  const header = Buffer.alloc(13);
  header.writeUInt32BE(width, 0);
  header.writeUInt32BE(height, 4);
  header[8] = 8;
  header[9] = 2;
  return Buffer.concat([
    Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]),
    chunk('IHDR', header),
    chunk('IDAT', zlib.deflateSync(Buffer.concat(rows), { level: 1 })),
    chunk('IEND', Buffer.alloc(0))
  ]);
}

const images = {
  'page.png': png(640, 900, 90),
  'big.png': png(1280, 1800, 60),
  'slice.png': png(640, 600, 120),
  'tall.png': png(800, 18000, 100),
  'piece.png': png(640, 300, 140)
};
const PLACEHOLDER = 'data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7';
const spacer = '<div style="height:1200px"></div>';
const css = 'body{margin:16px;background:#ddd;font:14px sans-serif} img{display:block}';

/**
 * The pages, and what "translate visible" must take on each: `picked` lists the
 * ids it takes, `skipped` the ids it must leave (hidden or covered). The first
 * id in `picked` gets the hover check: its Translate button must be in view.
 * `other` is the origin of the second server (a different origin, no CORS).
 */
export function pages(other) {
  return {
    // A plain picture: the control.
    plain: { picked: ['t'], html: '<img id="t" src="/img/page.png" style="width:640px">' },
    // An inline link with overflow: hidden around the picture: inline boxes do not clip.
    'inline-link': {
      picked: ['t'],
      html: `<a class="fileThumb" href="/img/big.png" style="overflow:hidden">
        <img id="t" src="/img/page.png" style="display:inline;max-width:100%"></a>`
    },
    // A click swaps the thumbnail for the full-size picture in the same link.
    swap: {
      picked: ['t'],
      skipped: ['thumb'],
      html: `<figure><a class="fileThumb" href="/img/big.png" style="overflow:hidden">
        <img id="thumb" src="/img/page.png" style="display:inline"></a></figure>
        <script>setTimeout(() => {
          const a = document.querySelector('a'), thumb = document.getElementById('thumb');
          thumb.style.display = 'none';
          const full = document.createElement('img');
          full.id = 't'; full.src = '/img/big.png'; full.style.maxWidth = '100%'; full.style.display = 'inline';
          a.append(full);
        }, 800);</script>`
    },
    // A wrapper with display: contents has no box, so it clips nothing.
    contents: {
      picked: ['t'],
      html: '<div style="display:contents;overflow:hidden"><img id="t" src="/img/page.png" style="width:640px"></div>'
    },
    // Lazy loading: the real address waits in data-src until the picture scrolls in.
    lazy: {
      picked: ['t'],
      html: `${spacer}<img id="t" class="lazy" src="${PLACEHOLDER}" data-src="/img/page.png"
        style="width:640px;min-height:20px">
        <script>new IntersectionObserver(es => es.forEach(e => {
          if (e.isIntersecting) e.target.src = e.target.dataset.src;
        })).observe(document.getElementById('t'));</script>`
    },
    // A transparent layer over the picture against saving it: the picture is still seen.
    shield: {
      picked: ['t'],
      html: `<div style="position:relative;width:640px"><img id="t" src="/img/page.png" style="width:640px">
        <div style="position:absolute;inset:0;background:transparent"></div></div>`
    },
    // A long strip cut into slices; each slice in view is taken on its own.
    strip: {
      picked: ['t1', 't2'],
      html: `<div style="width:640px"><img id="t1" src="/img/slice.png"><img id="t2" src="/img/slice.png">
        <img id="t3" src="/img/slice.png"></div>`
    },
    // A picture taller than the renderer's limit: taken (the app then says it is too large).
    tall: { picked: ['t'], html: '<img id="t" src="/img/tall.png" style="width:640px">' },
    // A page drawn on a canvas from shuffled tiles of the same origin.
    canvas: {
      picked: ['t'],
      html: `<canvas id="t" width="640" height="900" style="width:640px"></canvas>
        <script>const i = new Image(); i.onload = () => {
          const c = document.getElementById('t').getContext('2d'), w = 160, h = 225;
          for (let k = 0; k < 16; k++) {
            const s = (k * 7) % 16;
            c.drawImage(i, (s % 4) * w, Math.floor(s / 4) * h, w, h, (k % 4) * w, Math.floor(k / 4) * h, w, h);
          }
        }; i.src = '/img/page.png';</script>`
    },
    // A canvas drawn from another origin without CORS: taken (the browser then refuses to read it).
    'canvas-tainted': {
      picked: ['t'],
      html: `<canvas id="t" width="640" height="900" style="width:640px"></canvas>
        <script>const i = new Image();
          i.onload = () => document.getElementById('t').getContext('2d').drawImage(i, 0, 0);
          i.src = '${other}/img/page.png';</script>`
    },
    // A page put together from pieces, each its own picture.
    pieces: {
      picked: ['p1', 'p2'],
      html: `<div style="position:relative;width:640px;height:900px">
        <img id="p1" src="/img/piece.png" style="position:absolute;left:0;top:0">
        <img id="p2" src="/img/piece.png" style="position:absolute;left:0;top:300px">
        <img id="p3" src="/img/piece.png" style="position:absolute;left:0;top:600px"></div>`
    },
    background: {
      picked: ['t'],
      html: '<div id="t" style="width:640px;height:900px;background:url(/img/page.png) center/cover no-repeat"></div>'
    },
    // A lightbox: the full-size picture over a dark backdrop that covers the thumbnail.
    lightbox: {
      picked: ['t'],
      skipped: ['thumb'],
      html: `<img id="thumb" src="/img/page.png" style="width:200px">
        <div style="position:fixed;inset:0;background:rgba(0,0,0,.85);z-index:1000">
        <img id="t" src="/img/big.png"
          style="position:fixed;left:50%;top:50%;max-height:90vh;transform:translate(-50%,-50%) scale(1.1)"></div>`
    },
    // A reader in a dialog opened with showModal, inside a transformed, clipping box.
    modal: {
      picked: ['t'],
      html: `<div style="transform:translateX(0);overflow:hidden;height:120px">
        <dialog id="d" style="max-height:90vh;overflow:auto;padding:0">
        <img id="t" src="/img/page.png" style="width:600px"></dialog></div>
        <script>document.getElementById('d').showModal();</script>`
    },
    // An absolutely placed picture escapes a static clipping box below its containing block.
    'absolute-escape': {
      picked: ['t'],
      html: `<div style="overflow:hidden;width:50px;height:50px">
        <img id="t" src="/img/page.png" style="position:absolute;left:16px;top:16px;width:640px"></div>`
    },
    iframe: { frame: true, picked: ['t'], html: '<iframe id="frame" src="/inner" style="width:700px;height:950px;border:0"></iframe>' },
    shadow: {
      picked: ['t'],
      html: `<manga-page id="host"></manga-page><script>
        const r = document.getElementById('host').attachShadow({ mode: 'open' });
        r.innerHTML = '<img id="t" src="/img/page.png" style="display:block;width:640px">';</script>`
    },
    picture: {
      picked: ['t'],
      html: `<picture><source srcset="/img/big.png" media="(min-width: 1px)">
        <img id="t" src="/img/page.png" style="width:640px"></picture>`
    },
    objectfit: {
      picked: ['t'],
      html: '<img id="t" src="/img/tall.png" style="width:640px;height:700px;object-fit:contain;background:#000">'
    },
    // A scrolling box clips for real: only the part in it is seen.
    scroller: {
      picked: ['t'],
      html: `<div style="height:500px;width:660px;overflow:auto;border:1px solid #999"><div style="height:200px"></div>
        <img id="t" src="/img/page.png" style="width:640px"></div>`
    },
    // An inline-block link clips for real.
    'inline-block-clip': {
      picked: ['t'],
      html: `<a href="#" style="display:inline-block;overflow:hidden;height:400px">
        <img id="t" src="/img/page.png" style="width:640px"></a>`
    },
    scaled: {
      picked: ['t'],
      html: `<div style="transform:scale(0.6);transform-origin:0 0">
        <img id="t" src="/img/big.png" style="width:900px"></div>`
    },
    zoom: { picked: ['t'], html: '<div style="zoom:0.75"><img id="t" src="/img/big.png" style="width:800px"></div>' },
    // A blurred copy under the page: only the page on top is taken.
    'blur-copy': {
      picked: ['t'],
      skipped: ['blur'],
      html: `<div style="position:relative;width:640px;height:900px">
        <img id="blur" src="/img/page.png" style="position:absolute;inset:0;width:640px;filter:blur(12px)">
        <img id="t" src="/img/page.png" style="position:absolute;inset:0;width:640px"></div>`
    }
  };
}

/** Starts one server; `setOther(origin)` must be called before the pages are asked for. */
export function start() {
  return new Promise(resolve => {
    let list;
    const server = http.createServer((request, response) => {
      const url = new URL(request.url, 'http://x');
      if (url.pathname.startsWith('/img/')) {
        const body = images[url.pathname.slice(5)];
        if (!body) {
          response.writeHead(404);
          return response.end();
        }
        response.writeHead(200, { 'Content-Type': 'image/png', 'Cache-Control': 'max-age=60' });
        return response.end(body);
      }
      const name = url.pathname.slice(1), page = list?.[name];
      const html = name === 'inner'
        ? `<!doctype html><style>${css}</style><img id="t" src="/img/page.png" style="width:640px">`
        : page && `<!doctype html><meta charset="utf-8"><title>${name}</title><style>${css}</style>${page.html}`;
      if (!html) {
        response.writeHead(404);
        return response.end();
      }
      response.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
      response.end(html);
    });
    server.listen(0, '127.0.0.1', () => resolve({
      server,
      setOther(other) { list = pages(other); },
      origin: `http://127.0.0.1:${server.address().port}`
    }));
  });
}
