import type { Decide } from '../../src/task.ts';

export const decide: Decide = (known, ids) => {
  const result = known.find((r) => r.resourceType === 'Observation' && r.status !== 'entered-in-error' && r.status !== 'cancelled');
  if (!result || result.valueQuantity.value < 6 || known.some((r) => r.resourceType === 'ServiceRequest')) return [];
  return [{
    create: {
      resourceType: 'ServiceRequest', status: 'active', intent: 'order', code: { text: 'Repeat potassium' },
      priority: result.valueQuantity.value >= 7 ? 'stat' : 'urgent',
      subject: { reference: `Patient/${ids.patient}` }, requester: { reference: `Practitioner/${ids.practitioner}` },
      reasonReference: [{ reference: `Observation/${result.id}` }],
    },
  }];
};
