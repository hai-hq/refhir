// The site's Content-Security-Policy. Astro and Starlight inline small scripts, so script-src lists
// the SHA-256 of each one found in the build in place of 'unsafe-inline'.
import { createHash } from 'node:crypto';

export const PLACEHOLDER = "'inline-script-hashes'";

// Script types a browser runs. JSON-LD and other data blocks are not subject to script-src.
const RUNS = /^(|text\/javascript|application\/javascript|module)$/i;

/** The CSP source of each inline script in `html` that a browser runs. */
export function inlineScriptHashes(html) {
  const hashes = new Set();
  for (const [, attrs, body] of html.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi)) {
    if (/\bsrc\s*=/i.test(attrs)) continue;
    const type = /\btype\s*=\s*["']?([^"'\s>]+)/i.exec(attrs)?.[1] ?? '';
    if (!RUNS.test(type)) continue;
    hashes.add(`'sha256-${createHash('sha256').update(body, 'utf8').digest('base64')}'`);
  }
  return hashes;
}

/** `headers` with the placeholder replaced by `hashes`, sorted so that a build is reproducible. */
export function fillPolicy(headers, hashes) {
  if (!headers.includes(PLACEHOLDER)) throw new Error(`_headers has no ${PLACEHOLDER} to fill`);
  return headers.replace(PLACEHOLDER, [...hashes].sort().join(' '));
}
