// The agent's connection to ReFHIR's MCP endpoint (docs/mcp.md).

export interface Tool {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>;
}

export interface ToolResult {
  text: string;
  refused: boolean;
  /** The code of the first issue of a refusal, such as conflict. */
  code?: string;
  /** Type/id@version of everything the answer holds. */
  basis: string[];
  structured: any;
}

export class Mcp {
  readonly #url: string;
  #session: string | undefined;
  #next = 1;

  constructor(base: string) {
    this.#url = `${base}/mcp`;
  }

  async open(): Promise<Tool[]> {
    await this.#rpc('initialize', { protocolVersion: '2025-11-25', capabilities: {}, clientInfo: { name: 'refhir-bench', version: '1' } });
    const { tools } = await this.#rpc('tools/list', {});
    return tools.map((t: Tool) => ({ name: t.name, description: t.description, inputSchema: t.inputSchema }));
  }

  async call(name: string, args: Record<string, unknown>): Promise<ToolResult> {
    let result: any;
    try {
      result = await this.#rpc('tools/call', { name, arguments: args });
    } catch (error) {
      // An unknown tool or a bad argument: the model gets to read it, and to try again.
      return { text: String(error), refused: true, code: 'invalid', basis: [], structured: null };
    }
    const structured = result.structuredContent;
    return {
      text: (result.content ?? []).map((c: { text?: string }) => c.text ?? '').join('\n'),
      refused: result.isError === true,
      code: structured?.outcome?.issue?.[0]?.code,
      basis: structured?.basis ?? [],
      structured,
    };
  }

  async close(): Promise<void> {
    if (this.#session) await fetch(this.#url, { method: 'DELETE', headers: { 'mcp-session-id': this.#session } });
  }

  async #rpc(method: string, params: unknown): Promise<any> {
    const headers: Record<string, string> = { 'content-type': 'application/json', accept: 'application/json, text/event-stream' };
    if (this.#session) {
      headers['mcp-session-id'] = this.#session;
      headers['mcp-protocol-version'] = '2025-11-25';
    }
    const response = await fetch(this.#url, { method: 'POST', headers, body: JSON.stringify({ jsonrpc: '2.0', id: this.#next++, method, params }) });
    this.#session ??= response.headers.get('mcp-session-id') ?? undefined;
    const message: any = await response.json();
    if (message.error) throw new Error(`${method}: ${message.error.message}`);
    return message.result;
  }
}
