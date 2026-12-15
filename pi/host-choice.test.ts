import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

test("babysit_run's guidelines say when to check the hosts before running", () => {
// The hosts' usage is only useful if the agent looks at it at the moment
// it decides where long or GPU work runs.
const result = runFakeScenario(`
const guidelines = tools.get('babysit_run').promptGuidelines.join(' ');
assert.match(guidelines, /Before work that takes more than a few minutes or needs a GPU/);
assert.match(guidelines, /babysit_check \\{ scope: "hosts" \\}/);
assert.match(guidelines, /If you stay local, say why/);
`);
expect(result.status, result.stdout + result.stderr).toBe(0);
expect(result.stdout).toContain("scenario passed");
});
