import Anthropic from '@anthropic-ai/sdk';
import type { Conversation, Input, Model, Reply, Start } from './model.ts';

export type Effort = 'low' | 'medium' | 'high' | 'xhigh' | 'max';

/**
 * Claude over the Messages API. There is no fallback model: an answer from another model would
 * change what a run measures, so a refusal is recorded as one.
 */
export class Claude implements Model {
  readonly id: string;
  readonly settings: Record<string, unknown>;
  readonly #client = new Anthropic({ maxRetries: 8 });
  readonly #effort: Effort;
  readonly #temperature: number | undefined;

  /** The current models take no temperature. Give one only to a model that does. */
  constructor(id: string, effort: Effort, temperature?: number) {
    this.id = id;
    this.#effort = effort;
    this.#temperature = temperature;
    this.settings = { provider: 'anthropic', effort, temperature: temperature ?? 'not sent: the model does not take one', thinking: 'adaptive', max_tokens: maxTokens };
  }

  start({ system, tools }: Start): Conversation {
    const messages: Anthropic.MessageParam[] = [];
    const definitions: Anthropic.Tool[] = tools.map((t) => ({ name: t.name, description: t.description, input_schema: t.inputSchema as Anthropic.Tool.InputSchema }));
    return {
      next: async (input: Input, signal: AbortSignal): Promise<Reply> => {
        messages.push({ role: 'user', content: content(input) });
        const stream = this.#client.messages.stream({
          model: this.id, max_tokens: maxTokens, system, messages, ...(definitions.length > 0 ? { tools: definitions } : {}),
          thinking: { type: 'adaptive' }, output_config: { effort: this.#effort }, cache_control: { type: 'ephemeral' },
          ...(this.#temperature === undefined ? {} : { temperature: this.#temperature }),
        }, { signal });
        const message = await stream.finalMessage();
        // The history is only ever added to: a changed one makes the thinking blocks invalid.
        messages.push({ role: 'assistant', content: message.content });
        const calls = message.content.flatMap((b) => (b.type === 'tool_use' ? [{ id: b.id, name: b.name, input: (b.input ?? {}) as Record<string, unknown> }] : []));
        const stops: Record<string, Reply['stop']> = { tool_use: 'tools', end_turn: 'done', stop_sequence: 'done', refusal: 'refused' };
        return {
          text: message.content.flatMap((b) => (b.type === 'text' ? [b.text] : [])).join('\n'),
          calls, stop: stops[message.stop_reason ?? ''] ?? 'cut', model: message.model,
          usage: {
            input: message.usage.input_tokens, output: message.usage.output_tokens,
            cacheRead: message.usage.cache_read_input_tokens ?? 0, cacheWrite: message.usage.cache_creation_input_tokens ?? 0,
          },
        };
      },
    };
  }
}

const maxTokens = 32_000;

function content(input: Input): Anthropic.ContentBlockParam[] {
  const blocks: Anthropic.ContentBlockParam[] = (input.answers ?? []).map((a) => ({ type: 'tool_result', tool_use_id: a.id, content: a.text, is_error: a.refused }));
  if (input.prompt) blocks.push({ type: 'text', text: input.prompt });
  for (const notice of input.notices ?? []) blocks.push({ type: 'text', text: notice.text });
  return blocks;
}
