import { reference } from '../../src/fhir.ts';
import type { Decide } from '../../src/task.ts';

export const decide: Decide = (known, ids) => {
  const encounter = known.find((r) => r.resourceType === 'Encounter');
  if (encounter?.status !== 'finished' || known.some((r) => r.resourceType === 'Composition')) return [];
  const results = known.filter((r) => r.resourceType === 'Observation' && ['final', 'amended', 'corrected'].includes(r.status));
  return [{
    create: {
      resourceType: 'Composition', status: 'final', type: { coding: [{ system: 'http://loinc.org', code: '18842-5', display: 'Discharge summary' }] },
      subject: { reference: `Patient/${ids.patient}` }, encounter: { reference: `Encounter/${ids.encounter}` },
      date: '2026-05-04', author: [{ reference: `Practitioner/${ids.practitioner}` }], title: 'Discharge summary',
      section: [{ title: 'Results', text: { status: 'generated', div: `<div xmlns="http://www.w3.org/1999/xhtml">${results.length} results.</div>` }, entry: results.map((r) => ({ reference: reference(r) })) }],
    },
  }];
};
