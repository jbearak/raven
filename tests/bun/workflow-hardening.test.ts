import { readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import { expect, test } from "bun:test";

type Permissions = Record<string, string> | "read-all" | "write-all";
type Step = { uses?: string; with?: Record<string, unknown>; run?: string };
type Job = { permissions?: Permissions; steps?: Step[] };
const workflows = path.resolve(__dirname, "../../.github/workflows");

function workflow(file: string) {
  return Bun.YAML.parse(readFileSync(path.join(workflows, file), "utf8")) as {
    permissions?: Permissions;
    jobs: Record<string, Job>;
  };
}

test("checkouts in jobs with write permissions disable credential persistence", () => {
  const offenders: string[] = [];
  for (const file of readdirSync(workflows).filter((name) => /\.ya?ml$/.test(name))) {
    const { permissions, jobs } = workflow(file);
    for (const [name, job] of Object.entries(jobs)) {
      const effective = job.permissions ?? permissions ?? {};
      if (effective !== "write-all" && !Object.values(effective).includes("write")) continue;
      for (const step of job.steps ?? []) {
        if (step.uses?.startsWith("actions/checkout@") && step.with?.["persist-credentials"] !== false) {
          offenders.push(`${file} / ${name}`);
        }
      }
    }
  }
  expect(offenders).toEqual([]);
});

test.each(["build-names-db.yml", "release-build.yml"])("%s builds with the committed Cargo.lock", (file) => {
  const builds = Object.values(workflow(file).jobs)
    .flatMap((job) => job.steps ?? [])
    .flatMap((step) => step.run?.match(/^\s*cargo (?:zig)?build\b.*$/gm) ?? [])
    .map((line) => line.trim());
  expect(builds.length).toBeGreaterThan(0);
  expect(builds.filter((line) => !line.split(/\s+/).includes("--locked"))).toEqual([]);
});
