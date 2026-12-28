import { Hono } from 'hono';
import { describe, expect, it } from 'vitest';

import { createHost } from '../src/app.js';

import { memoryStore } from '../src/store/memory.js';
import type { HostEvent, LogEntry, Store } from '../src/types.js';
import {
  ADMIN,
  SUMMARY,
  call,
  linkWithFile,
  makeLink,
  manifest,
  open,
  putFile,
  rawRequest,
  readSome,
  startHost,
  using,
} from './support.js';

const seconds = (host: { now(): number }) => Math.floor(host.now() / 1000);
const PEER = /^(127\.0\.0\.1|::1)$/;

describe('what a host does to keep itself in order', () => {
  it('clears away what has ended, and lets who asked be read for a while', () =>
    using({ retainSeconds: 3600 }, async (host) => {
      const link = await linkWithFile(host, { expiresAt: seconds(host) + 100 });
      await manifest(`${host.base}/shl/${link.id}`, { recipient: 'Dr Okafor' });
      expect(await host.host.store.getFile(link.id, 'f0')).toBeTruthy();
      const live = await linkWithFile(host);
      host.advance(200);

      const counts = await host.host.sweep();
      expect([counts?.emptied, counts?.forgotten, counts?.links]).toEqual([1, 0, 1]);
      expect(await host.host.store.getFile(link.id, 'f0')).toBeNull(); // the encrypted file is deleted when the link ends
      const audit = await call(`${host.base}/shl/${link.id}/access`, { token: link.manageToken });
      expect(audit.status).toBe(200);
      expect(audit.json.active).toBe(false);
      expect(audit.json.access.map((entry: { recipient: string }) => entry.recipient)).toEqual(['Dr Okafor']);
      expect((await manifest(`${host.base}/shl/${link.id}`, { recipient: 'r' })).status).toBe(404);
      expect((await manifest(`${host.base}/shl/${live.id}`, { recipient: 'r' })).status).toBe(200); // a link in use is not touched

      host.advance(3700);
      await host.host.sweep();
      expect((await call(`${host.base}/shl/${link.id}/access`, { token: link.manageToken })).status).toBe(404); // and then the record goes too
    }));

  it('keeps who asked with where from and whether it worked, unless it is told not to', async () => {
    await using(async (host) => {
      const link = await linkWithFile(host, { passcode: 'right' });
      await manifest(`${host.base}/shl/${link.id}`, { recipient: 'Guesser', passcode: 'wrong' }, { 'user-agent': 'scanner/1.0' });
      await manifest(`${host.base}/shl/${link.id}`, { recipient: 'Dr Okafor', passcode: 'right' }, { 'user-agent': 'viewer/2.0' });
      await manifest(`${host.base}/shl/${link.id}`, { recipient: 'Nobody' });
      const { access } = (await call(`${host.base}/shl/${link.id}/access`, { token: link.manageToken })).json;
      expect(access.map(({ recipient, outcome, userAgent }: Record<string, string>) => [recipient, outcome, userAgent])).toEqual([
        ['Guesser', 'wrong-passcode', 'scanner/1.0'],
        ['Dr Okafor', 'opened', 'viewer/2.0'],
      ]); // a request with no passcode is not a guess, and is not listed
      expect(access[0].ip).toMatch(PEER);
      expect(Number.isInteger(access[0].at)).toBe(true);
    });
    await using({ recordClientInfo: false }, async (quiet) => {
      const other = await linkWithFile(quiet);
      await manifest(`${quiet.base}/shl/${other.id}`, { recipient: 'Dr Okafor' }, { 'user-agent': 'viewer/2.0' });
      const kept = (await call(`${quiet.base}/shl/${other.id}/access`, { token: other.manageToken })).json.access[0];
      expect(Object.keys(kept).sort()).toEqual(['at', 'outcome', 'recipient']); // no address and no agent
    });
  });

  it('logs and tells no address and no recipient when it is told not to record who asks', async () => {
    const ask = async (options: { recordClientInfo?: boolean }) => {
      const lines: LogEntry[] = [];
      const events: HostEvent[] = [];
      await using({ ...options, logger: (entry) => lines.push(entry), onEvent: (event) => void events.push(event) }, async (host) => {
        const link = await linkWithFile(host, { passcode: 'right' });
        await manifest(`${host.base}/shl/${link.id}`, { recipient: 'Dr Okafor', passcode: 'wrong' });
        await manifest(`${host.base}/shl/${link.id}`, { recipient: 'Dr Okafor', passcode: 'right' });
      });
      return { lines, events };
    };
    const loud = await ask({});
    expect(loud.events.find((event) => event.type === 'manifest.opened')).toMatchObject({ recipient: 'Dr Okafor', ip: expect.stringMatching(PEER) });
    expect(loud.lines.find((line) => line.msg === 'request')).toHaveProperty('ip');

    const quiet = await ask({ recordClientInfo: false });
    expect(quiet.events.map((event) => event.type)).toEqual(expect.arrayContaining(['manifest.denied', 'manifest.opened']));
    expect(quiet.lines.some((line) => line.msg === 'request')).toBe(true);
    for (const said of [...quiet.lines, ...quiet.events]) {
      expect(said).not.toHaveProperty('ip');
      expect(said).not.toHaveProperty('recipient');
      expect(JSON.stringify(said)).not.toContain('Okafor');
    }
  });

  it('counts a caller by the address a proxy saw, and only when it is told there is one', async () => {
    const through = (host: { base: string }, link: { id: string }, forwarded?: string) =>
      manifest(`${host.base}/shl/${link.id}`, { recipient: 'r' }, forwarded ? { 'x-forwarded-for': forwarded } : {});
    const seen = async (host: { base: string }, link: { id: string; manageToken: string }) =>
      (await call(`${host.base}/shl/${link.id}/access`, { token: link.manageToken })).json.access.map((entry: { ip: string }) => entry.ip);

    await using(async (open) => {
      const a = await linkWithFile(open);
      await through(open, a, '6.6.6.6');
      expect((await seen(open, a))[0]).toMatch(PEER); // a header from a caller no proxy vouches for is not believed
    });
    await using({ trustProxy: 1 }, async (proxied) => {
      const b = await linkWithFile(proxied);
      await through(proxied, b, '9.9.9.9, 203.0.113.9');
      await through(proxied, b, '2001:db8::7');
      await through(proxied, b, 'not an address; drop table');
      await through(proxied, b);
      expect((await seen(proxied, b)).map((ip: string) => (PEER.test(ip) ? 'peer' : ip))).toEqual(['203.0.113.9', '2001:db8::7', 'peer', 'peer']);
    });
    await using({ trustProxy: 2 }, async (twice) => {
      const c = await linkWithFile(twice);
      await through(twice, c, '7.7.7.7, 198.51.100.4, 10.0.0.2');
      expect(await seen(twice, c)).toEqual(['198.51.100.4']); // two proxies
    });
    await using({ trustProxy: 1, trustedProxies: ['10.0.0.0/8'] }, async (elsewhere) => {
      // The test calls from loopback, which is not the proxy: a caller that goes around it is the
      // address it came from, whatever it says, so it cannot pass for an address it is not.
      const d = await linkWithFile(elsewhere);
      await through(elsewhere, d, '203.0.113.9');
      expect((await seen(elsewhere, d))[0]).toMatch(PEER);
    });
  });

  it('shuts out a caller that forges X-Forwarded-For from around the proxy, and allows only the addresses it is told of', async () => {
    const forged = { 'x-forwarded-for': '203.0.113.10' };
    await using({ trustProxy: 1, trustedProxies: ['10.0.0.5'], managementAllow: ['203.0.113.10'] }, async (host) => {
      expect((await call(`${host.base}/shl`, { method: 'POST', token: ADMIN, body: {}, headers: forged })).status).toBe(403);
    });
    await using({ trustProxy: 1, managementAllow: ['203.0.113.10'] }, async (host) => {
      // From loopback, which is a proxy when none is named, the proxy's word is taken.
      expect((await call(`${host.base}/shl`, { method: 'POST', token: ADMIN, body: {}, headers: forged })).status).toBe(201);
    });
  });
});

describe('how often a host may be asked', () => {
  it('is only so often by one address, which is told to wait and may ask again when the time is up', () =>
    using({ rateLimits: { public: 5 } }, async (host) => {
      const link = await linkWithFile(host); // that called only what an owner calls
      const ask = () => manifest(`${host.base}/shl/${link.id}`, { recipient: 'r' });
      for (let index = 0; index < 5; index += 1) expect((await ask()).status).toBe(200);
      const refused = await ask();
      expect(refused.status).toBe(429);
      expect(refused.json.error).toBe('too many requests');
      expect(Number(refused.headers.get('retry-after'))).toBeGreaterThanOrEqual(1);
      expect((await call(`${host.base}/shl/${'z'.repeat(43)}`)).status).toBe(429); // a guess at an address counts too
      expect((await call(`${host.base}/healthz`)).status).toBe(200); // a probe is never limited
      host.advance(61);
      expect((await ask()).status).toBe(200);
    }));

  it('counts an IPv6 caller by its /64, so that walking through its addresses does not reset the count', () =>
    using({ trustProxy: 1, rateLimits: { public: 3, authFailures: 2 } }, async (host) => {
      const link = await linkWithFile(host);
      const from = (address: string) => manifest(`${host.base}/shl/${link.id}`, { recipient: 'r' }, { 'x-forwarded-for': address });
      expect((await from('2001:db8:1:2::1')).status).toBe(200);
      expect((await from('2001:db8:1:2::2')).status).toBe(200);
      expect((await from('2001:db8:1:2:ffff:ffff:ffff:ffff')).status).toBe(200);
      expect((await from('2001:db8:1:2::3')).status).toBe(429); // one /64 is one caller
      expect((await from('2001:db8:1:3::1')).status).toBe(200); // and the next /64 another

      const right = (address: string) => call(`${host.base}/shl`, { method: 'POST', token: ADMIN, body: {}, headers: { 'x-forwarded-for': address } });
      await call(`${host.base}/shl`, { method: 'POST', token: 'wrong-token-number-one', body: {}, headers: { 'x-forwarded-for': '2001:db8:9:9::1' } });
      await call(`${host.base}/shl`, { method: 'POST', token: 'wrong-token-number-two', body: {}, headers: { 'x-forwarded-for': '2001:db8:9:9::2' } });
      expect((await right('2001:db8:9:9::3')).status).toBe(429); // shut out across the /64
      expect((await right('2001:db8:9:8::1')).status).toBe(201);
    }));

  it('is only so often for one link, from anywhere, and another link is not slowed by it', () =>
    using({ rateLimits: { perLink: 3 } }, async (host) => {
      const busy = await linkWithFile(host);
      const calm = await linkWithFile(host);
      const ask = (link: { id: string }) => manifest(`${host.base}/shl/${link.id}`, { recipient: 'r' });
      for (let index = 0; index < 3; index += 1) expect((await ask(busy)).status).toBe(200);
      expect((await ask(busy)).status).toBe(429);
      expect((await ask(calm)).status).toBe(200);
    }));

  it('has limits of its own for making links, and for calling as an owner', () =>
    using({ rateLimits: { create: 2, management: 4 } }, async (host) => {
      expect((await makeLink(host)).status).toBe(201);
      expect((await makeLink(host)).status).toBe(201);
      expect((await makeLink(host)).status).toBe(429); // a client makes only so many links in a minute
      host.advance(61);
      const link = (await makeLink(host)).json;
      // Making that link was the first call of this window, so three more reach the limit of four.
      for (let index = 0; index < 3; index += 1) {
        expect((await call(`${host.base}/shl/${link.id}/access`, { token: link.manageToken })).status).toBe(200);
      }
      expect((await call(`${host.base}/shl/${link.id}/access`, { token: link.manageToken })).status).toBe(429);
    }));

  it('shuts out a caller who keeps getting a token wrong, even with the right one, until the time is up', () =>
    using({ rateLimits: { authFailures: 3 } }, async (host) => {
      const link = (await makeLink(host)).json;
      for (let index = 0; index < 3; index += 1) expect((await makeLink(host, {}, `guess-number-${index}-xxxxxx`)).status).toBe(401);
      expect((await makeLink(host, {}, ADMIN)).status).toBe(429); // the right token does not get through while it is barred
      expect((await call(`${host.base}/shl/${link.id}/access`, { token: link.manageToken })).status).toBe(429); // nor an owner's
      expect((await manifest(`${host.base}/shl/${link.id}`, { recipient: 'r' })).status).toBe(200); // a receiver, who has no token to get wrong, is not affected
      host.advance(301);
      expect((await makeLink(host, {}, ADMIN)).status).toBe(201);

      // A wrong token for a link counts like a wrong token for the host; a link that is not there does not.
      const other = (await makeLink(host)).json;
      for (let index = 0; index < 3; index += 1) await call(`${host.base}/shl/${other.id}/access`, { token: 'wrong' });
      expect((await call(`${host.base}/shl/${other.id}/access`, { token: other.manageToken })).status).toBe(429);
      host.advance(301);
      for (let index = 0; index < 10; index += 1) await call(`${host.base}/shl/${'q'.repeat(43)}/access`, { token: 'wrong' });
      expect((await makeLink(host, {}, ADMIN)).status).toBe(201); // asking after a link that does not exist is not a failed login
    }));

  it('turns away an upload past the uploads it reads at once, and still answers other requests', async () => {
    await using({ maxConcurrentUploads: 1 }, async (host) => {
      const sockets: ReturnType<typeof rawRequest>[] = [];
      try {
        const link = (await makeLink(host)).json;
        sockets.push(
          rawRequest(
            host.port,
            [`POST /shl/${link.id}/file HTTP/1.1`, `Host: 127.0.0.1:${host.port}`, `Authorization: Bearer ${link.manageToken}`, 'Content-Length: 500', '', 'only-a-little'].join('\r\n'),
          ),
        );
        await new Promise((resolve) => setTimeout(resolve, 100));
        const second = await call(`${host.base}/shl/${link.id}/file`, { method: 'POST', token: link.manageToken, body: 'x' });
        expect(second.status).toBe(503);
        expect(second.headers.get('retry-after')).toBe('1');
        expect((await manifest(`${host.base}/shl/${link.id}`, { recipient: 'r' })).status).toBe(200);
        for (const socket of sockets) socket.destroy();
        await new Promise((resolve) => setTimeout(resolve, 200));
        const after = await call(`${host.base}/shl/${link.id}/file`, { method: 'POST', token: link.manageToken, body: 'x' });
        expect(after.status).toBe(400);
      } finally {
        for (const socket of sockets) socket.destroy();
      }
    });
  });

  it('is told to come back by a host that is full, which still answers its probes, and one slow upload does not hold up the rest', async () => {
    await using({ maxConcurrent: 2 }, async (host) => {
      const sockets: ReturnType<typeof rawRequest>[] = [];
      try {
        const link = (await makeLink(host)).json;
        const stalled = () =>
          rawRequest(
            host.port,
            [`POST /shl/${link.id}/file HTTP/1.1`, `Host: 127.0.0.1:${host.port}`, `Authorization: Bearer ${link.manageToken}`, 'Content-Length: 500', '', 'only-a-little'].join('\r\n'),
          );

        // One upload that never finishes: asking for the link's manifest still works.
        sockets.push(stalled());
        await new Promise((resolve) => setTimeout(resolve, 100));
        const fast = await Promise.race([
          manifest(`${host.base}/shl/${link.id}`, { recipient: 'r' }),
          new Promise<{ status: string }>((resolve) => setTimeout(() => resolve({ status: 'waited' }), 2000)),
        ]);
        expect(fast.status).toBe(200); // the link was not held while the file was being sent

        // A second does fill the host, which is allowed two requests at once.
        sockets.push(stalled());
        await new Promise((resolve) => setTimeout(resolve, 100));
        const turned = await manifest(`${host.base}/shl/${link.id}`, { recipient: 'r' });
        expect(turned.status).toBe(503);
        expect(turned.headers.get('retry-after')).toBe('1');
        expect((await call(`${host.base}/healthz`)).status).toBe(200);
        for (const socket of sockets) socket.destroy();
        await new Promise((resolve) => setTimeout(resolve, 200));
        expect((await manifest(`${host.base}/shl/${link.id}`, { recipient: 'r' })).status).toBe(200); // and when they go it takes requests again
      } finally {
        for (const socket of sockets) socket.destroy();
      }
    });
  });

  it('refuses a request that says it is too large before reading it, and cuts off a body that is too large', () =>
    using({ maxFileBytes: 2000 }, async (host) => {
      const link = (await makeLink(host)).json;
      const head = [
        `POST /shl/${link.id}/file HTTP/1.1`,
        `Host: 127.0.0.1:${host.port}`,
        `Authorization: Bearer ${link.manageToken}`,
        'Content-Length: 99999999',
        '',
        '',
      ].join('\r\n');
      const socket = rawRequest(host.port, head);
      const reply = await readSome(socket);
      socket.destroy();
      expect(reply).toMatch(/^HTTP\/1\.1 413/); // refused on the strength of the header alone

      const big = await call(`${host.base}/shl/${link.id}`, { method: 'POST', body: JSON.stringify({ recipient: 'r', pad: 'x'.repeat(5000) }) });
      expect(big.status).toBe(413); // a manifest request is small
    }));

  it('cuts off a connection that is slow to speak, and does not read a header that is too long', () =>
    using({ headersTimeoutSeconds: 1, requestTimeoutSeconds: 30 }, async (host) => {
      const slow = rawRequest(host.port, `GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:${host.port}\r\n`);
      slow.resume(); // a socket nobody reads from never notices that the other end has gone
      const closed = await new Promise<boolean>((resolve) => {
        const timer = setTimeout(() => resolve(false), 8000);
        slow.once('close', () => {
          clearTimeout(timer);
          resolve(true);
        });
      });
      slow.destroy();
      expect(closed, 'a request whose headers never finish was dropped').toBe(true);

      const long = await call(`${host.base}/healthz`, { headers: { 'x-pad': 'x'.repeat(9000) } }).catch((error) => ({ status: error.cause?.code ?? 'refused' }));
      expect(long.status === 431 || typeof long.status === 'string', `a header of nine kilobytes is not taken (${long.status})`).toBe(true);
    }));
});

describe('how much one client may keep', () => {
  it('is so many live links, and a link that ends makes room for another', () =>
    using({ maxLiveLinks: 2, clients: [{ name: 'roomy', token: 'a-roomy-client-token', maxLiveLinks: 3 }] }, async (host) => {
      const first = (await makeLink(host)).json;
      expect((await makeLink(host, { expiresAt: seconds(host) + 60 })).status).toBe(201);
      const refused = await makeLink(host);
      expect(refused.status).toBe(429);
      expect(refused.json.error).toMatch(/2 live links, the most it may have/);
      expect(refused.headers.get('retry-after')).toBeNull(); // it is not a matter of waiting a moment
      expect((await call(`${host.base}/shl/${first.id}`, { method: 'DELETE', token: first.manageToken })).status).toBe(204);
      expect((await makeLink(host)).status).toBe(201); // one switched off
      host.advance(61);
      expect((await makeLink(host)).status).toBe(201); // one expired
      expect((await makeLink(host)).status).toBe(429);
      // Another client is counted on its own, and may be given a limit of its own.
      for (let index = 0; index < 3; index += 1) expect((await makeLink(host, {}, 'a-roomy-client-token')).status).toBe(201);
      expect((await makeLink(host, {}, 'a-roomy-client-token')).status).toBe(429);
    }));

  it('is so many bytes of files on its live links, refused with a 413 that keeps nothing', () =>
    using({ maxStoredBytes: 1500 }, async (host) => {
      const one = (await makeLink(host)).json;
      expect((await putFile(host, one, 'x'.repeat(400))).status).toBe(201); // about 600 bytes encrypted
      expect((await putFile(host, one, 'x'.repeat(400))).status).toBe(201);
      const refused = await putFile(host, (await makeLink(host)).json, 'x'.repeat(400));
      expect(refused.status).toBe(413);
      expect(refused.json.error).toMatch(/more than the 1500 bytes it may keep/);
      expect((await host.host.store.get(one.id))?.files).toHaveLength(2);
      expect((await call(`${host.base}/shl/${one.id}`, { method: 'DELETE', token: one.manageToken })).status).toBe(204);
      expect((await putFile(host, (await makeLink(host)).json, 'x'.repeat(400))).status).toBe(201); // the files of an ended link do not count
    }));

  it('counts the files of a link that has expired until they are deleted', () =>
    using({ maxStoredBytes: 1500 }, async (host) => {
      const soon = (await makeLink(host, { expiresAt: Math.floor(host.now() / 1000) + 10 })).json;
      expect((await putFile(host, soon, 'x'.repeat(400))).status).toBe(201);
      expect((await putFile(host, soon, 'x'.repeat(400))).status).toBe(201);
      host.advance(11);
      expect((await putFile(host, (await makeLink(host)).json, 'x'.repeat(400))).status).toBe(413); // expired, but its files are still kept
      await host.host.sweep();
      expect((await putFile(host, (await makeLink(host)).json, 'x'.repeat(400))).status).toBe(201);
    }));

  it('does not go over the bytes a client may keep with files put at the same moment', async () => {
    const inner = memoryStore();
    // Every upload has passed the first look before any of them is kept.
    const held: Array<() => void> = [];
    let holding = false;
    const store: Store = {
      ...inner,
      update: async (id, change) => {
        if (holding) {
          await new Promise<void>((resolve) => {
            held.push(resolve);
            if (held.length === 8) for (const go of held) go();
          });
        }
        return inner.update(id, change);
      },
    };
    await using({ store, maxStoredBytes: 3000 }, async (host) => {
      const links = await Promise.all(Array.from({ length: 8 }, async () => (await makeLink(host)).json));
      holding = true;
      const puts = await Promise.all(links.map((link) => putFile(host, link, 'x'.repeat(400))));
      expect(puts.filter((put) => put.status === 201)).toHaveLength(4); // about 600 bytes each
      expect(puts.filter((put) => put.status === 413)).toHaveLength(4);
      expect((await inner.usage('admin', Math.floor(host.now() / 1000))).bytes).toBeLessThanOrEqual(3000);
    });
  });

  it('is a limit of the client of the link, kept in the store, which the admin API can change', () =>
    using({ maxStoredBytes: 0 }, async (host) => {
      const made = await call(`${host.base}/admin/clients`, { method: 'POST', token: ADMIN, body: { name: 'small', maxStoredBytes: 1000 } });
      expect(made.status).toBe(201);
      expect(made.json.maxStoredBytes).toBe(1000);
      const link = (await makeLink(host, {}, made.json.token)).json;
      expect((await putFile(host, link, 'x'.repeat(400))).status).toBe(201);
      expect((await putFile(host, link, 'x'.repeat(400))).status).toBe(413);
      const big = await call(`${host.base}/admin/clients/${made.json.id}`, { method: 'PATCH', token: ADMIN, body: { maxStoredBytes: 10_000 } });
      expect(big.status).toBe(200);
      expect((await putFile(host, link, 'x'.repeat(400))).status).toBe(201);
      const wrong = await call(`${host.base}/admin/clients/${made.json.id}`, { method: 'PATCH', token: ADMIN, body: { maxStoredBytes: 1.5 } });
      expect(wrong.status).toBe(400);
      expect(wrong.json.error).toMatch(/maxStoredBytes is a whole number of bytes/);
      // No limit at all, for the admin's links, with 0.
      const admins = (await makeLink(host)).json;
      for (let index = 0; index < 3; index += 1) expect((await putFile(host, admins, 'x'.repeat(400))).status).toBe(201);
    }));
});

describe('what a host says about itself', () => {
  it('says what each answer is, and tells a browser not to keep it or guess at it', async () => {
    await using(async (plain) => {
      const link = await linkWithFile(plain);
      const files = (await manifest(`${plain.base}/shl/${link.id}`, { recipient: 'r' })).json.files;
      const first = await call(files[0].location);
      const second = await call(`${plain.base}/healthz`);
      for (const reply of [first, second, await call(`${plain.base}/nowhere`)]) {
        expect(reply.headers.get('cache-control')).toBe('no-store');
        expect(reply.headers.get('x-content-type-options')).toBe('nosniff');
        expect(reply.headers.get('referrer-policy')).toBe('no-referrer');
        expect(reply.headers.get('content-security-policy')).toMatch(/default-src 'none'/);
      }
      expect(first.headers.get('content-type')).toBe('application/jose');
      expect(first.headers.get('x-request-id')).not.toBe(second.headers.get('x-request-id'));
      expect(second.headers.get('strict-transport-security')).toBeNull(); // plain http says nothing of https
    });
    await using({ publicUrl: 'https://links.example.org' }, async (secure) => {
      expect((await call(`${secure.base}/healthz`)).headers.get('strict-transport-security')).toMatch(/max-age=\d+/);
    });
  });

  it("leaves it to the host which pages may call it, separately for receivers and for owners", () =>
    using({ corsOrigins: ['https://viewer.example'], managementCorsOrigins: ['https://app.example'] }, async (host) => {
      const link = (await makeLink(host)).json;
      const id = `${host.base}/shl/${link.id}`;
      const originOf = (reply: { headers: Headers }) => reply.headers.get('access-control-allow-origin');
      const from = (origin: string) => ({ origin });

      const viewer = await manifest(id, { recipient: 'r' }, from('https://viewer.example'));
      expect(originOf(viewer)).toBe('https://viewer.example');
      expect(viewer.headers.get('vary')).toBe('Origin'); // an answer that depends on who asked says so
      expect(originOf(await manifest(id, { recipient: 'r' }, from('https://other.example')))).toBeNull();

      const app = await call(`${host.base}/shl`, { method: 'POST', token: ADMIN, body: {}, headers: from('https://app.example') });
      expect(originOf(app)).toBe('https://app.example');
      expect(originOf(await call(`${host.base}/shl`, { method: 'POST', token: ADMIN, body: {}, headers: from('https://viewer.example') }))).toBeNull(); // a receiver's page may not make links

      const preflight = (origin: string, method: string) => call(id, { method: 'OPTIONS', headers: { origin, 'access-control-request-method': method } });
      expect(originOf(await preflight('https://viewer.example', 'POST'))).toBe('https://viewer.example');
      expect(originOf(await preflight('https://viewer.example', 'DELETE'))).toBeNull(); // switching a link off is an owner's call
      expect(originOf(await preflight('https://app.example', 'DELETE'))).toBe('https://app.example');
      expect((await preflight('https://evil.example', 'POST')).status).toBe(204); // a refusal is the absence of permission, not an error
    }));

  it('lets a balancer tell whether it is up, whether it can take work, and when it is going', async () => {
    const store = memoryStore();
    let working = true;
    let pings = 0;
    const original = store.ping.bind(store);
    store.ping = async () => {
      pings += 1;
      if (!working) throw new Error('the database is full');
      return original();
    };
    await using({ store, rateLimits: { public: 1 } }, async (host) => {
      expect((await call(`${host.base}/readyz`)).json).toEqual({ status: 'ready' });
      working = false;
      host.advance(1);
      expect((await call(`${host.base}/readyz`)).json).toEqual({ status: 'unavailable' }); // a host that cannot write is not ready
      expect((await call(`${host.base}/healthz`)).status).toBe(200); // though it is still up
      working = true;
      host.advance(1);
      for (let index = 0; index < 5; index += 1) expect((await call(`${host.base}/readyz`)).status).toBe(200); // probes are not limited
      expect(pings, 'probes within a second share one look at the store').toBe(3);

      host.host.drain();
      expect((await call(`${host.base}/readyz`)).json).toEqual({ status: 'draining' });
      expect((await call(`${host.base}/healthz`)).status).toBe(200);
      const refused = await manifest(`${host.base}/shl/${'a'.repeat(43)}`, { recipient: 'r' });
      expect(refused.status).toBe(503);
      expect(refused.headers.get('retry-after')).toBe('1');
    });
  });

  it('tells its counts to whoever holds the metrics token, and to no one if there is none', async () => {
    await using(async (none) => {
      expect((await call(`${none.base}/metrics`, { token: 'metrics-token-of-sixteen' })).status).toBe(404); // a host with no token has no page
    });
    await using({ metricsToken: 'metrics-token-of-sixteen' }, async (host) => {
      expect((await call(`${host.base}/metrics`)).status).toBe(401);
      expect((await call(`${host.base}/metrics`, { token: ADMIN })).status).toBe(401); // the admin token is not the metrics token

      const link = await linkWithFile(host, { passcode: 'p' });
      await manifest(`${host.base}/shl/${link.id}`, { recipient: 'r', passcode: 'p' });
      await manifest(`${host.base}/shl/${link.id}`, { recipient: 'r', passcode: 'wrong' });
      await call(`${host.base}/not/a/page/${'secret'.repeat(5)}`);
      const report = await call(`${host.base}/metrics`, { token: 'metrics-token-of-sixteen' });
      expect(report.status).toBe(200);
      expect(report.headers.get('content-type')).toMatch(/^text\/plain/);
      const lines = report.text.split('\n');
      for (const line of [
        'shl_links_created_total 1',
        'shl_files_stored_total 1',
        'shl_manifest_total{outcome="opened"} 1',
        'shl_manifest_total{outcome="wrong_passcode"} 1',
        'shl_requests_total{route="create",status="201"} 1',
        'shl_requests_total{route="unknown",status="404"} 1',
      ]) {
        expect(lines, report.text).toContain(line);
      }
      expect(report.text).not.toContain('secret'); // a series is named for a route, never for what was asked
      expect(report.text).not.toContain(link.id);
    });
  });
});

describe('where a host keeps its links', () => {
  it('is any store that keeps the promises of one', async () => {
    // A store that is only what the interface says, so that nothing else is asked of one.
    const inner = memoryStore();
    const store: Store = {
      create: (link) => inner.create(link),
      get: (id) => inner.get(id),
      update: (id, change) => inner.update(id, change),
      getFile: (id, name) => inner.getFile(id, name),
      listAccess: (id) => inner.listAccess(id),
      secret: (name) => inner.secret(name),
      sweep: (args) => inner.sweep(args),
      ping: () => inner.ping(),
      close: () => inner.close(),
      listLinks: (clientId, page) => inner.listLinks(clientId, page),
      usage: (clientId, now) => inner.usage(clientId, now),
      createClient: (client) => inner.createClient(client),
      getClient: (id) => inner.getClient(id),
      clientByToken: (hash) => inner.clientByToken(hash),
      listClients: () => inner.listClients(),
      updateClient: (id, change) => inner.updateClient(id, change),
      deleteClient: (id) => inner.deleteClient(id),
    };
    await using({ store }, async (host) => {
      const link = await linkWithFile(host, { passcode: 'p' });
      const files = (await manifest(`${host.base}/shl/${link.id}`, { recipient: 'r', passcode: 'p' })).json.files;
      expect(open((await call(files[0].location)).text, link.key)).toBe(SUMMARY);
      expect((await manifest(`${host.base}/shl/${link.id}`, { recipient: 'r', passcode: 'x' })).status).toBe(401);
      expect((await call(`${host.base}/shl/${link.id}`, { method: 'DELETE', token: link.manageToken })).status).toBe(204);
      expect((await manifest(`${host.base}/shl/${link.id}`, { recipient: 'r', passcode: 'p' })).status).toBe(404);
    });
  });

  it('can be mounted inside a larger Hono app, and asked of without a socket', async () => {
    const host = await createHost({ store: memoryStore(), adminToken: ADMIN, sweepIntervalSeconds: 0, remoteAddress: () => '203.0.113.9' });
    try {
      const parent = new Hono();
      parent.get('/', (c) => c.text('the parent'));
      parent.route('/', host.app);
      expect(await (await parent.request('/')).text()).toBe('the parent');
      const made = await parent.request('/shl', { method: 'POST', headers: { authorization: `Bearer ${ADMIN}` }, body: '{}' });
      expect(made.status).toBe(201);
      const link = (await made.json()) as { id: string; manageToken: string };
      const asked = await parent.request(`/shl/${link.id}`, { method: 'POST', body: JSON.stringify({ recipient: 'r' }) });
      expect(asked.status).toBe(200);
      const seen = await parent.request(`/shl/${link.id}/access`, { headers: { authorization: `Bearer ${link.manageToken}` } });
      expect(((await seen.json()) as { access: Array<{ ip: string }> }).access[0]?.ip).toBe('203.0.113.9'); // the address the host was told of
      expect((await parent.request('/readyz')).status).toBe(200);
    } finally {
      host.close();
    }
  });

  it('is asked for the ticket secret once, so that every process signs alike', async () => {
    const store = memoryStore();
    const first = await startHost({ store });
    const link = await linkWithFile(first);
    const location = (await manifest(`${first.base}/shl/${link.id}`, { recipient: 'r' })).json.files[0].location as string;
    // Another process on the same database: it has the secret the first made, so it honours the ticket.
    const second = await startHost({ store });
    try {
      const there = new URL(location);
      expect((await call(`${second.base}${there.pathname}${there.search}`)).status).toBe(200);
    } finally {
      await second.stop();
      await first.stop();
    }
  });
});
