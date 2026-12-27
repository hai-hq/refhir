import { SocketOpenError } from "./errors.js";
import type { SocketConnection } from "./socket.js";
import { attachAccessToken, bearerProtocols } from "./url.js";

export type BrowserSocketOptions = {
  /** Send the token as `?access_token=` instead of the `refhir.bearer.` subprotocol. */
  tokenInQuery?: boolean;
};

/** Opens browser sockets that carry the token as a subprotocol, or in the query when asked. */
export function browserTransport(
  options: BrowserSocketOptions = {},
): (wsURL: string, token?: string) => Promise<SocketConnection> {
  return (wsURL, token) => openBrowserSocket(wsURL, token, options);
}

export async function openBrowserSocket(
  wsURL: string,
  token?: string,
  options: BrowserSocketOptions = {},
): Promise<SocketConnection> {
  let socket: WebSocket;
  if (!token) {
    socket = new WebSocket(wsURL);
  } else if (options.tokenInQuery) {
    socket = new WebSocket(attachAccessToken(wsURL, token));
  } else {
    const protocols = bearerProtocols(token);
    if (!protocols) {
      throw new Error(
        "refhir: the token has characters a WebSocket subprotocol cannot carry; set tokenInQuery",
      );
    }
    socket = new WebSocket(wsURL, protocols);
  }
  await new Promise<void>((resolve, reject) => {
    socket.addEventListener("open", () => resolve(), { once: true });
    socket.addEventListener("error", () => reject(new SocketOpenError()), { once: true });
    socket.addEventListener("close", () => reject(new SocketOpenError()), { once: true });
  });
  return wrapBrowser(socket);
}

function wrapBrowser(socket: WebSocket): SocketConnection {
  let onMessage: ((text: string) => void) | null = null;
  let onClose: (() => void) | null = null;
  socket.addEventListener("message", (ev) => {
    if (typeof ev.data === "string") onMessage?.(ev.data);
    else onMessage?.(new TextDecoder().decode(ev.data as ArrayBuffer));
  });
  socket.addEventListener("close", () => onClose?.());
  return {
    get readyState() {
      return socket.readyState;
    },
    send(text: string) {
      socket.send(text);
    },
    close() {
      socket.close();
    },
    terminate() {
      socket.close();
    },
    onMessage(handler) {
      onMessage = handler;
    },
    onClose(handler) {
      onClose = handler;
    },
    removeListeners() {
      onMessage = null;
      onClose = null;
    },
  };
}
