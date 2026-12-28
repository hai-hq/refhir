// Fills the hashes of the built pages' inline scripts into dist/_headers. It runs in `npm run build`,
// after `astro build`.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { fillPolicy, inlineScriptHashes } from './lib/csp.mjs';

const dist = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', 'dist');
const hashes = new Set();
for (const file of fs.readdirSync(dist, { recursive: true })) {
  if (!String(file).endsWith('.html')) continue;
  for (const hash of inlineScriptHashes(fs.readFileSync(path.join(dist, String(file)), 'utf8'))) hashes.add(hash);
}
const target = path.join(dist, '_headers');
fs.writeFileSync(target, fillPolicy(fs.readFileSync(target, 'utf8'), hashes));
console.log(`csp: ${hashes.size} inline script hashes in _headers`);
