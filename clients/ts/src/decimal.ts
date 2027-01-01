import { clip } from "./errors.js";
import type { JsonValue } from "./types.js";

/**
 * Where an object holds the text of its numbers, for each number whose text says more than the
 * number does: `{ value: 38.6, [DIGITS]: { value: "38.60" } }`.
 *
 * The number stays a number, so an app calculates with it, renders it and compares it as it always
 * did. A symbol key goes along with `{ ...quantity }` and `Object.assign`, and `JSON.stringify`,
 * `Object.keys` and `structuredClone` do not see it: a copy without it has the plain number.
 *
 * The other way is to give `JSON.rawJSON("38.60")` in place of the number. Such a value throws in
 * arithmetic, in a template string and in `structuredClone`, so in IndexedDB and `postMessage` too,
 * and React does not render it. An app would meet it only in the data that has a zero at the end.
 *
 * It is in the global registry so that two copies of this package read each other's objects.
 */
const DIGITS = Symbol.for("refhir.digits");

type Digits = Record<string, string>;
type Holder = { [key: string]: unknown; [DIGITS]?: Digits };

/** What Node 21, current browsers and later have, and the `lib` of TypeScript does not. */
const exact = JSON as typeof JSON & { rawJSON?: (text: string) => unknown };

/** A number of a JSON text, which is after `:`, `,` or `[` and before `,`, `}` or `]`. */
const NUMBER = /[:,[]\s*(-?\d[\d.eE+-]*)(?=\s*[,}\]])/g;

/** A FHIR decimal, which is a JSON number. */
const DECIMAL = /^-?(0|[1-9]\d*)(\.\d+)?([eE][+-]?\d+)?$/;

/**
 * `JSON.parse` that keeps the digits of a FHIR decimal beside the number, for `decimalText` and
 * `stringifyJSON`. It takes the bytes that `doRequest` gives too. A runtime without `JSON.rawJSON`
 * (Node 20, older browsers) gives the numbers alone.
 */
export function parseJSON(json: string | Uint8Array): JsonValue {
  const text = typeof json === "string" ? json : new TextDecoder().decode(json);
  return JSON.parse(text, needsDigits(text) ? keepDigits : undefined) as JsonValue;
}

/**
 * `JSON.stringify` that writes a number with the digits it was read with, unless the number has
 * changed since. A runtime without `JSON.rawJSON` writes the number.
 */
export function stringifyJSON(value: unknown, space?: string | number): string {
  return JSON.stringify(value, exact.rawJSON ? writeDigits : undefined, space);
}

/**
 * The number at `key` of `holder` with the digits it has in the resource: `"38.60"`, where the
 * number is `38.6`. `undefined` when there is no number.
 */
export function decimalText(holder: unknown, key: string | number): string | undefined {
  if (holder === null || typeof holder !== "object") return undefined;
  const value = (holder as Holder)[key];
  if (typeof value !== "number") return undefined;
  return digitsOf(holder as Holder, String(key)) ?? String(value);
}

/**
 * A copy of `holder` with the decimal `text` at `key`, sent with the digits of `text`:
 * `withDecimal({ unit: "Cel" }, "value", "38.60")`. Throws when `text` is not a FHIR decimal.
 */
export function withDecimal<T extends object, K extends string>(
  holder: T,
  key: K,
  text: string,
): T & Record<K, number> {
  if (!DECIMAL.test(text)) throw new Error(`refhir: ${clip(JSON.stringify(text))} is not a decimal`);
  // A new object: the one there is may be shared with other copies of the holder.
  const digits = Object.assign(noDigits(), (holder as Holder)[DIGITS], { [key]: text });
  return { ...holder, [key]: Number(text), [DIGITS]: digits } as T & Record<K, number>;
}

/** Whether a number of `text` has digits to keep. Without one, a plain parse is six times faster. */
function needsDigits(text: string): boolean {
  if (!exact.rawJSON) return false;
  for (const [, number] of text.matchAll(NUMBER)) {
    if (String(Number(number)) !== number) return true;
  }
  return false;
}

/** The reviver of `parseJSON`: `this` is the object that holds the value. */
function keepDigits(this: Holder, key: string, value: unknown, context?: { source?: string }): unknown {
  const text = context?.source;
  if (typeof value === "number" && text !== undefined && text !== String(value)) {
    (this[DIGITS] ??= noDigits())[key] = text;
  }
  return value;
}

/** The replacer of `stringifyJSON`: `this` is the object that holds the value. */
function writeDigits(this: Holder, key: string, value: unknown): unknown {
  const text = typeof value === "number" ? digitsOf(this, key) : undefined;
  return text === undefined ? value : exact.rawJSON!(text);
}

/** The digits kept for the number at `key`, unless they are of a number that was there before. */
function digitsOf(holder: Holder, key: string): string | undefined {
  const text = holder[DIGITS]?.[key];
  return text !== undefined && Number(text) === holder[key] ? text : undefined;
}

/** With no prototype, so that no key of a resource finds something there. */
function noDigits(): Digits {
  return Object.create(null) as Digits;
}
