/**
 * ReFHIR TypeScript client: `/sync` session for live queries and mutations.
 *
 * Node uses `ws` with Authorization on upgrade. The browser build uses native
 * WebSocket and carries the token in the `refhir.bearer.` subprotocol.
 */
export { Client } from "./client.js";
export type { CallOptions, DialOptions, TokenSource, WriteOptions } from "./client.js";
export { fingerprint } from "./assume.js";
export type { Assumption } from "./assume.js";
export { decimalText, parseJSON, stringifyJSON, withDecimal } from "./decimal.js";
export { attachAccessToken } from "./url.js";
export {
  OutcomeError,
  HttpError,
  UpgradeError,
  QueryError,
  NotSentError,
  DisconnectedError,
  SocketOpenError,
} from "./errors.js";
export { Watch } from "./watch.js";
export type { Args, JsonValue } from "./types.js";

export {
  search,
  read,
  query,
  create,
  update,
  deleteResource,
  transaction,
} from "./helpers.js";

export {
  metadata,
  doRequest,
  requestWithHeaders,
  COMMIT_TS_HEADER,
  MIN_TS_HEADER,
} from "./rest.js";
export type { RestResponse } from "./rest.js";
