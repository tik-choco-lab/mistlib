// Installs the npm candidate in a temporary app and serves it on loopback.
import { cp, mkdir, readFile, writeFile, mkdtemp, rm } from 'node:fs/promises';
import { createServer } from 'node:http';
import { execFileSync } from 'node:child_process';
import { join, resolve, sep } from 'node:path';
import { tmpdir } from 'node:os';

export async function hostPackage(tarball, { unpacked = false } = {}) {
  const app = await mkdtemp(join(tmpdir(), 'mistlib-web-qa-'));
  let server;
  const close = async () => {
    if (server?.listening) await new Promise(done => server.close(done));
    await rm(app, { recursive: true, force: true });
  };
  try {
    if (unpacked) {
      // Local wasm-pack builds only. Release QA still installs the archive with npm.
      const pkg = join(app, 'node_modules', '@tik-choco', 'mistlib');
      await mkdir(pkg, { recursive: true });
      for (const file of ['mistlib_wasm.js', 'mistlib_wasm_bg.wasm', 'snippets']) {
        await cp(join(tarball, file), join(pkg, file), { recursive: true }).catch(error => {
          if (file !== 'snippets' || error.code !== 'ENOENT') throw error;
        });
      }
    } else {
      await writeFile(join(app, 'package.json'), '{"private":true}');
      execFileSync('npm', ['install', '--ignore-scripts', '--offline', '--no-audit', '--no-fund',
        '--cache', join(app, '.npm'), '--prefix', app, resolve(tarball)], { stdio: 'pipe' });
    }
    server = createServer(async (req, res) => {
      try {
        if (req.url === '/') { res.setHeader('Content-Type', 'text/html'); return res.end('<!doctype html><title>MistLib QA</title>'); }
        const path = resolve(app, '.' + new URL(req.url, 'http://localhost').pathname);
        if (!path.startsWith(app + sep)) { res.writeHead(403); return res.end(); }
        const data = await readFile(path);
        res.setHeader('Content-Type', path.endsWith('.wasm') ? 'application/wasm' : 'text/javascript');
        res.end(data);
      } catch { res.writeHead(404); res.end(); }
    });
    await new Promise(done => server.listen(0, '127.0.0.1', done));
    return { url: `http://127.0.0.1:${server.address().port}`, close };
  } catch (error) { await close(); throw error; }
}
