import type { Client } from "../client.js";
import { clip, HttpError } from "../errors.js";
import { doRequest, fetchKeepingToken } from "../rest.js";
import { checkCleartext } from "../url.js";
import type { JsonValue } from "../types.js";
import { responseEndpoint, taskOutput } from "./render.js";

type JsonObject = { [key: string]: JsonValue };

export type BehaviorEngine = (questionnaire: string, response: string) => string;

let behaviorEngine: BehaviorEngine | null = null;

/** Install the wasm `behavior_json` export. The server `$behavior` operation is the fallback. */
export function useBehaviorEngine(engine: BehaviorEngine | null) {
  behaviorEngine = engine;
}

async function post(client: Client, path: string, body: JsonValue): Promise<JsonObject> {
  const bytes = await doRequest(client, "POST", path, new TextEncoder().encode(JSON.stringify(body)));
  return JSON.parse(new TextDecoder().decode(bytes)) as JsonObject;
}

async function put(client: Client, path: string, body: JsonValue): Promise<JsonObject> {
  const bytes = await doRequest(client, "PUT", path, new TextEncoder().encode(JSON.stringify(body)));
  return JSON.parse(new TextDecoder().decode(bytes)) as JsonObject;
}

export function populate(client: Client, questionnaire: JsonValue, subject?: string): Promise<JsonObject> {
  return post(client, "/Questionnaire/$populate", {
    resourceType: "Parameters",
    parameter: [
      { name: "questionnaire", resource: questionnaire },
      ...(subject ? [{ name: "subject", valueString: subject }] : []),
    ],
  });
}

export function assemble(client: Client, questionnaire: JsonValue): Promise<JsonObject> {
  return post(client, "/Questionnaire/$assemble", questionnaire);
}

export function extract(client: Client, response: JsonValue): Promise<JsonObject> {
  return post(client, "/QuestionnaireResponse/$extract", response);
}

export function nextQuestion(client: Client, response: JsonValue): Promise<JsonObject> {
  return post(client, "/Questionnaire/$next-question", response);
}

export async function behavior(
  client: Client,
  questionnaire: JsonValue,
  response: JsonValue,
): Promise<JsonObject> {
  if (behaviorEngine) {
    return JSON.parse(behaviorEngine(JSON.stringify(questionnaire), JSON.stringify(response))) as JsonObject;
  }
  return post(client, "/Questionnaire/$behavior", { questionnaire, response });
}

export function saveResponse(client: Client, response: JsonObject): Promise<JsonObject> {
  const id = typeof response.id === "string" ? response.id : "";
  if (id) return put(client, `/QuestionnaireResponse/${id}`, response);
  return post(client, "/QuestionnaireResponse", response);
}

/** Submit a completed response to a Form Receiver or Form Archiver. */
export function submitResponse(client: Client, response: JsonObject): Promise<JsonObject> {
  return saveResponse(client, { ...response, status: "completed" });
}

/** Where `fulfillTask` may send the response, beyond the default. */
export type FulfillOptions = {
  /** Origins, such as `https://receiver.example`, that an absolute `responseEndpoint` may name. */
  allowedOrigins?: string[];
  /** Approves an absolute `responseEndpoint` whose origin is not in `allowedOrigins`. */
  approveEndpoint?: (url: URL) => boolean | Promise<boolean>;
  /** Send the client's bearer token to an approved absolute endpoint. Default: false. */
  sendToken?: boolean;
  /** Resource types a relative `responseEndpoint` may name. Default: `["QuestionnaireResponse"]`. */
  resourceTypes?: string[];
  /** Allow an `http:` endpoint on a host that is not loopback. Default: false. */
  allowInsecure?: boolean;
};

const RELATIVE_TARGET = /^\/?([A-Z][A-Za-z]{0,63})(?:\/([A-Za-z0-9\-.]{1,64}))?$/;

/**
 * The path (`/Type` or `/Type/id`) or absolute URL a Task `responseEndpoint` names. Throws for
 * anything else, such as `..`, a query, or a type not in `resourceTypes`.
 */
export function responseTarget(endpoint: string, resourceTypes: string[] = ["QuestionnaireResponse"]): string {
  if (/^[A-Za-z][A-Za-z0-9+.-]*:/.test(endpoint)) {
    let url: URL;
    try {
      url = new URL(endpoint);
    } catch {
      throw refused(endpoint);
    }
    if ((url.protocol !== "https:" && url.protocol !== "http:") || url.username || url.password) {
      throw refused(endpoint);
    }
    return url.href;
  }
  const match = RELATIVE_TARGET.exec(endpoint);
  if (!match || !resourceTypes.includes(match[1]!) || match[2] === "." || match[2] === "..") {
    throw refused(endpoint);
  }
  return match[2] ? `/${match[1]}/${match[2]}` : `/${match[1]}`;
}

function refused(endpoint: string): Error {
  return new Error(`refhir: refusing responseEndpoint ${clip(JSON.stringify(endpoint))}`);
}

type Target = { path: string } | { url: URL; token: boolean };

/** Decide where the response goes, before anything is written. */
async function resolveTarget(client: Client, endpoint: string, options: FulfillOptions): Promise<Target> {
  const types = options.resourceTypes ?? ["QuestionnaireResponse"];
  const target = responseTarget(endpoint, types);
  if (target.startsWith("/")) return { path: target };
  const url = new URL(target);
  // An endpoint on the client's own server is held to the rules for a relative one.
  const base = new URL(client.httpOrigin());
  const prefix = base.pathname.replace(/\/$/, "");
  if (url.origin === base.origin && url.pathname.startsWith(`${prefix}/`) && !url.search && !url.hash) {
    return { path: responseTarget(url.pathname.slice(prefix.length), types) };
  }
  checkCleartext(url, options.allowInsecure);
  const allowed = (options.allowedOrigins ?? []).some((origin) => new URL(origin).origin === url.origin);
  if (!allowed && !(await options.approveEndpoint?.(url))) throw refused(endpoint);
  return { url, token: options.sendToken === true };
}

/**
 * Write the response onto an SDC Task and POST it to responseEndpoint when present. A relative
 * endpoint must name a resource type in `options.resourceTypes`. An absolute one must be in
 * `options.allowedOrigins` or pass `options.approveEndpoint`, and gets no token unless
 * `options.sendToken` is set.
 */
export async function fulfillTask(
  client: Client,
  task: JsonObject,
  response: JsonValue,
  options: FulfillOptions = {},
): Promise<JsonObject> {
  const endpoint = responseEndpoint(task);
  const target = endpoint ? await resolveTarget(client, endpoint, options) : null;
  const output = taskOutput(response);
  const updated: JsonObject = {
    ...task,
    status: "completed",
    output: output.output,
  };
  const id = typeof task.id === "string" ? task.id : "";
  const saved = id ? await put(client, `/Task/${id}`, updated) : updated;
  if (target && "path" in target) {
    await post(client, target.path, response);
  } else if (target) {
    await postAbsolute(client, target.url, target.token, response);
  }
  return saved;
}

async function postAbsolute(client: Client, url: URL, sendToken: boolean, body: JsonValue): Promise<void> {
  const headers: Record<string, string> = {
    Accept: "application/fhir+json",
    "Content-Type": "application/fhir+json",
  };
  if (sendToken) {
    const token = await client.authToken();
    if (token) headers.Authorization = `Bearer ${token}`;
  }
  const response = await fetchKeepingToken(url.href, {
    method: "POST",
    headers,
    body: JSON.stringify(body),
  });
  if (response.status < 200 || response.status >= 300) {
    throw new HttpError(response.status, new Uint8Array(await response.arrayBuffer()));
  }
}
