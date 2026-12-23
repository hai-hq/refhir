// Small FHIR helpers for the runner, the graders and the rule agent.

export interface Resource {
  resourceType: string;
  id?: string;
  meta?: { versionId?: string; lastUpdated?: string };
  // FHIR JSON: the tasks know the elements they use.
  [element: string]: any;
}

export interface Bundle extends Resource {
  entry?: { fullUrl?: string; resource?: Resource; request?: { method: string; url: string }; response?: { status: string; location?: string } }[];
}

export const token = (r: Resource): string => `${r.resourceType}/${r.id}@${r.meta?.versionId}`;
export const reference = (r: Resource): string => `${r.resourceType}/${r.id}`;
export const resources = (bundle: Bundle): Resource[] => (bundle.entry ?? []).flatMap((e) => (e.resource ? [e.resource] : []));

/** Rest is another actor: it writes with plain FHIR requests, and never through the agent's tools. */
export class Rest {
  readonly base: string;
  constructor(base: string) {
    this.base = base;
  }

  async request(method: string, path: string, body?: unknown): Promise<{ body: any; commit: string }> {
    const response = await fetch(`${this.base}/${path}`, {
      method,
      headers: body === undefined ? {} : { 'content-type': 'application/fhir+json' },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await response.text();
    if (!response.ok) throw new Error(`${method} /${path}: HTTP ${response.status}: ${text.slice(0, 500)}`);
    return { body: text === '' ? null : JSON.parse(text), commit: response.headers.get('x-refhir-commit-ts') ?? '' };
  }

  async search(query: string): Promise<Resource[]> {
    const { body } = await this.request('GET', `${query}${query.includes('?') ? '&' : '?'}_count=1000`);
    return resources(body);
  }

  async read(type: string, id: string): Promise<Resource> {
    return (await this.request('GET', `${type}/${id}`)).body;
  }
}
