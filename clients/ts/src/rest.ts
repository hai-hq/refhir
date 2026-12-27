import { HttpError } from "./errors.js";
import type { Client } from "./client.js";
import type { JsonValue } from "./types.js";

export async function metadata(client: Client): Promise<JsonValue> {
  const body = await doRequest(client, "GET", "/metadata");
  return JSON.parse(new TextDecoder().decode(body)) as JsonValue;
}

/** Response header carrying the commit (or read snapshot) timestamp. */
export const COMMIT_TS_HEADER = "X-Refhir-Commit-Ts";
/** Request header asking a replica to catch up to a timestamp before answering a read. */
export const MIN_TS_HEADER = "X-Refhir-Min-Ts";

/** Response body plus headers from one REST call. */
export type RestResponse = {
  status: number;
  headers: Headers;
  body: Uint8Array;
};

/**
 * One HTTP call, returning only the body. With read-your-writes on (the
 * default), the request carries `X-Refhir-Min-Ts` and the response's
 * `X-Refhir-Commit-Ts` feeds `client.lastCommitTs`.
 */
export async function doRequest(
  client: Client,
  method: string,
  path: string,
  body?: Uint8Array,
): Promise<Uint8Array> {
  return (await requestWithHeaders(client, method, path, body)).body;
}

/**
 * Like `doRequest` but also returns the status and response headers.
 * Non-2xx responses still throw `HttpError`. In browsers, `headers` only holds
 * what the server lists in `Access-Control-Expose-Headers`.
 */
export async function requestWithHeaders(
  client: Client,
  method: string,
  path: string,
  body?: Uint8Array,
): Promise<RestResponse> {
  const base = client.httpOrigin();
  const url = path.startsWith("/") ? `${base}${path}` : `${base}/${path}`;
  const headers: Record<string, string> = {
    Accept: "application/fhir+json",
  };
  if (body) headers["Content-Type"] = "application/fhir+json";
  const token = await client.authToken();
  if (token) headers.Authorization = `Bearer ${token}`;
  const minTs = client.minTs();
  if (minTs !== undefined) headers[MIN_TS_HEADER] = minTs.toString();

  const response = await fetchKeepingToken(url, {
    method,
    headers,
    body: toFetchBody(body),
  });
  const data = new Uint8Array(await response.arrayBuffer());
  client.observeTs(response.headers.get(COMMIT_TS_HEADER));
  if (response.status < 200 || response.status >= 300) {
    throw new HttpError(response.status, data);
  }
  return { status: response.status, headers: response.headers, body: data };
}

const MAX_REDIRECTS = 5;

/**
 * `fetch` that never sends `Authorization` to another origin on a redirect. In Node it follows
 * redirects itself, so it does not rest on the bundled undici version. Browsers drop the header on
 * a cross-origin redirect themselves, as the Fetch standard says.
 */
export async function fetchKeepingToken(
  url: string,
  init: { method: string; headers: Record<string, string>; body?: BodyInit },
): Promise<Response> {
  const hasToken = Object.keys(init.headers).some((name) => name.toLowerCase() === "authorization");
  if (!hasToken || !runsInNode()) return fetch(url, init);
  let current = new URL(url);
  let { method, body } = init;
  const headers = { ...init.headers };
  for (let hop = 0; ; hop++) {
    const response = await fetch(current, { method, headers, body, redirect: "manual" });
    const location = response.headers.get("location");
    if (!REDIRECTS.has(response.status) || !location) return response;
    if (hop >= MAX_REDIRECTS) throw new Error("refhir: too many redirects");
    await response.body?.cancel();
    const next = new URL(location, current);
    if (next.origin !== current.origin) {
      for (const name of Object.keys(headers)) {
        if (name.toLowerCase() === "authorization") delete headers[name];
      }
    }
    if (response.status === 303 || (method === "POST" && response.status !== 307 && response.status !== 308)) {
      method = method === "HEAD" ? "HEAD" : "GET";
      body = undefined;
      for (const name of Object.keys(headers)) {
        if (name.toLowerCase() === "content-type") delete headers[name];
      }
    }
    current = next;
  }
}

const REDIRECTS = new Set([301, 302, 303, 307, 308]);

function runsInNode(): boolean {
  return typeof process !== "undefined" && typeof process.versions?.node === "string";
}

function toFetchBody(body?: Uint8Array): BodyInit | undefined {
  if (!body) return undefined;
  const bytes = new Uint8Array(body);
  if (typeof Blob !== "undefined") {
    return new Blob([bytes]);
  }
  return Buffer.from(bytes);
}
