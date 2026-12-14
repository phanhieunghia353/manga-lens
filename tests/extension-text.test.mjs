import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile, readdir } from 'node:fs/promises';
import vm from 'node:vm';

const extFile = file => readFile(new URL(`../extension/${file}`, import.meta.url), 'utf8');
const rootFile = file => readFile(new URL(`../${file}`, import.meta.url), 'utf8');

const VIETNAMESE = /[\u00c0-\u00d6\u00d8-\u00f6\u00f8-\u1ef9]/;
const HTML_PAGES = ['popup.html', 'options.html', 'welcome.html'];
const VOID_TAGS = new Set([
  'area', 'base', 'br', 'col', 'embed', 'hr', 'img', 'input',
  'link', 'meta', 'param', 'source', 'track', 'wbr'
]);
const REGEX_PREV_KEYWORDS = new Set([
  'return', 'throw', 'case', 'typeof', 'void', 'delete',
  'in', 'instanceof', 'new', 'else', 'do', 'yield', 'await'
]);

const placeholders = text => [...text.matchAll(/\{(\w+)\}/g)].map(match => match[1]).sort();

async function extensionJsFiles() {
  const entries = await readdir(new URL('../extension/', import.meta.url), { withFileTypes: true });
  return entries.filter(entry => entry.isFile() && entry.name.endsWith('.js')).map(entry => entry.name).sort();
}

async function readExtOrFail(file, invariant) {
  try {
    return await extFile(file);
  } catch (error) {
    assert.fail(`${invariant}: cannot read extension/${file} (${error.code || error.message})`);
  }
}

async function loadCatalog(langs = ['vi', 'en'], label = 'catalog') {
  const context = vm.createContext({});
  for (const lang of langs) {
    vm.runInContext(await readExtOrFail(`text/${lang}.js`, label), context);
  }
  return context.MangaLensTexts;
}

async function loadShared(langs = ['vi', 'en'], label = 'shared') {
  const context = vm.createContext({ URL, Intl });
  for (const lang of langs) {
    vm.runInContext(await readExtOrFail(`text/${lang}.js`, label), context);
  }
  vm.runInContext(await extFile('common.js'), context);
  vm.runInContext(await extFile('renderer.js'), context);
  return context.MangaLens;
}

/** Scans JS source ignoring comments, tracking string/template literals and t() calls. */
function scanJs(code) {
  const literals = [];
  const tCalls = [];
  const templateStack = [];
  let i = 0;
  let line = 1;
  let lastToken = 'start';
  let prevIdent = '';
  let lastDot = false;

  const isIdentStart = ch => /[A-Za-z_$]/.test(ch);
  const isIdentPart = ch => /[A-Za-z0-9_$]/.test(ch);

  const readQuoted = quote => {
    const startLine = line;
    i += 1;
    let value = '';
    while (i < code.length) {
      const ch = code[i];
      if (ch === '\\') {
        value += ch + (code[i + 1] ?? '');
        if (code[i + 1] === '\n') line += 1;
        i += 2;
        continue;
      }
      if (ch === quote) {
        i += 1;
        literals.push({ value, line: startLine });
        return;
      }
      if (ch === '\n') line += 1;
      value += ch;
      i += 1;
    }
  };

  const readTemplateText = () => {
    const startLine = line;
    let value = '';
    while (i < code.length) {
      const ch = code[i];
      if (ch === '\\') {
        value += ch + (code[i + 1] ?? '');
        if (code[i + 1] === '\n') line += 1;
        i += 2;
        continue;
      }
      if (ch === '`') {
        i += 1;
        literals.push({ value, line: startLine });
        templateStack.pop();
        lastToken = 'literal';
        return;
      }
      if (ch === '$' && code[i + 1] === '{') {
        i += 2;
        literals.push({ value, line: startLine });
        lastToken = 'punct';
        return;
      }
      if (ch === '\n') line += 1;
      value += ch;
      i += 1;
    }
  };

  const readRegex = () => {
    i += 1;
    let inClass = false;
    while (i < code.length) {
      const ch = code[i];
      if (ch === '\\') {
        i += 2;
        continue;
      }
      if (ch === '[') inClass = true;
      else if (ch === ']') inClass = false;
      else if (ch === '/' && !inClass) {
        i += 1;
        while (i < code.length && /[a-z]/i.test(code[i])) i += 1;
        return;
      } else if (ch === '\n') {
        return;
      }
      i += 1;
    }
  };

  const readFirstArg = startIndex => {
    let p = startIndex;
    let depthParen = 1;
    let depthBracket = 0;
    let depthBrace = 0;
    let out = '';
    while (p < code.length && depthParen > 0) {
      const ch = code[p];
      if (ch === '/' && code[p + 1] === '/') {
        while (p < code.length && code[p] !== '\n') p += 1;
        continue;
      }
      if (ch === '/' && code[p + 1] === '*') {
        p += 2;
        while (p < code.length && !(code[p] === '*' && code[p + 1] === '/')) p += 1;
        p += 2;
        continue;
      }
      if (ch === "'" || ch === '"') {
        const q = ch;
        out += ch;
        p += 1;
        while (p < code.length) {
          const sc = code[p];
          if (sc === '\\') {
            out += sc + (code[p + 1] ?? '');
            p += 2;
            continue;
          }
          out += sc;
          p += 1;
          if (sc === q) break;
        }
        continue;
      }
      if (ch === '(') depthParen += 1;
      else if (ch === ')') {
        depthParen -= 1;
        if (depthParen === 0) break;
      } else if (ch === '[') depthBracket += 1;
      else if (ch === ']') depthBracket -= 1;
      else if (ch === '{') depthBrace += 1;
      else if (ch === '}') depthBrace -= 1;
      else if (ch === ',' && depthParen === 1 && depthBracket === 0 && depthBrace === 0) {
        break;
      }
      out += ch;
      p += 1;
    }
    return out.trim();
  };

  while (i < code.length) {
    const ch = code[i];
    if (ch === ' ' || ch === '\t' || ch === '\r') {
      i += 1;
      continue;
    }
    if (ch === '\n') {
      line += 1;
      i += 1;
      continue;
    }
    if (ch === '/' && code[i + 1] === '/') {
      i += 2;
      while (i < code.length && code[i] !== '\n') i += 1;
      continue;
    }
    if (ch === '/' && code[i + 1] === '*') {
      i += 2;
      while (i < code.length && !(code[i] === '*' && code[i + 1] === '/')) {
        if (code[i] === '\n') line += 1;
        i += 1;
      }
      i += 2;
      continue;
    }
    if (ch === "'" || ch === '"') {
      readQuoted(ch);
      lastToken = 'literal';
      prevIdent = '';
      lastDot = false;
      continue;
    }
    if (ch === '`') {
      i += 1;
      templateStack.push({ braceDepth: 0 });
      readTemplateText();
      prevIdent = '';
      lastDot = false;
      continue;
    }
    if (ch === '/') {
      const canBeRegex = lastToken === 'start' || lastToken === 'punct' ||
        (lastToken === 'keyword' && REGEX_PREV_KEYWORDS.has(prevIdent));
      if (canBeRegex) {
        readRegex();
        lastToken = 'literal';
      } else {
        i += 1;
        lastToken = 'punct';
      }
      prevIdent = '';
      lastDot = false;
      continue;
    }
    if (ch === '{') {
      if (templateStack.length > 0) templateStack[templateStack.length - 1].braceDepth += 1;
      i += 1;
      lastToken = 'punct';
      prevIdent = '';
      lastDot = false;
      continue;
    }
    if (ch === '}') {
      if (templateStack.length > 0 && templateStack[templateStack.length - 1].braceDepth === 0) {
        i += 1;
        readTemplateText();
        prevIdent = '';
        lastDot = false;
        continue;
      }
      if (templateStack.length > 0) templateStack[templateStack.length - 1].braceDepth -= 1;
      i += 1;
      lastToken = 'punct';
      prevIdent = '';
      lastDot = false;
      continue;
    }
    if (isIdentStart(ch)) {
      const startLine = line;
      let j = i + 1;
      while (j < code.length && isIdentPart(code[j])) j += 1;
      const ident = code.slice(i, j);
      const isTCall = ident === 't' && (!lastDot || prevIdent === 'MangaLens') && prevIdent !== 'function';
      i = j;
      if (isTCall) {
        let k = i;
        while (k < code.length && /\s/.test(code[k])) k += 1;
        if (code[k] === '(') {
          tCalls.push({ line: startLine, firstArg: readFirstArg(k + 1) });
        }
      }
      lastToken = REGEX_PREV_KEYWORDS.has(ident) ? 'keyword' : 'ident';
      prevIdent = ident;
      lastDot = false;
      continue;
    }
    lastDot = ch === '.';
    lastToken = 'punct';
    if (ch !== '.') prevIdent = '';
    i += 1;
  }

  return { literals, tCalls };
}

/** Extracts string-literal branches from a first argument (literal or ternary). */
function extractStringBranches(expr) {
  const trimmed = expr.trim();
  const single = /^(['"])((?:\\.|(?!\1)[^\\])*)\1$/.exec(trimmed);
  if (single) return [single[2]];

  // Look for top-level `?` and `:` (not inside parens, brackets, braces, or strings).
  let depthParen = 0;
  let depthBracket = 0;
  let depthBrace = 0;
  let qIndex = -1;
  let cIndex = -1;
  for (let i = 0; i < trimmed.length; i += 1) {
    const ch = trimmed[i];
    if (ch === "'" || ch === '"') {
      const q = ch;
      i += 1;
      while (i < trimmed.length) {
        if (trimmed[i] === '\\') { i += 2; continue; }
        if (trimmed[i] === q) break;
        i += 1;
      }
      continue;
    }
    if (ch === '(') depthParen += 1;
    else if (ch === ')') depthParen -= 1;
    else if (ch === '[') depthBracket += 1;
    else if (ch === ']') depthBracket -= 1;
    else if (ch === '{') depthBrace += 1;
    else if (ch === '}') depthBrace -= 1;
    else if (depthParen === 0 && depthBracket === 0 && depthBrace === 0) {
      if (ch === '?' && qIndex === -1) qIndex = i;
      else if (ch === ':' && qIndex !== -1 && cIndex === -1) { cIndex = i; break; }
    }
  }
  if (qIndex !== -1 && cIndex !== -1) {
    return [
      ...extractStringBranches(trimmed.slice(qIndex + 1, cIndex)),
      ...extractStringBranches(trimmed.slice(cIndex + 1))
    ];
  }
  return [];
}

function findVietnameseInHtml(html) {
  const cleaned = html
    .replace(/<!--[\s\S]*?-->/g, '')
    .replace(/<(script|style)\b[^>]*>[\s\S]*?<\/\1>/gi, '');
  const stack = [];
  const findings = [];
  const tokenRe = /<[^>]+>|[^<]+/g;
  for (const [token] of cleaned.matchAll(tokenRe)) {
    if (token.startsWith('<')) {
      const close = /^<\/([a-z0-9-]+)\s*>/i.exec(token);
      if (close) {
        const tag = close[1].toLowerCase();
        while (stack.length > 0 && stack.pop().tag !== tag);
        continue;
      }
      const open = /^<([a-z0-9-]+)([\s\S]*?)(\/?)>$/i.exec(token);
      if (!open) continue;
      const tag = open[1].toLowerCase();
      const attrs = open[2];
      const selfClosing = Boolean(open[3]) || VOID_TAGS.has(tag);
      const tagHasLang = tag !== 'html' && /\blang\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+)/i.test(attrs);
      const inLang = stack.some(entry => entry.hasLang) || tagHasLang;
      if (!inLang) {
        for (const [, , val] of attrs.matchAll(/=\s*("([^"]*)"|'([^']*)')/g)) {
          const text = val ?? '';
          if (VIETNAMESE.test(text)) findings.push(`attr "${text}"`);
        }
      }
      if (!selfClosing) stack.push({ tag, hasLang: tagHasLang });
    } else if (!stack.some(entry => entry.hasLang)) {
      if (VIETNAMESE.test(token)) findings.push(`text "${token.trim()}"`);
    }
  }
  return findings;
}

test('extension/text/vi.js and en.js each define only their frozen catalog of non-empty strings', async () => {
  for (const lang of ['vi', 'en']) {
    const texts = await loadCatalog([lang], 'catalog');
    assert.ok(texts && typeof texts === 'object', `${lang}.js did not define MangaLensTexts`);
    assert.deepEqual(Object.keys(texts), [lang], `${lang}.js must define only '${lang}'`);
    const catalog = texts[lang];
    assert.ok(catalog && typeof catalog === 'object', `MangaLensTexts.${lang} is missing`);
    assert.equal(Object.isFrozen(catalog), true, `MangaLensTexts.${lang} must be frozen`);
    const bad = Object.entries(catalog)
      .filter(([, value]) => typeof value !== 'string' || value.length === 0)
      .map(([key]) => key);
    assert.deepEqual(bad, [], `empty or non-string values in ${lang}.js: ${bad.join(', ')}`);
  }

  const both = await loadCatalog(['vi', 'en'], 'catalog');
  assert.deepEqual(Object.keys(both).sort(), ['en', 'vi'], 'loading both vi.js and en.js must keep both');
  assert.equal(Object.isFrozen(both.vi), true, 'vi catalog must stay frozen when both load');
  assert.equal(Object.isFrozen(both.en), true, 'en catalog must stay frozen when both load');
});

test('vi and en have identical valid keys and identical placeholders', async () => {
  const { vi, en } = await loadCatalog(['vi', 'en'], 'keys');
  const viKeys = Object.keys(vi);
  const enKeys = Object.keys(en);

  const missingInEn = viKeys.filter(k => !Object.hasOwn(en, k));
  const missingInVi = enKeys.filter(k => !Object.hasOwn(vi, k));
  assert.deepEqual(missingInEn, [], `keys in vi.js missing from en.js: ${missingInEn.join(', ')}`);
  assert.deepEqual(missingInVi, [], `keys in en.js missing from vi.js: ${missingInVi.join(', ')}`);

  const badKeys = [...new Set([...viKeys, ...enKeys])].filter(k => !/^[a-z][A-Za-z0-9]*$/.test(k));
  assert.deepEqual(badKeys, [], `keys not matching /^[a-z][A-Za-z0-9]*$/: ${badKeys.join(', ')}`);

  const mismatchedPlaceholders = [];
  for (const key of viKeys) {
    const viPh = placeholders(vi[key]);
    const enPh = placeholders(en[key]);
    if (viPh.length !== enPh.length || viPh.some((p, idx) => p !== enPh[idx])) {
      mismatchedPlaceholders.push(`${key} (vi: [${viPh.join(',')}], en: [${enPh.join(',')}])`);
    }
  }
  assert.deepEqual(mismatchedPlaceholders, [], `placeholder mismatches: ${mismatchedPlaceholders.join('; ')}`);
});

test('no Vietnamese letters outside extension/text/', async () => {
  const bad = [];
  for (const file of await extensionJsFiles()) {
    const { literals } = scanJs(await extFile(file));
    for (const { value, line } of literals) {
      if (VIETNAMESE.test(value)) bad.push(`${file}:${line}: "${value}"`);
    }
  }
  for (const page of HTML_PAGES) {
    for (const item of findVietnameseInHtml(await extFile(page))) {
      bad.push(`${page}: ${item}`);
    }
  }
  assert.deepEqual(bad, [], `Vietnamese text found outside extension/text/: ${bad.join('; ')}`);
});

test('every t() literal, HTML i18n attribute, and text table value is a catalog key', async () => {
  const { vi } = await loadCatalog(['vi', 'en'], 'references');
  const keys = new Set(Object.keys(vi));
  const bad = [];

  for (const file of await extensionJsFiles()) {
    const { tCalls } = scanJs(await extFile(file));
    for (const { line, firstArg } of tCalls) {
      for (const candidate of extractStringBranches(firstArg)) {
        if (!keys.has(candidate)) bad.push(`${file}:${line} t('${candidate}')`);
      }
    }
  }

  for (const page of HTML_PAGES) {
    const html = await extFile(page);
    for (const [, attr, val] of html.matchAll(/\b(data-i18n|data-i18n-label|data-title)="([^"]*)"/g)) {
      if (!keys.has(val)) bad.push(`${page} ${attr}="${val}"`);
    }
    for (const [, inner] of html.matchAll(/<[a-z0-9-]+\b[^>]*\sdata-i18n(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s>]+))?[^>]*>([^<]*)</gi)) {
      if (inner.trim() !== '') bad.push(`${page} non-empty [data-i18n] text: "${inner.trim()}"`);
    }
  }

  const { LANGUAGES, FONTS, PAIR_TEXT } = await loadShared(['vi', 'en'], 'references');
  for (const [code, key] of Object.entries(LANGUAGES)) {
    if (!keys.has(key)) bad.push(`common.js LANGUAGES.${code}: "${key}"`);
  }
  for (const [code, font] of Object.entries(FONTS)) {
    if (!keys.has(font.label)) bad.push(`common.js FONTS.${code}.label: "${font.label}"`);
  }
  for (const [code, key] of Object.entries(PAIR_TEXT)) {
    if (!keys.has(key)) bad.push(`common.js PAIR_TEXT.${code}: "${key}"`);
  }

  for (const file of ['overlay.js', 'popup.js']) {
    const src = await extFile(file);
    const match = /const\s+SHORT\s*=\s*\{([\s\S]*?)\};/.exec(src);
    assert.ok(match, `could not find SHORT table in ${file}`);
    for (const [, , val] of match[1].matchAll(/:\s*(['"])((?:\\.|(?!\1)[^\\])*)\1/g)) {
      if (!keys.has(val)) bad.push(`${file} SHORT: "${val}"`);
    }
  }

  {
    const content = await extFile('content.js');
    const menuTexts = [...content.matchAll(/text:\s*(['"])((?:\\.|(?!\1)[^\\])*)\1/g)];
    assert.ok(menuTexts.length > 0, 'could not find menu item text: entries in content.js');
    for (const [, , val] of menuTexts) {
      if (!keys.has(val)) bad.push(`content.js menu text: "${val}"`);
    }
  }

  {
    const options = await extFile('options.js');
    const match = /const\s+HELP\s*=\s*(['"])((?:\\.|(?!\1)[^\\])*)\1/.exec(options);
    assert.ok(match, 'could not find HELP constant in options.js');
    if (!keys.has(match[2])) bad.push(`options.js HELP: "${match[2]}"`);
  }

  assert.deepEqual(bad, [], `unknown catalog keys or non-empty data-i18n elements: ${bad.join('; ')}`);
});

test('every catalog key is referenced in extension/*.js or extension/*.html', async () => {
  const { vi } = await loadCatalog(['vi', 'en'], 'unused-keys');
  const referenced = new Set();

  for (const file of await extensionJsFiles()) {
    const { literals } = scanJs(await extFile(file));
    for (const { value } of literals) referenced.add(value);
  }
  for (const page of HTML_PAGES) {
    const html = await extFile(page);
    for (const [, val] of html.matchAll(/\b(?:data-i18n|data-i18n-label|data-title)="([^"]*)"/g)) {
      referenced.add(val);
    }
  }

  const unused = Object.keys(vi).filter(key => !referenced.has(key));
  assert.deepEqual(unused, [], `unused catalog keys: ${unused.join(', ')}`);
});

test('t() returns catalog text by language, fills placeholders, and degrades safely', async () => {
  const { vi, en } = await loadCatalog(['vi', 'en'], 'lookup');
  const { t, setLanguage } = await loadShared(['vi', 'en'], 'lookup');

  const noPhKeys = Object.keys(vi).filter(key => placeholders(vi[key]).length === 0);
  assert.ok(noPhKeys.length > 0, 'expected catalog keys without placeholders');

  const mismatchVi = [];
  const mismatchEn = [];
  const mismatchOther = [];

  setLanguage('vi');
  for (const key of noPhKeys) {
    if (t(key) !== vi[key]) mismatchVi.push(key);
  }
  setLanguage('en');
  for (const key of noPhKeys) {
    if (t(key) !== en[key]) mismatchEn.push(key);
  }
  setLanguage('fr');
  for (const key of noPhKeys) {
    if (t(key) !== vi[key]) mismatchOther.push(key);
  }

  assert.deepEqual(mismatchVi, [], `setLanguage('vi') mismatch for: ${mismatchVi.join(', ')}`);
  assert.deepEqual(mismatchEn, [], `setLanguage('en') mismatch for: ${mismatchEn.join(', ')}`);
  assert.deepEqual(mismatchOther, [], `unknown language did not fall back to vi for: ${mismatchOther.join(', ')}`);

  const phKey = Object.keys(vi).find(key => placeholders(vi[key]).length > 0);
  assert.ok(phKey, 'expected at least one catalog key with a placeholder');
  const phName = placeholders(vi[phKey])[0];
  setLanguage('vi');
  assert.equal(t(phKey, { [phName]: '42' }), vi[phKey].replaceAll(`{${phName}}`, '42'), `placeholder {${phName}} not filled for ${phKey}`);
  assert.equal(t(phKey, {}), vi[phKey], `missing placeholder value did not stay {${phName}} for ${phKey}`);

  assert.equal(t('__unknownCatalogKey__'), '__unknownCatalogKey__', 'unknown key must return itself');

  const viOnly = await loadShared(['vi'], 'lookup');
  viOnly.setLanguage('en');
  assert.equal(viOnly.t(noPhKeys[0]), vi[noPhKeys[0]], 'with only vi.js loaded, en must fall back to vi');

  const noText = await loadShared([], 'lookup');
  noText.setLanguage('vi');
  assert.equal(noText.t('anyKey'), 'anyKey', 'with no text file loaded, t("anyKey") must return "anyKey"');
});

test('translatePage renders data-i18n, data-i18n-label, and data-title across language switches', async () => {
  const { vi, en } = await loadCatalog(['vi', 'en'], 'translatePage');
  const { setLanguage, translatePage } = await loadShared(['vi', 'en'], 'translatePage');
  const [k1, k2, k3] = Object.keys(vi).filter(key => placeholders(vi[key]).length === 0);
  assert.ok(k1 && k2 && k3, 'need at least 3 catalog keys without placeholders');

  const i18nNode = { dataset: { i18n: k1 }, textContent: '' };
  const labelNode = {
    dataset: { i18nLabel: k2 },
    attributes: {},
    setAttribute(name, value) { this.attributes[name] = value; }
  };
  const doc = {
    querySelectorAll(selector) {
      if (selector === '[data-i18n]') return [i18nNode];
      if (selector === '[data-i18n-label]') return [labelNode];
      return [];
    },
    documentElement: { dataset: { title: k3 } },
    title: 'Manga Lens'
  };

  setLanguage('vi');
  translatePage(doc);
  assert.equal(i18nNode.textContent, vi[k1], `vi textContent mismatch for ${k1}`);
  assert.equal(labelNode.attributes['aria-label'], vi[k2], `vi aria-label mismatch for ${k2}`);
  assert.equal(doc.title, vi[k3], `vi doc.title mismatch for ${k3}`);

  setLanguage('en');
  translatePage(doc);
  assert.equal(i18nNode.textContent, en[k1], `en textContent mismatch for ${k1}`);
  assert.equal(labelNode.attributes['aria-label'], en[k2], `en aria-label mismatch for ${k2}`);
  assert.equal(doc.title, en[k3], `en doc.title mismatch for ${k3}`);
  assert.equal(i18nNode.dataset.i18n, k1, 'data-i18n key must stay on node');
  assert.equal(labelNode.dataset.i18nLabel, k2, 'data-i18n-label key must stay on node');

  const untitledDoc = {
    querySelectorAll: () => [],
    documentElement: { dataset: {} },
    title: 'Keep Unchanged'
  };
  translatePage(untitledDoc);
  assert.equal(untitledDoc.title, 'Keep Unchanged', 'document without dataset.title must keep doc.title');
});

test('text/vi.js and text/en.js load before common.js in build, background, and HTML pages', async () => {
  const build = await rootFile('scripts/build.mjs');
  const parseList = text => [...text.matchAll(/['"]([^'"]+)['"]/g)].map(m => m[1]);

  const contentMatch = /const\s+CONTENT\s*=\s*\[([^\]]+)\]/.exec(build);
  assert.ok(contentMatch, 'CONTENT array missing in scripts/build.mjs');
  const contentList = parseList(contentMatch[1]);
  const cVi = contentList.indexOf('text/vi.js');
  const cEn = contentList.indexOf('text/en.js');
  const cCommon = contentList.indexOf('common.js');
  assert.ok(cVi >= 0 && cEn === cVi + 1 && cCommon === cEn + 1,
    `build.mjs CONTENT must have text/vi.js, text/en.js immediately before common.js (got: ${contentList.join(', ')})`);

  const ffMatch = /background:\s*\{\s*scripts:\s*\[([^\]]+)\]/.exec(build);
  assert.ok(ffMatch, 'Firefox background scripts array missing in scripts/build.mjs');
  const ffList = parseList(ffMatch[1]);
  const fVi = ffList.indexOf('text/vi.js');
  const fEn = ffList.indexOf('text/en.js');
  const fCommon = ffList.indexOf('common.js');
  assert.ok(fVi >= 0 && fEn >= 0 && fCommon > fVi && fCommon > fEn,
    `build.mjs Firefox scripts must load text/vi.js and text/en.js before common.js (got: ${ffList.join(', ')})`);

  const bg = await extFile('background.js');
  const importMatch = /importScripts\(([^)]+)\)/.exec(bg);
  assert.ok(importMatch, 'importScripts(...) missing in extension/background.js');
  const bgList = parseList(importMatch[1]);
  const bVi = bgList.indexOf('text/vi.js');
  const bEn = bgList.indexOf('text/en.js');
  const bCommon = bgList.indexOf('common.js');
  assert.ok(bVi >= 0 && bEn >= 0 && bCommon > bVi && bCommon > bEn,
    `background.js importScripts must load text/vi.js and text/en.js before common.js (got: ${bgList.join(', ')})`);

  for (const page of HTML_PAGES) {
    const html = await extFile(page);
    const scripts = [...html.matchAll(/<script\s+src="([^"]+)"/g)].map(m => m[1]);
    const pVi = scripts.indexOf('text/vi.js');
    const pEn = scripts.indexOf('text/en.js');
    const pCommon = scripts.indexOf('common.js');
    assert.ok(pVi >= 0 && pEn >= 0 && pCommon > pVi && pCommon > pEn,
      `${page} must load text/vi.js and text/en.js before common.js (got: ${scripts.join(', ')})`);
  }
});

test('MangaLens.TEXTS is exported and frozen with vi and en; MangaLens.EN is removed', async () => {
  const MangaLens = await loadShared(['vi', 'en'], 'exports');
  assert.ok(MangaLens.TEXTS && typeof MangaLens.TEXTS === 'object', 'MangaLens.TEXTS must exist');
  assert.equal(Object.isFrozen(MangaLens.TEXTS), true, 'MangaLens.TEXTS must be frozen');
  assert.deepEqual(Object.keys(MangaLens.TEXTS).sort(), ['en', 'vi'], 'MangaLens.TEXTS must have vi and en');
  assert.equal(Object.hasOwn(MangaLens, 'EN'), false, 'MangaLens.EN must no longer exist');
});
