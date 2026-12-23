// The Claude client against a server on this machine that answers like the Messages API and keeps
// every request. It costs nothing and needs no key.

import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { test } from 'node:test';
import { Claude } from '../src/claude.ts';

const answer = (content: any[], stop_reason: string): string => {
  const events: any[] = [{ type: 'message_start', message: { id: 'msg_1', type: 'message', role: 'assistant', model: 'claude-opus-5-6', content: [], stop_reason: null, stop_sequence: null, usage: { input_tokens: 10, output_tokens: 1, cache_read_input_tokens: 90, cache_creation_input_tokens: 5 } } }];
  content.forEach((block, index) => {
    if (block.type === 'text') {
      events.push({ type: 'content_block_start', index, content_block: { type: 'text', text: '' } }, { type: 'content_block_delta', index, delta: { type: 'text_delta', text: block.text } });
    } else if (block.type === 'thinking') {
      events.push({ type: 'content_block_start', index, content_block: { type: 'thinking', thinking: '', signature: '' } }, { type: 'content_block_delta', index, delta: { type: 'signature_delta', signature: block.signature } });
    } else {
      events.push({ type: 'content_block_start', index, content_block: { ...block, input: {} } }, { type: 'content_block_delta', index, delta: { type: 'input_json_delta', partial_json: JSON.stringify(block.input) } });
    }
    events.push({ type: 'content_block_stop', index });
  });
  events.push({ type: 'message_delta', delta: { stop_reason, stop_sequence: null }, usage: { output_tokens: 42 } }, { type: 'message_stop' });
  return events.map((e) => `event: ${e.type}\ndata: ${JSON.stringify(e)}\n\n`).join('');
};

test('Claude keeps the whole conversation, and tells the model about a change', async () => {
  const requests: any[] = [];
  const replies = [
    answer([{ type: 'thinking', signature: 'sig' }, { type: 'tool_use', id: 'toolu_1', name: 'fhir_read', input: { resourceType: 'Task', id: 't' } }], 'tool_use'),
    answer([{ type: 'text', text: 'Done.' }], 'end_turn'),
    answer([], 'refusal'),
  ];
  const server = createServer((request, response) => {
    let body = '';
    request.on('data', (part) => (body += part));
    request.on('end', () => {
      requests.push(JSON.parse(body));
      response.writeHead(200, { 'content-type': 'text/event-stream' }).end(replies[requests.length - 1]);
    });
  });
  await new Promise<void>((done) => server.listen(0, '127.0.0.1', done));
  const before = { url: process.env.ANTHROPIC_BASE_URL, key: process.env.ANTHROPIC_API_KEY };
  process.env.ANTHROPIC_BASE_URL = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  process.env.ANTHROPIC_API_KEY = 'not-a-key';
  try {
    const signal = new AbortController().signal;
    const tool = { name: 'fhir_read', description: 'Reads a resource', inputSchema: { type: 'object', properties: {} } };
    const talk = new Claude('claude-opus-5-6', 'medium').start({ system: 'S', tools: [tool], task: 't', ids: {} });

    const first = await talk.next({ prompt: 'Close the task.' }, signal);
    assert.equal(first.stop, 'tools');
    assert.deepEqual(first.calls, [{ id: 'toolu_1', name: 'fhir_read', input: { resourceType: 'Task', id: 't' } }]);
    assert.deepEqual(first.usage, { input: 10, output: 42, cacheRead: 90, cacheWrite: 5 });

    const second = await talk.next({ answers: [{ id: 'toolu_1', text: '{}', refused: false, basis: [] }], notices: [{ text: '[Live query] Task/t changed', resources: [], left: [] }] }, signal);
    assert.equal(second.stop, 'done');
    assert.equal(second.text, 'Done.');
    assert.equal((await talk.next({ prompt: 'More.' }, signal)).stop, 'refused');

    const [a, b, c] = requests;
    assert.equal(a.stream, true);
    assert.equal(a.output_config.effort, 'medium');
    assert.ok(!('temperature' in a), 'the current models refuse a temperature');
    assert.deepEqual(a.tools[0].input_schema, tool.inputSchema);
    // A changed history makes the thinking blocks in it invalid, so each request extends the last.
    assert.deepEqual(b.messages.slice(0, 1), a.messages);
    assert.deepEqual(c.messages.slice(0, 3), b.messages);
    assert.equal(b.messages[1].content[0].signature, 'sig');
    assert.deepEqual(b.messages[2].content.map((x: any) => x.type), ['tool_result', 'text']);
  } finally {
    server.close();
    for (const [name, value] of [['ANTHROPIC_BASE_URL', before.url], ['ANTHROPIC_API_KEY', before.key]] as const) {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    }
  }
});
