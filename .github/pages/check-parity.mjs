import { readFileSync } from 'node:fs';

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

  return { sectionIds, externalHrefs, installCommand, codeBlocks, versionLabel };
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
