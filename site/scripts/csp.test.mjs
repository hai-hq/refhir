import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import test from 'node:test';

import { PLACEHOLDER, fillPolicy, inlineScriptHashes } from './lib/csp.mjs';

const sha = (text) => `'sha256-${createHash('sha256').update(text).digest('base64')}'`;

test('hashes the inline scripts a browser runs, and nothing else', () => {
  const html = [
    '<script>a()</script>',
    '<script type="module">b()</script>',
    '<script is:inline aria-hidden="true">c()</script>',
    '<script type="application/ld+json">{"x":1}</script>',
    '<script type="module" src="/_astro/page.js"></script>',
    '<script>a()</script>',
  ].join('');
  assert.deepEqual([...inlineScriptHashes(html)], [sha('a()'), sha('b()'), sha('c()')]);
});

test('fills the policy, and refuses headers with no place for the hashes', () => {
  const headers = `/*\n  Content-Security-Policy: script-src 'self' ${PLACEHOLDER}\n`;
  assert.equal(fillPolicy(headers, new Set(["'sha256-b'", "'sha256-a'"])), "/*\n  Content-Security-Policy: script-src 'self' 'sha256-a' 'sha256-b'\n");
  assert.throws(() => fillPolicy('/*\n', new Set()), /no 'inline-script-hashes'/);
});
