// Watch a ReFHIR MCP resource: open a session, read the URI, subscribe to it, and print the new
// result each time the server sends notifications/resources/updated. Stop it with Ctrl-C.
//
//   REFHIR_URL=http://localhost:8080 node mcp-watch.mjs 'fhir://Observation?patient=Patient/sam'
//
// Set ACCESS_TOKEN where SMART is on.

const base = (process.env.REFHIR_URL ?? 'http://localhost:8080').replace(/\/$/, '');
const uri = process.argv[2] ?? 'fhir://Observation?patient=Patient/sam';
const token = process.env.ACCESS_TOKEN;
const protocol = '2025-11-25';

let session;
let nextId = 1;

function headers(extra = {}) {
  const all = { ...extra };
  if (token) all.authorization = `Bearer ${token}`;
  if (session) {
    all['mcp-session-id'] = session;
    all['mcp-protocol-version'] = protocol;
  }
  return all;
}

async function send(message) {
  const response = await fetch(`${base}/mcp`, {
    method: 'POST',
    headers: headers({ 'content-type': 'application/json', accept: 'application/json, text/event-stream' }),
    body: JSON.stringify({ jsonrpc: '2.0', ...message }),
  });
  if (response.status === 401) {
    throw new Error(`a token is needed: ${response.headers.get('www-authenticate')}`);
  }
  session ??= response.headers.get('mcp-session-id') ?? undefined;
  return response.status === 202 ? undefined : response.json();
}

async function rpc(method, params = {}) {
  const message = await send({ id: nextId++, method, params });
  if (message.error) throw new Error(`${method}: ${message.error.message}`);
  return message.result;
}

// The matches, by Type/id@version, from a resources/read result.
async function show(label) {
  const { contents } = await rpc('resources/read', { uri });
  const basis = contents[0]._meta?.basis ?? [];
  console.log(`${new Date().toISOString()} ${label}: ${basis.length} resource(s) ${basis.join(' ')}`);
}

await rpc('initialize', {
  protocolVersion: protocol,
  capabilities: {},
  clientInfo: { name: 'refhir-watch', version: '1.0.0' },
});
await send({ method: 'notifications/initialized' });

await show('read');
await rpc('resources/subscribe', { uri });

const stream = await fetch(`${base}/mcp`, { headers: headers({ accept: 'text/event-stream' }) });
if (!stream.ok) throw new Error(`GET /mcp: ${stream.status}`);
console.log(`watching ${uri}`);

const decoder = new TextDecoder();
let buffer = '';
for await (const chunk of stream.body) {
  buffer += decoder.decode(chunk, { stream: true });
  let end;
  while ((end = buffer.indexOf('\n\n')) >= 0) {
    const event = buffer.slice(0, end);
    buffer = buffer.slice(end + 2);
    const data = event
      .split('\n')
      .filter((line) => line.startsWith('data:'))
      .map((line) => line.slice(5).trim())
      .join('\n');
    if (!data) continue;
    const message = JSON.parse(data);
    if (message.method === 'notifications/resources/updated' && message.params.uri === uri) {
      await show('changed');
    }
  }
}
