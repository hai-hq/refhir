import WebSocket from "ws";

import { parseRetryAfter, UpgradeError } from "./errors.js";
import type { SocketConnection } from "./socket.js";

export type NodeSocketOptions = {
  /** How often to ping the server. */
  pingIntervalMs?: number;
  /** How long to wait for a pong before the socket is ended as dead. */
  pongTimeoutMs?: number;
  /** How long the opening handshake may take. */
  handshakeTimeoutMs?: number;
};

const PING_INTERVAL_MS = 25_000;
const PONG_TIMEOUT_MS = 10_000;
const HANDSHAKE_TIMEOUT_MS = 10_000;

export async function openNodeSocket(
  wsURL: string,
  token?: string,
  options: NodeSocketOptions = {},
): Promise<SocketConnection> {
  const headers: Record<string, string> = {};
  if (token) headers.Authorization = `Bearer ${token}`;
  const socket = new WebSocket(wsURL, {
    headers,
    // A redirect would carry the Authorization header to wherever it points.
    followRedirects: false,
    handshakeTimeout: options.handshakeTimeoutMs ?? HANDSHAKE_TIMEOUT_MS,
  });
  await new Promise<void>((resolve, reject) => {
    socket.once("open", () => resolve());
    // The server answered the handshake with an HTTP error: say which, so the client can tell a
    // token that will never work (401) from a server that is busy (429) or down.
    socket.once("unexpected-response", (req, res) => {
      const header = res.headers["retry-after"];
      const retryAfter = parseRetryAfter(Array.isArray(header) ? header[0] : header);
      reject(new UpgradeError(res.statusCode ?? 0, retryAfter));
      req.destroy();
    });
    socket.once("error", (err) => reject(err));
  });
  return wrapNode(socket, options);
}

function wrapNode(socket: WebSocket, options: NodeSocketOptions): SocketConnection {
  let onMessage: ((text: string) => void) | null = null;
  let onClose: (() => void) | null = null;
  const pongTimeout = options.pongTimeoutMs ?? PONG_TIMEOUT_MS;
  let deadline: ReturnType<typeof setTimeout> | null = null;
  const heartbeat = setInterval(() => {
    if (deadline || socket.readyState !== WebSocket.OPEN) return;
    // A half-open connection never answers: end it so that the client dials again.
    deadline = setTimeout(() => socket.terminate(), pongTimeout);
    deadline.unref?.();
    socket.ping();
  }, options.pingIntervalMs ?? PING_INTERVAL_MS);
  heartbeat.unref?.();
  const stopHeartbeat = () => {
    clearInterval(heartbeat);
    if (deadline) clearTimeout(deadline);
    deadline = null;
  };
  const onPong = () => {
    if (deadline) clearTimeout(deadline);
    deadline = null;
  };
  socket.on("pong", onPong);
  socket.on("message", (data) => onMessage?.(data.toString()));
  socket.on("close", () => {
    stopHeartbeat();
    onClose?.();
  });
  // Errors after open are followed by close.
  socket.on("error", () => undefined);
  return {
    get readyState() {
      return socket.readyState;
    },
    send(text: string) {
      socket.send(text);
    },
    close() {
      stopHeartbeat();
      socket.close();
    },
    terminate() {
      stopHeartbeat();
      socket.terminate();
    },
    onMessage(handler) {
      onMessage = handler;
    },
    onClose(handler) {
      onClose = handler;
    },
    removeListeners() {
      stopHeartbeat();
      socket.removeAllListeners();
      socket.on("error", () => undefined);
      onMessage = null;
      onClose = null;
    },
  };
}
