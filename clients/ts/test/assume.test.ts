import { createHash } from "node:crypto";

import { describe, expect, it } from "vitest";

import { dial, fingerprint, OutcomeError } from "../src/index.js";
import { mutationMessage } from "../src/protocol.js";
import { freePort, startServer } from "./server.js";

const sha256 = (text: string) => createHash("sha256").update(text).digest("hex");

describe("fingerprint", () => {
  it("is the server's: the resources and their versions, in any order", async () => {
    const bundle = {
      resourceType: "Bundle",
      entry: [
        { resource: { resourceType: "Patient", id: "p", meta: { versionId: "1" } }, search: { mode: "include" } },
        { resource: { resourceType: "AllergyIntolerance", id: "a", meta: { versionId: "3" } } },
        { resource: { resourceType: "OperationOutcome" }, search: { mode: "outcome" } },
      ],
    };
    // The same lines the server's own test spells out (crates/fhir/src/assume.rs).
    expect(await fingerprint(bundle)).toBe(sha256("AllergyIntolerance/a@3\nPatient/p@1"));
    expect(await fingerprint(null)).toBe(await fingerprint({ resourceType: "Bundle", total: 0 }));
    expect(await fingerprint(null)).toBe(
      "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    );
    expect(await fingerprint({ resourceType: "Patient", id: "p", meta: { versionId: "7" } })).toBe(
      sha256("Patient/p@7"),
    );
  });

  it("goes on the Mutation message only when there are assumptions", () => {
    expect(mutationMessage(1, "Patient/create", {})).not.toHaveProperty("assumptions");
    const assumption = { udfPath: "Observation/search", args: {}, fingerprint: "0".repeat(64) };
    expect(mutationMessage(1, "Patient/create", {}, [assumption])).toMatchObject({
      assumptions: [assumption],
    });
  });
});

describe("integration", () => {
  it("refuses a write whose assumed live query changed before it committed", async () => {
    const port = await freePort();
    const { base, stop } = await startServer(port);
    const agent = await dial(base);
    const nurse = await dial(base);
    try {
      const patient = (await agent.create("Patient", { resourceType: "Patient", active: true })) as {
        id: string;
      };
      const readings = await agent.search("Observation", { subject: `Patient/${patient.id}` });
      // The agent decides on what the live query holds now.
      const basis = await readings.assumption();
      const body = { resourceType: "Patient", id: patient.id, active: false };

      // Unchanged, the write commits.
      await agent.update("Patient", patient.id, body, undefined, { assume: [basis] });

      // A reading joins the result while the agent reasons. The push reaches the agent's watch,
      // but the agent decided on the result before it.
      await nurse.create("Observation", {
        resourceType: "Observation",
        status: "final",
        subject: { reference: `Patient/${patient.id}` },
        code: { coding: [{ system: "http://loinc.org", code: "8480-6" }] },
      });
      await readings.next();
      const refused = await agent
        .update("Patient", patient.id, body, undefined, { assume: [basis] })
        .catch((error: unknown) => error);
      expect(refused).toBeInstanceOf(OutcomeError);
      const issue = ((refused as OutcomeError).outcome as { issue: { code: string; diagnostics: string }[] })
        .issue[0];
      expect(issue.code).toBe("conflict");
      expect(issue.diagnostics).toContain(`Observation?subject=Patient/${patient.id}`);

      // Taken again from the newer result, it commits.
      await agent.update("Patient", patient.id, body, undefined, {
        assume: [await readings.assumption()],
      });
    } finally {
      await agent.close();
      await nurse.close();
      stop();
    }
  });
});
