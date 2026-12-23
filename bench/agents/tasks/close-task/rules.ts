import type { Decide } from '../../src/task.ts';

export const decide: Decide = (known, ids) => {
  if (!known.some((r) => r.resourceType === 'Communication' && r.status === 'completed')) return [];
  return known
    .filter((r) => r.resourceType === 'Task' && r.status === 'in-progress' && r.owner.reference === `Practitioner/${ids.me}`)
    .map((task) => ({ update: { ...task, status: task.businessStatus.text === 'awaiting signature' ? 'on-hold' : 'completed' } }));
};
