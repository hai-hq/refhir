import { spawn, type ChildProcess } from "node:child_process";
import { createServer } from "node:net";
import { fileURLToPath } from "node:url";
import path from "node:path";
import fs from "node:fs";
import os from "node:os";

export async function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      if (!addr || typeof addr === "string") {
        reject(new Error("no address"));
        return;
      }
      const port = addr.port;
      server.close(() => resolve(port));
    });
  });
}

export function refhirBin(): string {
  const env = process.env.REFHIR_BIN;
  const here = path.dirname(fileURLToPath(import.meta.url));
  const repo = path.join(here, "..", "..", "..");
  if (env) {
    if (path.isAbsolute(env)) return env;
    const rel = path.join(repo, env);
    if (fs.existsSync(rel)) return rel;
    if (fs.existsSync(env)) return env;
    return rel;
  }
  return path.join(repo, "target", "debug", "refhir");
}

const fixtures = fileURLToPath(new URL("../../../crates/fhir/fixtures", import.meta.url));

/** Starts a server with the package in the folder `types`, or with two small types. */
export async function startServer(
  port: number,
  types = path.join(fixtures, "minir4"),
): Promise<{
  base: string;
  stop: () => void;
}> {
  const db = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "refhir-ts-")), "db.sqlite");
  const bin = refhirBin();
  const child: ChildProcess = spawn(
    bin,
    ["--sqlite", db, "--bind", `127.0.0.1:${port}`, "--package", types],
    {
      stdio: ["ignore", "pipe", "pipe"],
      env: { ...process.env, REFHIR_SKIP_DEFAULT_PACKAGES: "1" },
    },
  );
  const base = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + 60_000;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`${base}/metadata`);
      if (res.ok) break;
    } catch {
      // retry
    }
    await new Promise((r) => setTimeout(r, 50));
  }
  return {
    base,
    stop: () => {
      child.kill("SIGTERM");
      try {
        fs.rmSync(path.dirname(db), { recursive: true, force: true });
      } catch {
        // ignore
      }
    },
  };
}

/** A package of the R4 types with these names, in `dir`. */
export function r4Package(dir: string, types: string[]): string {
  const manifest = { name: "example.types", version: "1.0.0", fhirVersion: "4.0.1" };
  fs.writeFileSync(path.join(dir, "package.json"), JSON.stringify(manifest));
  for (const type of types) {
    const file = `StructureDefinition-${type}.json`;
    fs.copyFileSync(path.join(fixtures, "r4", file), path.join(dir, file));
  }
  return dir;
}
