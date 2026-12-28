import { createServer, type IncomingMessage, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import type { Duplex } from "node:stream";

import { afterEach, describe, expect, it } from "vitest";
import { WebSocketServer, type WebSocket } from "ws";

import { reconnectTiming, type Client } from "../src/client.js";
import { dialBrowser, OutcomeError, SocketOpenError, UpgradeError } from "../src/index.js";
import { doRequest } from "../src/rest.js";
import { fulfillTask, responseTarget } from "../src/sdc/index.js";
import { openNodeSocket } from "../src/transport-node.js";
import { splitBase } from "../src/url.js";

const ENDPOINT_URL = "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-task-responseEndpoint";

const taskTo = (endpoint: string) => ({
  resourceType: "Task",
  id: "t1",
  extension: [{ url: ENDPOINT_URL, valueUrl: endpoint }],
});

const qr = { resourceType: "QuestionnaireResponse", status: "completed" };

type Seen = { method: string; url: string; authorization: string | null };

/** A client whose REST calls go to a stubbed `fetch`, which records them. */
function stubbed(base = "https://fhir.example/base"): { client: Client; seen: Seen[]; restore: () => void } {
  const seen: Seen[] = [];
  const original = globalThis.fetch;
  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const headers = new Headers(init?.headers);
    seen.push({ method: init?.method ?? "GET", url: String(input), authorization: headers.get("authorization") });
    return new Response("{}", { status: 200 });
  }) as typeof fetch;
  const client = {
    httpOrigin: () => base,
    authToken: async () => "T",
    minTs: () => undefined,
    observeTs: () => undefined,
  } as unknown as Client;
  return { client, seen, restore: () => (globalThis.fetch = original) };
}

describe("SDC responseEndpoint", () => {
  it("refuses an absolute endpoint with no allowlist or approval, before writing anything", async () => {
    const { client, seen, restore } = stubbed();
    try {
      await expect(fulfillTask(client, taskTo("https://evil.example/collect"), qr)).rejects.toThrow(
        /refusing responseEndpoint/,
      );
    } finally {
      restore();
    }
    expect(seen).toEqual([]);
  });

  it("posts to an allowlisted origin without the token unless sendToken is set", async () => {
    const { client, seen, restore } = stubbed();
    try {
      await fulfillTask(client, taskTo("https://receiver.example/QuestionnaireResponse"), qr, {
        allowedOrigins: ["https://receiver.example"],
      });
      await fulfillTask(client, taskTo("https://receiver.example/QuestionnaireResponse"), qr, {
        allowedOrigins: ["https://receiver.example/"],
        sendToken: true,
      });
    } finally {
      restore();
    }
    const posts = seen.filter((call) => new URL(call.url).origin === "https://receiver.example");
    expect(posts).toEqual([
      { method: "POST", url: "https://receiver.example/QuestionnaireResponse", authorization: null },
      { method: "POST", url: "https://receiver.example/QuestionnaireResponse", authorization: "Bearer T" },
    ]);
  });

  it("asks approveEndpoint about an origin not in the allowlist", async () => {
    const { client, seen, restore } = stubbed();
    const asked: string[] = [];
    try {
      await expect(
        fulfillTask(client, taskTo("https://other.example/x"), qr, {
          approveEndpoint: (url) => {
            asked.push(url.href);
            return false;
          },
        }),
      ).rejects.toThrow(/refusing/);
      await fulfillTask(client, taskTo("https://other.example/x"), qr, { approveEndpoint: async () => true });
    } finally {
      restore();
    }
    expect(asked).toEqual(["https://other.example/x"]);
    expect(seen.at(-1)).toEqual({ method: "POST", url: "https://other.example/x", authorization: null });
  });

  it("refuses http: to a host that is not loopback, even when allowlisted", async () => {
    const { client, seen, restore } = stubbed();
    try {
      await expect(
        fulfillTask(client, taskTo("http://receiver.example/x"), qr, { allowedOrigins: ["http://receiver.example"] }),
      ).rejects.toThrow(/cleartext/);
      await fulfillTask(client, taskTo("http://127.0.0.1:9/x"), qr, { allowedOrigins: ["http://127.0.0.1:9"] });
    } finally {
      restore();
    }
    expect(seen.map((call) => call.url)).toEqual([
      "https://fhir.example/base/Task/t1",
      "http://127.0.0.1:9/x",
    ]);
  });

  it("holds a relative endpoint to a resource type on the configured server", async () => {
    for (const bad of [
      "Patient",
      "Task/t1",
      "QuestionnaireResponse/..",
      "QuestionnaireResponse/.",
      "QuestionnaireResponse/%2e%2e",
      "QuestionnaireResponse/a/b",
      "QuestionnaireResponse?_method=DELETE",
      "QuestionnaireResponse#x",
      "../Patient",
      "//evil.example/QuestionnaireResponse",
      "/\\evil.example",
      "",
      "javascript:alert(1)",
      "https://user:pw@receiver.example/x",
    ]) {
      expect(() => responseTarget(bad), bad).toThrow(/refusing/);
    }
    expect(responseTarget("QuestionnaireResponse")).toBe("/QuestionnaireResponse");
    expect(responseTarget("/QuestionnaireResponse/qr-1")).toBe("/QuestionnaireResponse/qr-1");
    expect(responseTarget("Communication", ["Communication"])).toBe("/Communication");

    const { client, seen, restore } = stubbed();
    try {
      await expect(fulfillTask(client, taskTo("Patient/p1/$everything"), qr)).rejects.toThrow(/refusing/);
      expect(seen).toEqual([]);
      await fulfillTask(client, taskTo("QuestionnaireResponse"), qr);
      // The configured server's own URL counts as relative, with the same rules.
      await fulfillTask(client, taskTo("https://fhir.example/base/QuestionnaireResponse"), qr);
      await expect(
        fulfillTask(client, taskTo("https://fhir.example/base/Patient/p1"), qr),
      ).rejects.toThrow(/refusing/);
      await expect(
        fulfillTask(client, taskTo("https://fhir.example/base/QuestionnaireResponse/%2e%2e/Patient"), qr),
      ).rejects.toThrow(/refusing/);
    } finally {
      restore();
    }
    expect(seen.filter((call) => !call.url.endsWith("/Task/t1"))).toEqual([
      { method: "POST", url: "https://fhir.example/base/QuestionnaireResponse", authorization: "Bearer T" },
      { method: "POST", url: "https://fhir.example/base/QuestionnaireResponse", authorization: "Bearer T" },
    ]);
  });
});

describe("cleartext", () => {
  it("refuses http: and ws: to a host that is not loopback unless allowInsecure is set", () => {
    for (const url of ["http://fhir.example", "ws://fhir.example/sync", "http://10.0.0.5:8080", "http://128.0.0.1"]) {
      expect(() => splitBase(url), url).toThrow(/cleartext/);
      expect(() => splitBase(url, { allowInsecure: true }), url).not.toThrow();
    }
    for (const url of [
      "http://localhost:8080",
      "http://app.localhost",
      "http://127.0.0.1:8080",
      "http://127.8.9.10",
      "ws://[::1]:8080",
      "https://fhir.example",
      "wss://fhir.example",
    ]) {
      expect(() => splitBase(url), url).not.toThrow();
    }
  });
});

describe("OutcomeError", () => {
  it("keeps the message short and the whole outcome on the error", () => {
    const outcome = {
      resourceType: "OperationOutcome",
      issue: [{ severity: "error", code: "invalid", diagnostics: "x".repeat(10_000) }],
    };
    const err = new OutcomeError(outcome);
    expect(err.message.length).toBeLessThan(400);
    expect(err.message).toMatch(/^refhir: \{"resourceType":"OperationOutcome"/);
    expect(err.outcome).toEqual(outcome);
  });
});

/** Starts an HTTP server on a fresh port and returns its origin. */
async function listen(server: Server): Promise<string> {
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  return `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
}

describe("redirects", () => {
  const servers: Server[] = [];
  afterEach(async () => {
    for (const server of servers.splice(0)) {
      server.closeAllConnections();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  it("does not send the token to another origin on a REST redirect", async () => {
    const seen: [string, string | null][] = [];
    const other = createServer((req, res) => {
      seen.push([`other${req.url}`, req.headers.authorization ?? null]);
      res.end("{}");
    });
    servers.push(other);
    const otherOrigin = await listen(other);
    const home = createServer((req, res) => {
      seen.push([`home${req.url}`, req.headers.authorization ?? null]);
      if (req.url === "/away") res.writeHead(307, { location: `${otherOrigin}/file` }).end();
      else if (req.url === "/here") res.writeHead(302, { location: "/final" }).end();
      else res.end("{}");
    });
    servers.push(home);
    const homeOrigin = await listen(home);
    const client = {
      httpOrigin: () => homeOrigin,
      authToken: async () => "T",
      minTs: () => undefined,
      observeTs: () => undefined,
    } as unknown as Client;

    await doRequest(client, "GET", "/away");
    await doRequest(client, "GET", "/here");
    expect(seen).toEqual([
      ["home/away", "Bearer T"],
      ["other/file", null],
      ["home/here", "Bearer T"],
      ["home/final", "Bearer T"],
    ]);
  });

  it("does not follow a redirect on the /sync upgrade", async () => {
    let followed = false;
    const other = createServer();
    other.on("upgrade", (_req, socket: Duplex) => {
      followed = true;
      socket.destroy();
    });
    servers.push(other);
    const otherOrigin = await listen(other);
    const home = createServer();
    home.on("upgrade", (_req, socket: Duplex) => {
      socket.write(`HTTP/1.1 302 Found\r\nLocation: ${otherOrigin.replace("http", "ws")}/sync\r\nContent-Length: 0\r\n\r\n`);
      socket.destroy();
    });
    servers.push(home);
    const homeOrigin = await listen(home);
    await expect(openNodeSocket(`${homeOrigin.replace("http", "ws")}/sync`, "T")).rejects.toBeInstanceOf(UpgradeError);
    expect(followed).toBe(false);
  });
});

/** A /sync server that answers every Add with `{ ok: true }`. */
class TinySync {
  readonly upgrades: { url: string; protocols: string | undefined }[] = [];
  /** Whether upgrade n (from 1) is turned away with 401. */
  refuse: (n: number) => boolean = () => false;
  url = "";
  private readonly http = createServer();
  private readonly wss = new WebSocketServer({
    noServer: true,
    handleProtocols: (protocols) => (protocols.has("refhir.sync") ? "refhir.sync" : false),
  });

  constructor() {
    this.http.on("upgrade", (req: IncomingMessage, socket: Duplex, head) => {
      this.upgrades.push({ url: req.url ?? "", protocols: req.headers["sec-websocket-protocol"] });
      if (this.refuse(this.upgrades.length)) {
        socket.write("HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        socket.destroy();
        return;
      }
      this.wss.handleUpgrade(req, socket, head, (ws) => this.serve(ws));
    });
  }

  async start(): Promise<void> {
    this.url = await listen(this.http);
  }

  async stop(): Promise<void> {
    for (const ws of this.wss.clients) ws.terminate();
    this.http.closeAllConnections();
    await new Promise<void>((resolve) => this.http.close(() => resolve()));
  }

  dropAll(): void {
    for (const ws of this.wss.clients) ws.terminate();
  }

  private serve(ws: WebSocket): void {
    let version = 0;
    ws.on("message", (data) => {
      const msg = JSON.parse(data.toString()) as { type: string; modifications?: { queryId: number }[] };
      if (msg.type !== "ModifyQuerySet") return;
      const modifications = (msg.modifications ?? []).map((mod) => ({
        type: "QueryUpdated",
        queryId: mod.queryId,
        value: { ok: true },
      }));
      ws.send(JSON.stringify({ type: "Transition", startVersion: version, endVersion: ++version, modifications }));
    });
  }
}

describe("browser /sync token", () => {
  let server: TinySync | null = null;
  const saved = { ...reconnectTiming };
  afterEach(async () => {
    Object.assign(reconnectTiming, saved);
    await server?.stop();
    server = null;
  });

  it("sends the token as a subprotocol, not in the URL", async () => {
    server = new TinySync();
    await server.start();
    const client = await dialBrowser(server.url, { token: "eyJh.eyJz.sig-_~" });
    await client.close();
    expect(server.upgrades).toEqual([
      { url: "/sync", protocols: "refhir.sync, refhir.bearer.eyJh.eyJz.sig-_~" },
    ]);
  });

  it("puts the token in the query only when tokenInQuery is set", async () => {
    server = new TinySync();
    await server.start();
    const client = await dialBrowser(server.url, { token: "a/b=", tokenInQuery: true });
    await client.close();
    expect(server.upgrades).toEqual([{ url: "/sync?access_token=a%2Fb%3D", protocols: undefined }]);
  });

  it("refuses a token a subprotocol cannot carry", async () => {
    server = new TinySync();
    await server.start();
    await expect(dialBrowser(server.url, { token: "a/b=" })).rejects.toThrow(/tokenInQuery/);
    expect(server.upgrades).toEqual([]);
  });

  it("ends the session after repeated closes before open", async () => {
    Object.assign(reconnectTiming, { baseMs: 1, capMs: 5, maxFailedOpens: 5 });
    server = new TinySync();
    await server.start();
    server.refuse = (n) => n > 1;
    const client = await dialBrowser(server.url, { token: "T" });
    const watch = await client.watch("Patient/search", {});
    const next = watch.next();
    server.dropAll();
    await expect(next).rejects.toBeInstanceOf(SocketOpenError);
    expect(client.connected).toBe(false);
    // Node's WebSocket sends a refused upgrade twice; a browser sends it once.
    const dials = server.upgrades.length;
    expect(dials).toBeGreaterThanOrEqual(1 + 5);
    expect(dials).toBeLessThanOrEqual(1 + 2 * 5);
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(server.upgrades.length).toBe(dials);
  }, 10_000);
});

describe("node heartbeat", () => {
  const servers: Server[] = [];
  const held: Duplex[] = [];
  const wsServers: WebSocketServer[] = [];
  afterEach(async () => {
    for (const socket of held.splice(0)) socket.destroy();
    for (const wss of wsServers.splice(0)) for (const ws of wss.clients) ws.terminate();
    for (const server of servers.splice(0)) {
      server.closeAllConnections();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    }
  });

  async function wsServer(autoPong: boolean): Promise<string> {
    const http = createServer();
    const wss = new WebSocketServer({ server: http, autoPong });
    wsServers.push(wss);
    servers.push(http);
    return `${(await listen(http)).replace("http", "ws")}/sync`;
  }

  it("ends a socket whose server stops answering pings", async () => {
    const url = await wsServer(false);
    const socket = await openNodeSocket(url, undefined, { pingIntervalMs: 20, pongTimeoutMs: 40 });
    const closed = await new Promise<boolean>((resolve) => {
      socket.onClose(() => resolve(true));
      setTimeout(() => resolve(false), 2000);
    });
    expect(closed).toBe(true);
  });

  it("keeps a socket whose server answers pings", async () => {
    const url = await wsServer(true);
    const socket = await openNodeSocket(url, undefined, { pingIntervalMs: 20, pongTimeoutMs: 40 });
    const closed = await new Promise<boolean>((resolve) => {
      socket.onClose(() => resolve(true));
      setTimeout(() => resolve(false), 300);
    });
    socket.close();
    expect(closed).toBe(false);
  });

  it("gives up on a handshake the server never answers", async () => {
    const http = createServer();
    http.on("upgrade", (_req, socket: Duplex) => held.push(socket));
    servers.push(http);
    const url = `${(await listen(http)).replace("http", "ws")}/sync`;
    await expect(openNodeSocket(url, undefined, { handshakeTimeoutMs: 100 })).rejects.toThrow(/timed out/i);
  }, 10_000);
});
