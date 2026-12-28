/** True for localhost, *.localhost, 127.0.0.0/8 and [::1]. */
export function isLoopback(hostname: string): boolean {
  const host = hostname.toLowerCase();
  if (host === "localhost" || host.endsWith(".localhost")) return true;
  if (host === "[::1]") return true;
  return /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(host);
}

/** Refuse `http:` and `ws:` to a host that is not loopback, unless `allowInsecure` is set. */
export function checkCleartext(url: URL, allowInsecure: boolean | undefined): void {
  if (allowInsecure) return;
  if (url.protocol !== "http:" && url.protocol !== "ws:") return;
  if (isLoopback(url.hostname)) return;
  throw new Error(
    `refhir: refusing cleartext ${url.protocol}// to ${url.hostname}; use https:, or set allowInsecure`,
  );
}

export function splitBase(
  baseURL: string,
  options: { allowInsecure?: boolean } = {},
): { httpBase: string; wsURL: string } {
  const parsed = new URL(baseURL);
  const scheme = parsed.protocol.replace(":", "");
  if (!["http", "https", "ws", "wss"].includes(scheme)) {
    throw new Error(`refhir: unsupported scheme ${scheme}`);
  }
  checkCleartext(parsed, options.allowInsecure);

  const ws = new URL(parsed.toString());
  if (ws.protocol === "http:") ws.protocol = "ws:";
  else if (ws.protocol === "https:") ws.protocol = "wss:";

  let path = ws.pathname.replace(/\/$/, "");
  if (!path.endsWith("/sync")) {
    path = path === "" ? "/sync" : `${path}/sync`;
  }
  ws.pathname = path;
  ws.search = "";
  ws.hash = "";

  const http = new URL(ws.toString());
  if (http.protocol === "ws:") http.protocol = "http:";
  else if (http.protocol === "wss:") http.protocol = "https:";
  http.pathname = http.pathname.replace(/\/sync$/, "") || "/";

  const httpBase = http.toString().replace(/\/$/, "");
  return { httpBase, wsURL: ws.toString() };
}

/** Puts the token in `?access_token=` on `/sync`, for a server without the subprotocol. */
export function attachAccessToken(wsURL: string, token?: string): string {
  if (!token) return wsURL;
  const url = new URL(wsURL);
  url.searchParams.set("access_token", token);
  return url.toString();
}

/** The subprotocol the server selects when it accepts the bearer subprotocol. */
export const SYNC_PROTOCOL = "refhir.sync";
const BEARER_PROTOCOL_PREFIX = "refhir.bearer.";

/** RFC 7230 tchar: the characters a `Sec-WebSocket-Protocol` value can hold. */
const TOKEN_CHARS = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;

/** The protocols that carry `token` on the `/sync` upgrade, or null when it cannot be carried. */
export function bearerProtocols(token: string): string[] | null {
  if (!TOKEN_CHARS.test(token)) return null;
  return [SYNC_PROTOCOL, `${BEARER_PROTOCOL_PREFIX}${token}`];
}
