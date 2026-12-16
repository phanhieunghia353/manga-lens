(() => {
  'use strict';
  const cache = new WeakMap(), ignored = new WeakSet();
  let seq = 0;
  function backgroundUrl(element) {
    const value = getComputedStyle(element).backgroundImage;
    const match = /url\((?:"([^"]*)"|'([^']*)'|([^)]*))\)/.exec(value);
    if (!match) return '';
    try {
      return new URL(match[1] ?? match[2] ?? match[3], document.baseURI).href;
    } catch {
      return '';
    }
  }
  class ImageSource {
    constructor(element) {
      this.element = element;
      this.id = ++seq;
      this.kind = element instanceof HTMLImageElement
        ? 'image'
        : element instanceof HTMLCanvasElement
          ? 'canvas'
          : 'background';
    }
    get currentSrc() {
      if (this.kind === 'image') return this.element.currentSrc || this.element.src;
      if (this.kind === 'canvas') return `canvas:${this.id}:${this.element.width}x${this.element.height}`;
      return backgroundUrl(this.element);
    }
    get src() {
      return this.currentSrc;
    }
    get valid() {
      return this.kind === 'canvas'
        ? this.element.width > 0 && this.element.height > 0
        : Boolean(this.currentSrc);
    }
    get complete() {
      return this.kind === 'image' ? this.element.complete : this.valid;
    }
    get naturalWidth() {
      return this.kind === 'image'
        ? this.element.naturalWidth
        : this.kind === 'canvas'
          ? this.element.width
          : Math.round(this.element.getBoundingClientRect().width);
    }
    get naturalHeight() {
      return this.kind === 'image'
        ? this.element.naturalHeight
        : this.kind === 'canvas'
          ? this.element.height
          : Math.round(this.element.getBoundingClientRect().height);
    }
    get alt() {
      return this.kind === 'image'
        ? this.element.alt
        : MangaLens.t(this.kind === 'canvas' ? 'imageCanvas' : 'backgroundImage');
    }
    get isConnected() {
      return this.element.isConnected;
    }
    get offsetWidth() {
      return this.element.offsetWidth;
    }
    get offsetHeight() {
      return this.element.offsetHeight;
    }
    get parentElement() {
      return this.element.parentElement;
    }
    get backgroundFit() {
      const size = getComputedStyle(this.element).backgroundSize;
      return size === 'cover' || size === 'contain' ? size : size === '100% 100%' ? 'fill' : 'none';
    }
    get backgroundPosition() {
      return getComputedStyle(this.element).backgroundPosition;
    }
    getBoundingClientRect() {
      return this.element.getBoundingClientRect();
    }
    compareDocumentPosition(other) {
      return this.element.compareDocumentPosition(other.element || other);
    }
    scrollIntoView(options) {
      this.element.scrollIntoView(options);
    }
    pixels() {
      if (this.kind !== 'canvas') return null;
      try {
        return this.element.toDataURL('image/png');
      } catch {
        throw new Error(MangaLens.t('browserDoesNotLetExtension'));
      }
    }
  }
  function of(element) {
    if (element instanceof ImageSource) return element;
    let source = cache.get(element);
    if (!source) {
      source = new ImageSource(element);
      cache.set(element, source);
    }
    return source;
  }
  function scan(root, minWidth, minHeight) {
    const sources = [], roots = [];
    function visit(scope) {
      roots.push(scope);
      for (const element of scope.querySelectorAll('*')) {
        if (ignored.has(element)) continue;
        if (element.shadowRoot) visit(element.shadowRoot);
        if (element instanceof HTMLImageElement || element instanceof HTMLCanvasElement) {
          sources.push(of(element));
          continue;
        }
        if (['SCRIPT', 'STYLE', 'LINK', 'META', 'SVG', 'VIDEO'].includes(element.tagName)) continue;
        const r = element.getBoundingClientRect();
        if (r.width < minWidth || r.height < minHeight) continue;
        if (backgroundUrl(element)) sources.push(of(element));
      }
    }
    visit(root);
    return { sources, roots };
  }
  /** The extension's own overlay host: never scanned as an image source. */
  function ignore(element) {
    ignored.add(element);
  }
  MangaLens.imageSources = { of, scan, ignore };
})();
