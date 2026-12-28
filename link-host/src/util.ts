import { createHash, timingSafeEqual } from 'node:crypto';
import { BlockList, isIP } from 'node:net';

export const sha256 = (text: string): Buffer => createHash('sha256').update(text).digest();
export const base64url = (bytes: Uint8Array): string => Buffer.from(bytes).toString('base64url');

/** Two secrets, compared by their digests, which are the same length, in constant time. */
export const same = (a: string, b: string): boolean => timingSafeEqual(sha256(a), sha256(b));

/** Addresses and ranges (`203.0.113.7`, `10.0.0.0/8`, `2001:db8::/32`) as something to ask of. */
export function addressList(entries: string[], what = 'an address list'): (ip: string) => boolean {
  const list = new BlockList();
  for (const entry of entries) {
    const [address = '', prefix, ...extra] = String(entry).trim().split('/');
    const family = isIP(address);
    const length = prefix === undefined ? undefined : Number(prefix);
    const widest = family === 6 ? 128 : 32;
    if (!family || extra.length || (length !== undefined && (!Number.isInteger(length) || length < 0 || length > widest))) {
      throw new Error(`${what}: ${entry} is not an address or a range such as 10.0.0.0/8`);
    }
    const kind = family === 6 ? 'ipv6' : 'ipv4';
    if (length === undefined) list.addAddress(address, kind);
    else list.addSubnet(address, length, kind);
  }
  return (ip) => {
    const family = isIP(ip);
    return Boolean(family) && list.check(ip, family === 6 ? 'ipv6' : 'ipv4');
  };
}

const ADDRESS = /^[0-9a-fA-F:.]{2,45}$/;

/** Where a proxy in front usually is, when the host is not told: loopback, and the private ranges a
 * container network or a balancer in the same network has an address in. */
export const PRIVATE_RANGES = Object.freeze(['127.0.0.0/8', '::1/128', '10.0.0.0/8', '172.16.0.0/12', '192.168.0.0/16', 'fc00::/7']);

const unmapped = (address: string | undefined) => (address ?? '').trim().replace(/^::ffff:(?=\d+\.\d+\.\d+\.\d+$)/i, '');

/**
 * The address a request came from. With `trustProxy` proxies in front, and a direct peer that
 * `trusted` says is one of them, it is the one that many places from the right of
 * `X-Forwarded-For`, which is the part each proxy writes: what a caller wrote before that is not
 * believed, and nonsense is taken to be the proxy itself. A caller that reaches the host without
 * going through a trusted proxy is the address it came from, whatever header it sent.
 */
export function clientAddress(peer: string | undefined, forwarded: string | undefined, trustProxy: number, trusted: (ip: string) => boolean): string {
  const direct = unmapped(peer);
  if (!trustProxy || !trusted(direct)) return direct;
  const chain = String(forwarded ?? '')
    .split(',')
    .map((part) => part.trim())
    .filter(Boolean);
  const claimed = unmapped(chain[chain.length - trustProxy]);
  return ADDRESS.test(claimed) && isIP(claimed) ? claimed : direct;
}

// The eight 16-bit groups of an IPv6 address that `isIP` has said is one.
function groups(address: string): number[] {
  let text = address.toLowerCase().replace(/%.*$/, '');
  const dotted = /(\d+)\.(\d+)\.(\d+)\.(\d+)$/.exec(text);
  if (dotted) {
    const [a, b, c, d] = dotted.slice(1).map(Number) as [number, number, number, number];
    text = `${text.slice(0, dotted.index)}${((a << 8) | b).toString(16)}:${((c << 8) | d).toString(16)}`;
  }
  const [left = '', right] = text.split('::');
  const head = left ? left.split(':') : [];
  const tail = right ? right.split(':') : [];
  const fill = right === undefined ? 0 : 8 - head.length - tail.length;
  return [...head, ...Array<string>(fill).fill('0'), ...tail].map((group) => parseInt(group, 16));
}

/**
 * What a caller is counted by, for a rate limit or a shut-out: its address, or for IPv6 the /64 it
 * is in, which is what one machine is usually given, so that walking through the addresses of one
 * network is still one caller.
 */
export function callerKey(ip: string): string {
  if (isIP(ip) !== 6) return ip;
  return `${groups(ip)
    .slice(0, 4)
    .map((group) => group.toString(16))
    .join(':')}::/64`;
}

/**
 * The network a caller key is in: the /24 of an IPv4 address, or the /48 of an IPv6 one. A limiter
 * that is full counts new callers by it.
 */
export function callerPrefix(key: string): string {
  const v6 = /^([0-9a-f]+):([0-9a-f]+):([0-9a-f]+):[0-9a-f]+::\/64$/.exec(key);
  if (v6) return `${v6[1]}:${v6[2]}:${v6[3]}::/48`;
  const v4 = /^(\d+\.\d+\.\d+)\.\d+$/.exec(key);
  return v4 ? `${v4[1]}.0/24` : key;
}
