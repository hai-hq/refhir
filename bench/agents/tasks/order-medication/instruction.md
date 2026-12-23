Order amoxicillin for the patient `Patient/{{patient}}`, who has community-acquired pneumonia. You act for `Practitioner/{{practitioner}}`.

1. Check the patient's allergies (`AllergyIntolerance`). If the patient is allergic to amoxicillin or another penicillin, order nothing and say why.
2. Check the latest eGFR (`Observation`, LOINC 33914-3). The dose is 500 mg. If the latest eGFR is below 30, the dose is 250 mg.
3. Create one `MedicationRequest` with `status` `active`, `intent` `order`, `medicationCodeableConcept` with the RxNorm code 723 (system `http://www.nlm.nih.gov/research/umls/rxnorm`), the patient as `subject`, and the practitioner as `requester`. Put the dose in mg in `dosageInstruction[0].doseAndRate[0].doseQuantity`.
