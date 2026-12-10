import { readFileSync } from 'node:fs';

const wasmManifest = readFileSync(new URL('../../mistlib-wasm/Cargo.toml', import.meta.url), 'utf8');
const wasmVersion = wasmManifest.match(/^version\s*=\s*"([^"]+)"/m)?.[1];
if (!wasmVersion) throw new Error('Missing mistlib-wasm package version.');
const pinnedImport = `https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@${wasmVersion}/mistlib_wasm.js`;
// The deployed page replaces __NPM_VERSION__ and __VERSION__ with the release it was built from.
// Every install path it offers must load that same engine, so a reader who copies any of them
// gets peers that can talk to the quickstart. Unpinned npm tags move independently of the page.
const pinnedInstall = 'npm install --save-exact @tik-choco/mistlib@__NPM_VERSION__';
const releaseLink = 'https://github.com/tik-choco-lab/mistlib/releases/tag/__VERSION__';
const compatibility = 'https://github.com/tik-choco-lab/mistlib/blob/main/COMPATIBILITY.md#which-combinations-can-talk-to-each-other';

const documentation = {
  'index.html': 'https://github.com/tik-choco-lab/mistlib#readme',
  'ja.html': 'https://github.com/tik-choco-lab/mistlib/blob/main/README.ja.md',
  'zh.html': 'https://github.com/tik-choco-lab/mistlib/blob/main/README.zh.md',
};

function attribute(tag, name) {
  return tag.match(new RegExp(`\\s${name}\\s*=\\s*(?:"([^"]*)"|'([^']*)'|([^\\s>]+))`, 'i'))
    ?.slice(1).find(value => value !== undefined);
}

function readPage(file) {
  const html = readFileSync(new URL(file, import.meta.url), 'utf8')
    .replace(/\r\n?/g, '\n')
    .replace(/<!--[\s\S]*?-->|<script\b[^>]*>[\s\S]*?<\/script>/gi, '');
  const pinNote = html.match(/<p\b[^>]*\bid="pin-version"[^>]*>([\s\S]*?)<\/p>/)?.[1];
  const importUrl = pinNote?.match(/<code>([^<]+)<\/code>/)?.[1];
  if (importUrl?.replaceAll('__NPM_VERSION__', wasmVersion) !== pinnedImport) {
    throw new Error(`${file}: expected the warning to show the pinned mistlib-wasm import URL`);
  }
  const sectionIds = [...html.matchAll(/<section\b[^>]*>/gi)]
    .map(([tag]) => attribute(tag, 'id'));
  const externalHrefs = [...html.matchAll(/<[a-z][\w-]*\b(?:[^"'<>]|"[^"]*"|'[^']*')*>/gi)]
    .filter(([tag]) => !(/^<link\b/i.test(tag) && attribute(tag, 'rel')?.toLowerCase() === 'canonical'))
    .map(([tag]) => attribute(tag, 'href'))
    .filter(href => /^(?:https?:)?\/\//i.test(href))
    .sort();
  const installCommand = [...html.matchAll(/(<code\b[^>]*>)([\s\S]*?)<\/code>/gi)]
    .filter(([, tag]) => attribute(tag, 'id') === 'install-cmd')
    .map(([, , text]) => text.trim());
  const codeBlocks = [...html.matchAll(/<pre\b[^>]*>\s*<code\b[^>]*>([\s\S]*?)<\/code>\s*<\/pre>/gi)]
    .map(([, text]) => text);
  const tags = [...html.matchAll(/<[a-z][\w-]*\b(?:[^"'<>]|"[^"]*"|'[^']*')*>/gi)].map(([tag]) => tag);
  const elementIds = new Set(tags.map(tag => attribute(tag, 'id')).filter(Boolean));
  const copyButtons = tags.filter(tag => /^<button\b/i.test(tag) && attribute(tag, 'data-copy-target'));
  const copyTargets = copyButtons.map(tag => attribute(tag, 'data-copy-target'));
  const versionLabel = [...html.matchAll(/(<span\b[^>]*>)([^<]*)<\/span>/gi)]
    .filter(([, tag]) => attribute(tag, 'class')?.split(/\s+/).includes('pill'))
    .map(([, , text]) => text.trim());

  if (!sectionIds.length || sectionIds.some(id => !id) || new Set(sectionIds).size !== sectionIds.length) {
    throw new Error(`${file}: every section must have a unique ID`);
  }
  if (installCommand.length !== 1 || !installCommand[0] || !codeBlocks.length ||
      versionLabel.length !== 1 || !versionLabel[0] || !externalHrefs.includes(documentation[file])) {
    throw new Error(`${file}: missing or invalid install command, code block, version label, or documentation link`);
  }

  if (!copyTargets.includes('install-cmd') || !copyTargets.includes('quickstart-code') ||
      copyButtons.some(tag => !elementIds.has(attribute(tag, 'data-copy-target')) ||
        !attribute(tag, 'data-copied-label') ||
        (attribute(tag, 'data-copy-status') !== undefined &&
          (!elementIds.has(attribute(tag, 'data-copy-status')) ||
           !attribute(tag, 'data-copied-message') || !attribute(tag, 'data-failed-message'))))) {
    throw new Error(`${file}: every copy button needs an existing target, a copied label, and localized status messages`);
  }

  const text = html.replace(/<[^>]+>/g, ' ');
  const installs = [...text.matchAll(/npm\s+(?:install|i|add)\b[^\n]*?@tik-choco\/mistlib\S*/g)].map(([command]) => command);
  const cdnUrls = [...text.matchAll(/https:\/\/cdn\.jsdelivr\.net\/npm\/@tik-choco\/mistlib\S*/g)].map(([url]) => url);
  // The bare release list is fine as a navigation link; a specific release must be this page's.
  const releaseHrefs = externalHrefs.filter(href => /github\.com\/tik-choco-lab\/mistlib\/releases\//.test(href));
  const downloads = html.match(/<section\b[^>]*\bid="downloads"[^>]*>([\s\S]*?)<\/section>/)?.[1] ?? '';
  if (installCommand[0] !== pinnedInstall || !installs.length || installs.some(command => command !== pinnedInstall) ||
      !downloads.includes(`<code>${pinnedInstall}</code>`)) {
    throw new Error(`${file}: every npm install command, including #install-cmd and the downloads table, must be "${pinnedInstall}"`);
  }
  if (!cdnUrls.length || cdnUrls.some(url => !url.startsWith(pinnedImport.replace(wasmVersion, '__NPM_VERSION__')))) {
    throw new Error(`${file}: every jsDelivr URL must use @__NPM_VERSION__`);
  }
  if (!releaseHrefs.length || releaseHrefs.some(href => href !== releaseLink)) {
    throw new Error(`${file}: native release links must point to ${releaseLink}, not releases/latest`);
  }
  if (!downloads.includes(`href="${compatibility}"`)) {
    throw new Error(`${file}: the downloads section must link to the COMPATIBILITY.md table for versions it does not pin`);
  }

  return { sectionIds, externalHrefs, installCommand, codeBlocks, versionLabel, copyTargets };
}

const english = readPage('index.html');
for (const file of ['ja.html', 'zh.html']) {
  const page = readPage(file);
  const expected = {
    ...english,
    externalHrefs: english.externalHrefs
      .map(href => href === documentation['index.html'] ? documentation[file] : href)
      .sort(),
  };
  for (const field of Object.keys(expected)) {
    if (JSON.stringify(page[field]) !== JSON.stringify(expected[field])) {
      console.error(`${file}: ${field} differs from index.html`);
      process.exitCode = 1;
    }
  }
}
if (!process.exitCode) console.log('Homepage parity check passed.');
