import type { Args, JsonValue } from "./types.js";

/**
 * A query a write rests on and the fingerprint of the result it relied on. The server runs the query
 * again in the write's own transaction and refuses the write if the result has changed: an
 * `OutcomeError` whose issue code is `conflict` (HTTP 412 over REST). Take one from a live query
 * with `watch.assumption()`, or build one for a query read some other way.
 */
export type Assumption = {
  /** `{resourceType}/search` or `{resourceType}/read`. */
  udfPath: string;
  /** The query's arguments, as `watch` takes them. */
  args: Args;
  /** `fingerprint()` of the result relied on. */
  fingerprint: string;
};

type Shape = {
  resourceType?: string;
  id?: string;
  meta?: { versionId?: string };
  entry?: { resource?: Shape; search?: { mode?: string } }[];
};

function line(resource: Shape): string {
  return `${resource.resourceType ?? ""}/${resource.id ?? ""}@${resource.meta?.versionId ?? ""}`;
}

/**
 * The fingerprint of a query result, as the server computes it: the SHA-256, in lowercase hex, of a
 * line `{resourceType}/{id}@{meta.versionId}` for each resource in it, sorted and joined with `\n`.
 * The resources of a Bundle are its entries' (an entry whose `search.mode` is `outcome` is not one);
 * any other result is the one resource it is. `null` (nothing read, or a read of a resource that is
 * not there) has none.
 *
 * It uses Web Crypto (`crypto.subtle`), which Node 20 has and a browser has on a secure origin
 * (`https:` or `localhost`).
 */
export async function fingerprint(result: JsonValue | null): Promise<string> {
  const shape = (result ?? {}) as Shape;
  const lines: string[] = [];
  if (shape.resourceType === "Bundle") {
    for (const entry of shape.entry ?? []) {
      if (entry.search?.mode === "outcome" || !entry.resource) continue;
      lines.push(line(entry.resource));
    }
  } else if (shape.resourceType) {
    lines.push(line(shape));
  }
  // Sorted by UTF-16 code unit; the server sorts by byte. They agree for the ASCII that resource
  // types, FHIR ids and version ids are made of.
  lines.sort();
  const subtle = globalThis.crypto?.subtle;
  if (!subtle) {
    throw new Error(
      "refhir: fingerprint needs Web Crypto (crypto.subtle), which a browser has only on https: or localhost",
    );
  }
  const digest = await subtle.digest("SHA-256", new TextEncoder().encode(lines.join("\n")));
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join("");
}
