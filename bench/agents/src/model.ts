// What the runner needs from a model. A provider keeps its own form of the conversation, so another
// model family is one more class here.

import type { Tool } from './mcp.ts';

export interface ToolCall {
  id: string;
  name: string;
  input: Record<string, unknown>;
}

export interface ToolAnswer {
  id: string;
  text: string;
  refused: boolean;
  /** The code of the first issue of a refusal. */
  code?: string;
  basis: string[];
  structured?: any;
}

/** What the model is given before a step: the task at first, then the answers to its calls. */
export interface Input {
  prompt?: string;
  answers?: ToolAnswer[];
  /** What the runtime tells the model about changes, in the arms that do. */
  notices?: Notice[];
}

export interface Notice {
  text: string;
  resources: import('./fhir.ts').Resource[];
  /** Type/id of resources that are no longer in the result of a live query. */
  left: string[];
}

export interface Usage {
  input: number;
  output: number;
  cacheRead: number;
  cacheWrite: number;
}

export interface Reply {
  text: string;
  calls: ToolCall[];
  /** tools: run the calls. done: the model finished. refused and cut: it could not go on. */
  stop: 'tools' | 'done' | 'refused' | 'cut';
  usage: Usage;
  /** The model that answered, in the provider's words. */
  model: string;
}

export interface Conversation {
  next(input: Input, signal: AbortSignal): Promise<Reply>;
}

export interface Start {
  system: string;
  tools: Tool[];
  /** The name of the task, and the ids of its resources, for the agents that are not a model. */
  task: string;
  ids: Record<string, string>;
}

export interface Model {
  readonly id: string;
  /** The settings that decide the model's output, for the record. */
  readonly settings: Record<string, unknown>;
  /** The agent answers at once. The runner then waits for the news of a change, which would
   * otherwise come a few milliseconds after a step that a model needs seconds for. */
  readonly instant?: boolean;
  start(start: Start): Conversation;
}

export const inputText = (input: Input): string =>
  [input.prompt ?? '', ...(input.answers ?? []).map((a) => a.text), ...(input.notices ?? []).map((n) => n.text)].join('\n');
