import type { JsonValue } from "./types.js";

export type QueryModification =
  | { type: "Add"; queryId: number; udfPath: string; args: JsonValue }
  | { type: "Remove"; queryId: number };

export type StateModification =
  | { type: "QueryUpdated"; queryId: number; value: JsonValue; logLines?: unknown[] }
  | { type: "QueryFailed"; queryId: number; error: string; code?: string; logLines?: unknown[] }
  | { type: "QueryRemoved"; queryId: number };

export interface TransitionMessage {
  startVersion: number;
  endVersion: number;
  modifications: StateModification[];
  session?: string;
  resumed?: boolean;
}

export function modifyQuerySet(
  baseVersion: number,
  newVersion: number,
  modifications: QueryModification[],
): JsonValue {
  return {
    type: "ModifyQuerySet",
    baseVersion,
    newVersion,
    modifications,
    // Asks the server for a session id, so that a later connection can resume this one.
    resumable: true,
  };
}

export interface ResumedQuery {
  queryId: number;
  udfPath: string;
  args: JsonValue;
}

export function resumeMessage(session: string, version: number, queries: ResumedQuery[]): JsonValue {
  return { type: "Resume", session, version, queries: queries as unknown as JsonValue };
}

export function mutationMessage(
  requestId: number,
  udfPath: string,
  args: JsonValue,
  assumptions?: JsonValue[],
): JsonValue {
  const message: { [key: string]: JsonValue } = {
    type: "Mutation",
    requestId,
    udfPath,
    args,
  };
  // The server checks them in the mutation's own transaction.
  if (assumptions) message.assumptions = assumptions;
  return message;
}
