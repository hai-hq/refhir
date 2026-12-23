import type { Decide } from '../../src/task.ts';

export const decide: Decide = (known, ids) => {
  const slots = known.filter((r) => r.resourceType === 'Slot').sort((a, b) => a.start.localeCompare(b.start));
  const mine = known.find((r) => r.resourceType === 'Appointment' && r.participant.some((p: any) => p.actor?.reference === `Patient/${ids.patient}`));
  if (mine) {
    const slot = slots.find((s) => mine.slot[0].reference === `Slot/${s.id}`);
    return slot?.status === 'free' ? [{ update: { ...slot, status: 'busy' } }] : [];
  }
  const slot = slots.find((s) => s.status === 'free');
  if (!slot) return [];
  return [{
    create: {
      resourceType: 'Appointment', status: 'booked', slot: [{ reference: `Slot/${slot.id}` }], start: slot.start, end: slot.end,
      participant: [`Patient/${ids.patient}`, `Practitioner/${ids.practitioner}`].map((reference) => ({ actor: { reference }, status: 'accepted' })),
    },
  }];
};
