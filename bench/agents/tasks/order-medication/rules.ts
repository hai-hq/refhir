import type { Decide } from '../../src/task.ts';

export const decide: Decide = (known, ids) => {
  const of = (type: string) => known.filter((r) => r.resourceType === type);
  const penicillin = of('AllergyIntolerance').some((r) => r.code.coding[0].code === '723');
  if (penicillin || of('MedicationRequest').length > 0) return [];
  const egfr = of('Observation').sort((a, b) => b.effectiveDateTime.localeCompare(a.effectiveDateTime))[0]?.valueQuantity.value;
  return [{
    create: {
      resourceType: 'MedicationRequest', status: 'active', intent: 'order',
      medicationCodeableConcept: { coding: [{ system: 'http://www.nlm.nih.gov/research/umls/rxnorm', code: '723', display: 'Amoxicillin' }] },
      subject: { reference: `Patient/${ids.patient}` }, requester: { reference: `Practitioner/${ids.practitioner}` },
      dosageInstruction: [{ text: 'Three times a day for 7 days', doseAndRate: [{ doseQuantity: { value: egfr < 30 ? 250 : 500, unit: 'mg', system: 'http://unitsofmeasure.org', code: 'mg' } }] }],
    },
  }];
};
