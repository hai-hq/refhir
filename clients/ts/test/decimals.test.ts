import { mkdtempSync, rmSync } from "node:fs";
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";

import { createElement } from "react";
import { act, create } from "react-test-renderer";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { WebSocketServer } from "ws";

import {
  behavior,
  decimalText,
  dial,
  fulfillTask,
  parseJSON,
  saveQuestionnaire,
  saveResponse,
  stringifyJSON,
  submitResponse,
  useBehaviorEngine,
  withDecimal,
  type Client,
  type JsonValue,
} from "../src/index.js";
import { useFHIRQueryWith } from "../src/react/useFHIRQuery.js";
import { freePort, r4Package, startServer } from "./server.js";

/** What a JavaScript number does not hold: zeros at the end, and more digits than a double has. */
const PARTS = [
  '"value":38.60',
  '"low":{"value":0.010}',
  '"high":{"value":5.00}',
  '"valueDecimal":3.14159265358979323846',
];
const OBSERVATION =
  `{"resourceType":"Observation","id":"o1","status":"final","code":{"text":"Temperature"},` +
  `"valueQuantity":{${PARTS[0]},"unit":"Cel"},"referenceRange":[{${PARTS[1]},${PARTS[2]}}],` +
  `"extension":[{"url":"http://example.org/pi",${PARTS[3]}}]}`;
const RESPONSE =
  `{"resourceType":"QuestionnaireResponse","id":"r1","status":"in-progress","item":[` +
  `{"linkId":"temperature","answer":[{"valueDecimal":38.60}]},` +
  `{"linkId":"dose","answer":[{"valueQuantity":{"value":5.00,"unit":"mg"}}]}]}`;

type Quantity = { value: number; unit?: string };
type Observation = { valueQuantity: Quantity; status: string };
type JsonObject = { [key: string]: JsonValue };

const exact = JSON as typeof JSON & { rawJSON?: (text: string) => JsonValue };

/** A server that answers a live query with a text, and a write with the text it was sent. */
class Wire {
  /** The text of each mutation and of each REST body, as it came. */
  readonly sent: string[] = [];
  answer = OBSERVATION;
  url = "";

  private readonly http: Server = createServer((req, res) => {
    let body = "";
    req.on("data", (part) => (body += part));
    req.on("end", () => {
      if (body) this.sent.push(body);
      res.end(body || this.answer);
    });
  });
  private readonly sockets = new WebSocketServer({ server: this.http });

  constructor() {
    this.sockets.on("connection", (ws) => {
      ws.on("message", (data) => {
        const text = data.toString();
        const message = JSON.parse(text);
        if (message.type === "Mutation") {
          this.sent.push(text);
          const result = /"resource":(\{.*\})\}\}$/.exec(text)![1];
          ws.send(
            `{"type":"MutationResponse","requestId":${message.requestId},"success":true,"result":${result},"logLines":[]}`,
          );
          return;
        }
        const added = message.modifications.map((mod: { type: string; queryId: number }) =>
          mod.type === "Add"
            ? `{"type":"QueryUpdated","queryId":${mod.queryId},"value":${this.answer},"logLines":[]}`
            : `{"type":"QueryRemoved","queryId":${mod.queryId}}`,
        );
        ws.send(
          `{"type":"Transition","startVersion":${message.baseVersion},"endVersion":${message.newVersion},"modifications":[${added}]}`,
        );
      });
    });
  }

  async start(): Promise<void> {
    await new Promise<void>((resolve) => this.http.listen(0, "127.0.0.1", resolve));
    this.url = `http://127.0.0.1:${(this.http.address() as AddressInfo).port}`;
  }

  async stop(): Promise<void> {
    for (const ws of this.sockets.clients) ws.terminate();
    await new Promise<void>((resolve) => this.http.close(() => resolve()));
  }
}

function expectParts(text: string | undefined, parts: string[]): void {
  for (const part of parts) expect(text).toContain(part);
}

describe.skipIf(!exact.rawJSON)("decimals on the wire", () => {
  let wire: Wire;
  let client: Client;

  beforeEach(async () => {
    wire = new Wire();
    await wire.start();
    client = await dial(wire.url);
  });
  afterEach(async () => {
    useBehaviorEngine(null);
    await client.close();
    await wire.stop();
  });

  it("writes back what a watch gave, and what a mutation gave", async () => {
    const watch = await client.read("Observation", "o1");
    const read = watch.latest() as JsonObject;
    const updated = (await client.update("Observation", "o1", { ...read, status: "amended" })) as JsonObject;
    expect(wire.sent[0]).toContain(OBSERVATION.replace("final", "amended"));

    await client.create("Observation", updated);
    expectParts(wire.sent[1], PARTS);
    await client.transaction({ resourceType: "Bundle", type: "transaction", entry: [{ resource: updated }] });
    expectParts(wire.sent[2], PARTS);
    const one = await client.query("Observation/read", { id: "o1" });
    await client.mutate("Observation/$validate", { resource: one });
    expectParts(wire.sent[3], PARTS);
  });

  it("writes back what REST gave", async () => {
    const read = parseJSON(await client.doRequest("GET", "/Observation/o1"));
    await client.doRequest("PUT", "/Observation/o1", new TextEncoder().encode(stringifyJSON(read)));
    expect(wire.sent).toEqual([OBSERVATION]);
    expect(stringifyJSON(await client.metadata())).toBe(OBSERVATION);
  });

  it("keeps the answers of a form through every call of the filler", async () => {
    const response = parseJSON(RESPONSE) as JsonObject;
    const saved = await saveResponse(client, response);
    expect(wire.sent.pop()).toBe(RESPONSE);
    await submitResponse(client, saved);
    expect(wire.sent.pop()).toBe(RESPONSE.replace("in-progress", "completed"));

    const form = '{"resourceType":"Questionnaire","item":[{"linkId":"dose","initial":[{"valueDecimal":0.010}]}]}';
    const questionnaire = parseJSON(form) as JsonObject;
    expect(stringifyJSON(await saveQuestionnaire(client, questionnaire))).toBe(form);
    expect(wire.sent.pop()).toBe(form);
    const onServer = await behavior(client, questionnaire, response);
    expectParts(wire.sent.pop(), [RESPONSE, form]);
    expect(stringifyJSON(onServer.response)).toBe(RESPONSE);

    useBehaviorEngine((asked, answered) => `{"questionnaire":${asked},"response":${answered}}`);
    const inPlace = await behavior(client, questionnaire, response);
    expect(stringifyJSON(inPlace)).toBe(stringifyJSON({ questionnaire, response }));
    expect(stringifyJSON(inPlace.response)).toBe(RESPONSE);
    expect(wire.sent).toEqual([]);
  });

  it("keeps them in what a Task sends, to this server and to another", async () => {
    const other = new Wire();
    await other.start();
    try {
      const extension = [
        {
          url: "http://hl7.org/fhir/uv/sdc/StructureDefinition/sdc-task-responseEndpoint",
          valueUrl: `${other.url}/QuestionnaireResponse`,
        },
      ];
      const task: JsonObject = { resourceType: "Task", id: "t1", extension };
      await fulfillTask(client, task, parseJSON(RESPONSE), { allowedOrigins: [other.url] });
      expectParts(wire.sent[0], [RESPONSE]);
      expect(other.sent).toEqual([RESPONSE]);
    } finally {
      await other.stop();
    }
  });

  it("gives the React hook numbers that render, and sends the digits in its args", async () => {
    const asked = vi.spyOn(client, "watch");
    const args = parseJSON('{"resource":{"valueDecimal":38.60}}') as JsonObject;
    function Temperature() {
      const { data } = useFHIRQueryWith(dial, { client, path: "Observation/$lastn", args });
      const quantity = (data as Observation | null)?.valueQuantity;
      return createElement("p", null, quantity?.value, " ", decimalText(quantity, "value"));
    }
    let renderer: ReturnType<typeof create>;
    await act(async () => {
      renderer = create(createElement(Temperature));
    });
    await vi.waitFor(() => expect(renderer.toJSON()).toMatchObject({ children: ["38.6", " ", "38.60"] }));
    expect(stringifyJSON(asked.mock.calls[0]![1])).toBe('{"resource":{"valueDecimal":38.60}}');
    await act(async () => renderer.unmount());
  });
});

describe.skipIf(!exact.rawJSON)("decimals in an app", () => {
  const read = () => parseJSON(OBSERVATION) as unknown as Observation;

  it("are plain numbers, with their digits beside them", () => {
    const { valueQuantity } = read();
    expect(valueQuantity.value).toBe(38.6);
    expect(valueQuantity.value + 1).toBeCloseTo(39.6);
    expect(`${valueQuantity.value}`).toBe("38.6");
    expect(Object.keys(valueQuantity)).toEqual(["value", "unit"]);
    expect(JSON.stringify(valueQuantity)).toBe('{"value":38.6,"unit":"Cel"}');
    expect(decimalText(valueQuantity, "value")).toBe("38.60");
  });

  it("have a text also when it is the number's own, and none when there is no number", () => {
    expect(decimalText(parseJSON('{"value":38.6}'), "value")).toBe("38.6");
    expect(decimalText({ value: 7 }, "value")).toBe("7");
    for (const holder of [undefined, null, "38.60", {}, { value: "38.60" }]) {
      expect(decimalText(holder, "value")).toBeUndefined();
    }
  });

  it("keep their digits in a changed copy, and lose them when the number changes", () => {
    const { valueQuantity } = read();
    expect(stringifyJSON({ ...valueQuantity, unit: "C" })).toBe('{"value":38.60,"unit":"C"}');
    expect(stringifyJSON({ ...valueQuantity, value: 39.1 })).toBe('{"value":39.1,"unit":"Cel"}');
    expect(decimalText({ ...valueQuantity, value: 39.1 }, "value")).toBe("39.1");
    valueQuantity.value = 40;
    expect(stringifyJSON(valueQuantity)).toBe('{"value":40,"unit":"Cel"}');
  });

  it("go to an offline cache as text, and as plain numbers through structuredClone", () => {
    expect(stringifyJSON(parseJSON(stringifyJSON(read())))).toBe(OBSERVATION);
    expect(structuredClone(read()).valueQuantity).toEqual({ value: 38.6, unit: "Cel" });
    expect(stringifyJSON(structuredClone(read()))).toBe(JSON.stringify(JSON.parse(OBSERVATION)));
  });

  it("are equal when their digits are", () => {
    expect(read()).toEqual(read());
    expect(parseJSON('{"value":38.60}')).not.toEqual(parseJSON('{"value":38.6}'));
  });

  it("are set with their digits, without a change to the object they come from", () => {
    const { valueQuantity } = read();
    const less = withDecimal(valueQuantity, "value", "38.6");
    const more = withDecimal({ unit: "mg" }, "value", "5.00");
    expect(less.value).toBe(38.6);
    expect(stringifyJSON([valueQuantity, less, more])).toBe(
      '[{"value":38.60,"unit":"Cel"},{"value":38.6,"unit":"Cel"},{"unit":"mg","value":5.00}]',
    );
    for (const text of ["", "38,60", "+5", ".5", "05", "5.", "NaN", "0x1", "1 ", '1,"a":2']) {
      expect(() => withDecimal({}, "value", text)).toThrow("is not a decimal");
    }
  });

  it("come back as they are written, wherever and however that is", () => {
    for (const text of [
      '{"a":1e2,"b":1E-7,"c":-0,"d":-1.50,"e":0.0,"f":100,"g":9007199254740993,"h":0.00000001}',
      '{"a":[1.0,2,[3.50]],"b":"5.00, 38.60","c":{"__proto__":2.0,"constructor":3.0}}',
      '[5.00,{"value":"7.0"},null,true]',
    ]) {
      expect(stringifyJSON(parseJSON(text))).toBe(text);
    }
    const spaced = '{ "a" :\n 5.00 ,"b":[ 1.0 ]\t}';
    expect(stringifyJSON(parseJSON(spaced))).toBe('{"a":5.00,"b":[1.0]}');
    expect(stringifyJSON(parseJSON(new TextEncoder().encode('{"a":5.00}')), 1)).toBe('{\n "a": 5.00\n}');
  });

  it("can still be given as JSON.rawJSON", () => {
    expect(stringifyJSON({ value: exact.rawJSON!("38.60") })).toBe('{"value":38.60}');
  });
});

describe("decimals in a runtime without JSON.rawJSON", () => {
  const { rawJSON } = exact;
  beforeEach(() => {
    delete exact.rawJSON;
  });
  afterEach(() => {
    if (rawJSON) exact.rawJSON = rawJSON;
  });

  it("are the numbers alone", () => {
    const read = parseJSON(OBSERVATION) as unknown as Observation;
    expect(read).toStrictEqual(JSON.parse(OBSERVATION));
    expect(stringifyJSON(read)).toBe(JSON.stringify(read));
    expect(decimalText(read.valueQuantity, "value")).toBe("38.6");
    expect(stringifyJSON(withDecimal({}, "value", "38.60"))).toBe('{"value":38.6}');
  });
});

describe.skipIf(!exact.rawJSON)("decimals with a real server", () => {
  it("are what they were after a read and a write, over /sync and REST", async () => {
    const dir = mkdtempSync(path.join(tmpdir(), "refhir-decimals-"));
    const types = [
      "BackboneElement",
      "CodeableConcept",
      "Element",
      "Extension",
      "Observation",
      "Quantity",
      "decimal",
    ];
    const { base, stop } = await startServer(await freePort(), r4Package(dir, types));
    const client = await dial(base);
    const stored = async (id: string) =>
      new TextDecoder().decode(await client.doRequest("GET", `/Observation/${id}`));
    try {
      const created = (await client.create("Observation", parseJSON(OBSERVATION))) as JsonObject;
      const id = created.id as string;
      expectParts(await stored(id), PARTS);

      const watch = await client.read("Observation", id);
      const read = watch.latest() as JsonObject;
      expect((read as unknown as Observation).valueQuantity.value).toBe(38.6);
      await client.update("Observation", id, { ...read, status: "amended" });
      expectParts(await stored(id), [...PARTS, '"status":"amended"']);

      const next = (await watch.next()) as JsonObject;
      const body = new TextEncoder().encode(stringifyJSON({ ...next, status: "corrected" }));
      await client.doRequest("PUT", `/Observation/${id}`, body);
      expectParts(await stored(id), [...PARTS, '"status":"corrected"']);
    } finally {
      await client.close();
      stop();
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
