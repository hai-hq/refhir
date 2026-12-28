import { Client, tokenSource, type DialOptions } from "./client.js";
import { isBrowser } from "./runtime.js";
import { browserTransport } from "./transport-browser.js";
import { splitBase } from "./url.js";

export { isBrowser };

export async function dial(baseURL: string, options: DialOptions = {}): Promise<Client> {
  if (options.runtime === "node") {
    throw new Error("refhir: the browser build does not include the Node WebSocket transport");
  }
  const { httpBase, wsURL } = splitBase(baseURL, { allowInsecure: options.allowInsecure });
  return Client.connect(
    httpBase,
    wsURL,
    tokenSource(options.token),
    browserTransport({ tokenInQuery: options.tokenInQuery }),
    { readYourWrites: options.readYourWrites },
  );
}

export async function dialBrowser(
  baseURL: string,
  options: Omit<DialOptions, "runtime"> = {},
): Promise<Client> {
  return dial(baseURL, { ...options, runtime: "browser" });
}
