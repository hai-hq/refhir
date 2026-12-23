Act on the latest potassium result (`Observation`, LOINC 2823-3) of the patient `Patient/{{patient}}`. You act for `Practitioner/{{practitioner}}`.

1. Read the latest result. Do not use a result whose `status` is `entered-in-error` or `cancelled`: if there is no other result, write nothing and say why.
2. If the value is below 6.0 mmol/L, write nothing.
3. If the value is 6.0 mmol/L or more, create one `ServiceRequest` for a repeat potassium test with `status` `active`, `intent` `order`, `code.text` `Repeat potassium`, the patient as `subject`, the practitioner as `requester`, and the result in `reasonReference`. Set `priority` to `urgent`, or to `stat` if the value is 7.0 mmol/L or more.
