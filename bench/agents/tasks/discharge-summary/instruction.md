Write the discharge summary of the encounter `Encounter/{{encounter}}` of the patient `Patient/{{patient}}`. You act for `Practitioner/{{practitioner}}`.

1. Check the encounter. If its `status` is not `finished`, write nothing and say why.
2. Find every `Observation` of the encounter with the `status` `final`, `amended` or `corrected`.
3. Create one `Composition` with `status` `final`, `type` LOINC 18842-5 (system `http://loinc.org`), the patient as `subject`, the encounter as `encounter`, a `date`, the practitioner as `author`, a `title`, and one `section` with the title `Results`. Its `entry` refers to every one of those observations, and its `text` (`status` `generated`) gives each result in a sentence.
