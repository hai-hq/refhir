// The documentation the website publishes.
//
// `synced` is an explicit allowlist of canonical repository documents. It is never a glob: a file
// is published only when it is listed here (and git tracks it, which scripts/sync-content.mjs
// enforces). Each entry becomes a page at /<slug>/. Pages that exist only on the website are real
// files under src/content/docs/docs/ and are named in `sidebar` by their slug.
//
// entry: { source, slug, label?, title?, description? }
//   source       repository path of the canonical Markdown file
//   slug         URL path, always under docs/
//   label        sidebar text, when the H1 is too long or unclear
//   title        only needed when the source has no Markdown H1
//   description  page description for search and social previews

import fs from 'node:fs';
import path from 'node:path';

export const synced = [
  // Start
  {
    source: 'docs/getting-started.md',
    slug: 'docs/getting-started',
    description: 'Run ReFHIR with Docker or from source, and try it with curl.',
  },

  // Concepts

  // Guides
  {
    source: 'docs/fhir-api.md',
    slug: 'docs/guides/fhir-api',
    label: 'FHIR API',
    description: 'What the server supports: interactions, search, operations, resource ids and terminology.',
  },
  {
    source: 'docs/mcp.md',
    slug: 'docs/guides/mcp',
    label: 'MCP',
    description: 'The MCP endpoint for AI clients: tools, subscribable resources, the de-identified view and guarded, stale-safe writes.',
  },
  {
    source: 'docs/mcp-first-query.md',
    slug: 'docs/guides/mcp-first-query',
    label: 'MCP first query',
    description: 'Start ReFHIR with sample data, connect an AI client to its MCP endpoint, paste a prompt, and watch a result change.',
  },
  {
    source: 'docs/smart.md',
    slug: 'docs/guides/smart',
    label: 'SMART on FHIR',
    description: 'Authorization, sign-in and scopes with SMART App Launch.',
  },
  {
    source: 'docs/patient-summary.md',
    slug: 'docs/guides/patient-summary',
    label: 'Patient summary',
    description: 'Patient/$summary: an International Patient Summary of one patient, what is in it and who can ask.',
  },
  {
    source: 'docs/health-cards.md',
    slug: 'docs/guides/health-cards',
    label: 'Health cards',
    description: 'Issue signed SMART Health Cards from a patient\'s record: the signing key, the operation and what a card holds.',
  },
  {
    source: 'docs/health-links.md',
    slug: 'docs/guides/health-links',
    label: 'Health links',
    description: 'Share a patient summary with a SMART Health Link: the link host, the sender and keeping it safe.',
  },
  {
    source: 'link-host/README.md',
    slug: 'docs/guides/link-host',
    label: 'Link host',
    description: 'A SMART Health Links host to run or deploy: a Hono server on Postgres or SQLite, HTTPS with Docker Compose, its settings, limits and who may make links.',
  },
  {
    source: 'docs/governance.md',
    slug: 'docs/guides/governance',
    label: 'Governance',
    description: 'Metering, request logs, an audit trail, rate limits and quotas: what each does and how to set it.',
  },
  {
    source: 'fixtures/mock-fhir/README.md',
    slug: 'docs/guides/test-data',
    label: 'Test data',
    description: 'The mock FHIR data used by the seed command, and how to load your own.',
  },

  // SDKs
  {
    source: 'clients/ts/README.md',
    slug: 'docs/sdks/typescript',
    label: 'TypeScript',
    description: 'The TypeScript client: dial, live queries, the React hook and read-your-writes.',
  },
  {
    source: 'clients/go/README.md',
    slug: 'docs/sdks/go',
    label: 'Go',
    description: 'The Go client: live queries, REST helpers, reconnects and the demo-data seed command.',
  },
  {
    source: 'docs/sync-protocol.md',
    slug: 'docs/sdks/sync-protocol',
    label: 'The /sync protocol',
    description: 'The /sync WebSocket protocol, for anyone writing a client in another language.',
  },

  // Operate
  {
    source: 'deploy/production.md',
    slug: 'docs/operate/production',
    description: 'Postgres, secrets, SMART sign-in, Helm and a reverse proxy: what to decide before you run ReFHIR for real.',
  },
  {
    source: 'docs/operations.md',
    slug: 'docs/operate/operations',
    description: 'Health probes, Postgres and TLS settings, and how export jobs run, for anyone operating a ReFHIR server.',
  },
  {
    source: 'docs/clustering.md',
    slug: 'docs/operate/clustering',
    label: 'Several processes',
    description: 'Run several processes on one database: a primary, standbys that take over, and read replicas.',
  },
  {
    source: 'deploy/cluster/README.md',
    slug: 'docs/operate/compose-cluster',
    label: 'Compose cluster',
    description: 'A Docker Compose cluster with two writers, two replicas and an HAProxy load balancer, plus a failover test.',
  },
  {
    source: 'deploy/helm/refhir/README.md',
    slug: 'docs/operate/helm',
    label: 'Helm chart',
    description: 'Install and configure ReFHIR on Kubernetes with the Helm chart.',
  },
  {
    source: 'docs/migrations.md',
    slug: 'docs/operate/migrations',
    description: 'Forward-only schema migrations, how to upgrade safely, and how to add one.',
  },
  {
    source: 'docs/import.md',
    slug: 'docs/operate/import',
    label: 'Bulk import',
    description: 'Load an empty database in bulk with refhir import: the files it reads, the rules, errors and what to do after an interruption.',
  },

  // Reference
  {
    source: 'docs/configuration.md',
    slug: 'docs/reference/configuration',
    description: 'The configuration file, its search order, and every command-line flag.',
  },
  {
    source: 'docs/smart-compliance.md',
    slug: 'docs/reference/smart-support',
    label: 'SMART support',
    description: 'What ReFHIR implements of SMART App Launch 2.2, how to configure sign-in, and what to know about it.',
  },
  {
    source: 'CHANGELOG.md',
    slug: 'docs/reference/changelog',
    description: 'The ReFHIR changelog: the notable changes in each release.',
  },

  // Project
  {
    source: 'CONTRIBUTING.md',
    slug: 'docs/project/contributing',
    label: 'Contributing',
    description: 'How to report bugs, propose changes and send a pull request.',
  },
  {
    source: 'SECURITY.md',
    slug: 'docs/project/security',
    label: 'Security policy',
    description: 'Supported versions and how to report a vulnerability privately.',
  },
  {
    source: 'CODE_OF_CONDUCT.md',
    slug: 'docs/project/code-of-conduct',
    label: 'Code of conduct',
    description: 'The Contributor Covenant that applies to everyone taking part.',
  },
];

// Pages built from the source by scripts/lib/reference.mjs: the command-line help and the example
// configuration file. They are listed here so the sidebar and its tests know they exist.
export const generated = [{ slug: 'docs/reference/cli' }, { slug: 'docs/reference/config-file' }];

// Articles are the files in src/content/docs/docs/articles/, so adding one is adding a file. Each has
// a `date` (YYYY-MM-DD) and an `author` in its front matter, and they are listed newest first after
// the index page. A draft (`draft: true`) is left out. The build and the tests run from site/.
export function articleSlugs(dir = path.join(process.cwd(), 'src/content/docs/docs/articles')) {
  if (!fs.existsSync(dir)) return [];
  const found = [];
  for (const name of fs.readdirSync(dir)) {
    const match = name.match(/^(.+)\.mdx?$/);
    if (!match || match[1] === 'index') continue;
    const front = fs.readFileSync(path.join(dir, name), 'utf8').match(/^---\r?\n([\s\S]*?)\r?\n---/)?.[1] ?? '';
    if (/^draft:\s*true\s*$/m.test(front)) continue;
    const date = front.match(/^date:\s*['"]?(\d{4}-\d{2}-\d{2})/m)?.[1] ?? '';
    found.push({ slug: `docs/articles/${match[1]}`, date });
  }
  found.sort((a, b) => b.date.localeCompare(a.date) || a.slug.localeCompare(b.slug));
  return found.map((a) => a.slug);
}

// Sidebar groups, in display order. Each item is a page slug.
export const sidebar = [
  { label: 'Start', items: ['docs/introduction', 'docs/install', 'docs/getting-started', 'docs/tutorial'] },
  {
    label: 'Concepts',
    items: [
      'docs/concepts/how-it-works',
      'docs/concepts/agents',
      'docs/concepts/vs-subscriptions',
      'docs/concepts/glossary',
    ],
  },
  {
    label: 'Guides',
    items: [
      'docs/guides/fhir-api',
      'docs/guides/subscriptions',
      'docs/guides/mcp',
      'docs/guides/mcp-first-query',
      'docs/guides/smart',
      'docs/guides/register-smart-app',
      'docs/guides/patient-summary',
      'docs/guides/health-cards',
      'docs/guides/health-links',
      'docs/guides/link-host',
      'docs/guides/governance',
      'docs/guides/test-data',
    ],
  },
  {
    label: 'SDKs',
    items: ['docs/sdks/typescript', 'docs/sdks/react', 'docs/sdks/go', 'docs/sdks/sync-protocol'],
  },
  {
    label: 'Operate',
    items: [
      'docs/operate/production',
      'docs/operate/operations',
      'docs/operate/clustering',
      'docs/operate/compose-cluster',
      'docs/operate/helm',
      'docs/operate/migrations',
      'docs/operate/import',
      'docs/operate/troubleshooting',
    ],
  },
  {
    label: 'Reference',
    items: [
      'docs/reference/configuration',
      'docs/reference/cli',
      'docs/reference/config-file',
      'docs/reference/environment-variables',
      'docs/reference/smart-support',
      'docs/reference/changelog',
    ],
  },
  // The Articles group appears once there is an article to list.
  ...(articleSlugs().length > 0 ? [{ label: 'Articles', items: ['docs/articles', ...articleSlugs()] }] : []),
  {
    label: 'Project',
    collapsed: true,
    items: [
      'docs/project/contributing',
      'docs/project/security',
      'docs/project/code-of-conduct',
    ],
  },
];
