import { describe, expect, it } from 'vitest';

import { rateLimiter } from '../src/limits.js';
import { PRIVATE_RANGES, addressList, callerKey, callerPrefix, clientAddress } from '../src/util.js';

function clocked() {
  let clock = 1_000_000;
  return { now: () => clock, advance: (seconds: number) => void (clock += seconds * 1000) };
}

describe('a rate limiter', () => {
  it('gives a caller as many requests as the limit allows in a window, and then says when to return', () => {
    const time = clocked();
    const limiter = rateLimiter({ limit: 3, windowSeconds: 60, now: time.now });
    expect([1, 2, 3].map(() => limiter.hit('a').ok)).toEqual([true, true, true]);
    const refused = limiter.hit('a');
    expect(refused.ok).toBe(false);
    expect(refused.retryAfter).toBe(60);
    time.advance(45);
    expect(limiter.hit('a').retryAfter).toBe(15); // the wait shrinks as the window runs out
    expect(limiter.hit('b').ok).toBe(true); // another caller has a count of its own
    time.advance(16);
    expect(limiter.hit('a').ok).toBe(true); // and a new window starts clean
  });

  it('allows everything with a limit of 0', () => {
    const limiter = rateLimiter({ limit: 0 });
    for (let index = 0; index < 1000; index += 1) expect(limiter.hit('a').ok).toBe(true);
    expect(limiter.blocked('a').ok).toBe(true);
    expect(limiter.size).toBe(0); // and keeps nothing
  });

  it('counts only the failures it is told of, for a limit on failures, and blocks when they are used up', () => {
    const time = clocked();
    const limiter = rateLimiter({ limit: 3, windowSeconds: 300, now: time.now });
    for (let index = 0; index < 10; index += 1) expect(limiter.blocked('a').ok).toBe(true); // asking costs nothing
    limiter.hit('a');
    limiter.hit('a');
    expect(limiter.blocked('a').ok).toBe(true); // two of three
    limiter.hit('a');
    const barred = limiter.blocked('a');
    expect(barred.ok).toBe(false); // three of three
    expect(barred.retryAfter).toBeGreaterThan(0);
    expect(barred.retryAfter).toBeLessThanOrEqual(300);
    time.advance(301);
    expect(limiter.blocked('a').ok).toBe(true);
  });

  it('cannot be made to use more memory by callers who make a new key for every request', () => {
    const time = clocked();
    const limiter = rateLimiter({ limit: 5, windowSeconds: 60, now: time.now, maxKeys: 100 });
    for (let index = 0; index < 10_000; index += 1) limiter.hit(`address-${index}`);
    expect(limiter.size).toBeLessThanOrEqual(100);
    // Windows that are over are dropped before a live one is.
    const fresh = rateLimiter({ limit: 5, windowSeconds: 60, now: time.now, maxKeys: 3 });
    fresh.hit('old-1');
    fresh.hit('old-2');
    time.advance(61);
    fresh.hit('live-1');
    fresh.hit('live-2');
    fresh.hit('live-3');
    expect(fresh.blocked('live-1').ok).toBe(true);
    fresh.hit('live-1');
    expect(fresh.size).toBe(3);
  });

  it('forgets no shut-out to make room, when it is told not to, and counts a flood of new keys together', () => {
    const time = clocked();
    const limiter = rateLimiter({ limit: 2, windowSeconds: 300, now: time.now, maxKeys: 3, evict: false });
    limiter.hit('guesser');
    limiter.hit('guesser');
    expect(limiter.blocked('guesser').ok).toBe(false);
    limiter.hit('b');
    limiter.hit('c');
    // Full: a flood of new addresses goes into one window of their own, and the shut-out stays.
    expect(limiter.blocked('newcomer').ok).toBe(true); // nothing counted against a newcomer yet
    for (let index = 0; index < 1000; index += 1) limiter.hit(`flood-${index}`);
    expect(limiter.size).toBe(3);
    expect(limiter.blocked('guesser').ok).toBe(false);
    expect(limiter.blocked('newcomer').ok).toBe(false); // the flood is counted, and shuts new keys out with it
    expect(limiter.blocked('b').ok).toBe(true); // a key it already counts is counted on its own
    time.advance(301);
    expect(limiter.blocked('guesser').ok).toBe(true);
    expect(limiter.blocked('newcomer').ok).toBe(true);
    limiter.hit('newcomer');
    expect(limiter.blocked('newcomer').ok).toBe(true); // counted on its own again, in a window that was over
    expect(limiter.size).toBeLessThanOrEqual(3);
  });

  it('counts a flood by its network when it is full, so that it shuts out no caller of another network', () => {
    const time = clocked();
    let overflowed = 0;
    const limiter = rateLimiter({
      limit: 2,
      windowSeconds: 300,
      now: time.now,
      maxKeys: 3,
      evict: false,
      overflowKey: callerPrefix,
      onOverflow: () => void (overflowed += 1),
    });
    for (const key of ['198.51.100.1', '198.51.100.2', '198.51.100.3']) limiter.hit(key);
    for (let index = 0; index < 1000; index += 1) limiter.hit(callerKey(`2001:db8:1:${(index % 60000).toString(16)}::1`));
    expect(overflowed).toBe(1000);
    expect(limiter.blocked(callerKey('2001:db8:1:ffff::9')).ok).toBe(false); // a newcomer of the flood's /48 is shut out with it
    expect(limiter.blocked(callerKey('2001:db8:2::9')).ok).toBe(true); // one of another network is not
    expect(limiter.blocked('203.0.113.7').ok).toBe(true);
    for (let index = 0; index < 5; index += 1) limiter.hit(`203.0.113.${index + 10}`);
    expect(limiter.blocked('203.0.113.99').ok).toBe(false); // an IPv4 flood is counted by its /24
    expect(limiter.blocked('203.0.114.1').ok).toBe(true);
  });

  it('bounds the windows of networks too', () => {
    const time = clocked();
    const limiter = rateLimiter({ limit: 2, windowSeconds: 300, now: time.now, maxKeys: 3, evict: false, overflowKey: callerPrefix });
    for (let index = 0; index < 3; index += 1) limiter.hit(`198.51.100.${index}`);
    for (let index = 0; index < 10_000; index += 1) limiter.hit(`10.${index >> 8}.${index & 255}.1`);
    expect(limiter.blocked('198.51.100.0').ok).toBe(true); // the keys it counts keep their own windows
    expect(limiter.size).toBe(3);
  });
});

describe('what a caller is counted by', () => {
  it('is its address, or the /64 of an IPv6 one, however it is written', () => {
    expect(callerKey('203.0.113.9')).toBe('203.0.113.9');
    expect(callerKey('2001:db8:1:2::1')).toBe('2001:db8:1:2::/64');
    expect(callerKey('2001:DB8:1:2:ffff:ffff:ffff:ffff')).toBe('2001:db8:1:2::/64');
    expect(callerKey('2001:db8:0:0:1::')).toBe('2001:db8:0:0::/64');
    expect(callerKey('::1')).toBe('0:0:0:0::/64');
    expect(callerKey('64:ff9b::192.0.2.33')).toBe('64:ff9b:0:0::/64');
    expect(callerKey('fe80::1%eth0')).toBe('fe80:0:0:0::/64');
    expect(callerKey('2001:db8:1:3::1')).not.toBe(callerKey('2001:db8:1:2::1'));
    expect(callerKey('')).toBe('');
  });

  it('is grouped by its network when a limiter is full: the /24 of an IPv4 address, the /48 of an IPv6 one', () => {
    expect(callerPrefix('203.0.113.9')).toBe('203.0.113.0/24');
    expect(callerPrefix(callerKey('2001:db8:1:2::1'))).toBe('2001:db8:1::/48');
    expect(callerPrefix(callerKey('2001:db8:1:ffff::1'))).toBe('2001:db8:1::/48');
    expect(callerPrefix('')).toBe('');
  });

  it('believes X-Forwarded-For only from a proxy it was told of', () => {
    const proxies = addressList([...PRIVATE_RANGES]);
    const only = addressList(['10.0.0.5']);
    expect(clientAddress('172.18.0.3', '203.0.113.9', 1, proxies)).toBe('203.0.113.9');
    expect(clientAddress('::ffff:172.18.0.3', '203.0.113.9', 1, proxies)).toBe('203.0.113.9'); // a dual-stack socket's form of it
    expect(clientAddress('fd00::4', '2001:db8::7', 1, proxies)).toBe('2001:db8::7');
    expect(clientAddress('198.51.100.20', '203.0.113.9', 1, proxies)).toBe('198.51.100.20'); // straight from the internet: its own address
    expect(clientAddress('10.0.0.6', '203.0.113.9', 1, only)).toBe('10.0.0.6'); // a private address that is not the proxy
    expect(clientAddress('10.0.0.5', '6.6.6.6, 203.0.113.9', 1, only)).toBe('203.0.113.9'); // what the proxy wrote, not what the caller did
    expect(clientAddress('10.0.0.5', '203.0.113.9', 0, only)).toBe('10.0.0.5'); // no proxies in front
    expect(clientAddress(undefined, '203.0.113.9', 1, proxies)).toBe(''); // no peer is not a proxy
    expect(clientAddress('10.0.0.5', '::::', 1, only)).toBe('10.0.0.5');
  });
});
