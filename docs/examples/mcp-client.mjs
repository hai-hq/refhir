// Talk to ReFHIR's MCP endpoint without an MCP library: open a session, list the tools, search a
// patient's observations, and, where the server lets MCP clients write Observations, record one on
// the basis of what was read.
//
//   REFHIR_URL=http://localhost:8080 PATIENT_ID=p1 node mcp-client.mjs
//
// Set ACCESS_TOKEN where SMART is on, and DEIDENTIFY=true to open the connection in the
// de-identified view.

const base = (process.env.REFHIR_URL ?? 'http://localhost:8080').replace(/\/$/, '');
const patient = process.env.PATIENT_ID ?? 'p1';
const token = process.env.ACCESS_TOKEN;
const deidentify = process.env.DEIDENTIFY === 'true';

let session;
let nextId = 1;

async function rpc(method, params = {}, query = '') {
  const headers = {
    'content-type': 'application/json',
    accept: 'application/json, text/event-stream',
  };
  if (token) headers.authorization = `Bearer ${token}`;
  if (session) {
    headers['mcp-session-id'] = session;
    headers['mcp-protocol-version'] = '2025-11-25';
  }
  const response = await fetch(`${base}/mcp${query}`, {
    method: 'POST',
    headers,
    body: JSON.stringify({ jsonrpc: '2.0', id: nextId++, method, params }),
  });
  if (response.status === 401) {
    throw new Error(`a token is needed: ${response.headers.get('www-authenticate')}`);
  }
  session ??= response.headers.get('mcp-session-id') ?? undefined;
  const message = await response.json();
  if (message.error) throw new Error(`${method}: ${message.error.message}`);
  return message.result;
}

// A tool's result, or the OperationOutcome that says why it was refused.
async function tool(name, args) {
  const result = await rpc('tools/call', { name, arguments: args });
  if (result.isError) {
    const why = result.structuredContent?.outcome?.issue?.[0]?.diagnostics;
    throw new Error(`${name}: ${why ?? result.content[0].text}`);
  }
  return result.structuredContent;
}

const opened = await rpc(
  'initialize',
  {
    protocolVersion: '2025-11-25',
    capabilities: {},
    clientInfo: { name: 'refhir-example', version: '1.0.0' },
  },
  deidentify ? '?_deidentify=true' : '',
);
console.log(`session ${session}, protocol ${opened.protocolVersion}`);

const { tools } = await rpc('tools/list');
for (const each of tools) {
  const approval = each._meta?.['io.refhir/requiresApproval'] ? ' (needs approval)' : '';
  console.log(`tool ${each.name}${approval}`);
}

const found = await tool('fhir_search', {
  resourceType: 'Observation',
  query: `patient=${encodeURIComponent(patient)}&_sort=-date&_count=5`,
});
console.log(`${found.result.total ?? found.result.entry?.length ?? 0} observations; basis ${found.basis.join(' ')}`);

const read = await tool('fhir_read', { resourceType: 'Patient', id: patient });

if (tools.some((each) => each.name === 'fhir_create')) {
  const observation = {
    resourceType: 'Observation',
    status: 'preliminary',
    code: { coding: [{ system: 'http://loinc.org', code: '8867-4', display: 'Heart rate' }] },
    subject: { reference: `Patient/${patient}` },
    valueQuantity: { value: 72, unit: '/min', system: 'http://unitsofmeasure.org', code: '/min' },
  };
  // Try it first: nothing is stored.
  const checked = await rpc('tools/call', {
    name: 'fhir_create',
    arguments: { resource: observation, dryRun: true },
  });
  console.log(`dry run: ${checked.isError ? 'invalid' : 'valid'}`);
  // Then write it on what it was decided on: the patient as read, and the observations found.
  // If any of them has changed since, the server refuses it and says what changed.
  const created = await tool('fhir_create', {
    resource: observation,
    basis: [...read.basis, ...found.basis],
  });
  console.log(`created ${created.basis.join(' ')}`);
}

await fetch(`${base}/mcp`, {
  method: 'DELETE',
  headers: {
    'mcp-session-id': session,
    ...(token ? { authorization: `Bearer ${token}` } : {}),
  },
});
