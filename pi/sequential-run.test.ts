import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

test("babysit_run makes its tool batch run in order", () => {
// pi runs sibling tool calls concurrently by default, so a read batched
// after the babysit_run that writes the file raced it and hit ENOENT.
const result = runFakeScenario(`
const run = tools.get('babysit_run');
assert.equal(run.executionMode, 'sequential');
assert.match(run.promptGuidelines.join(' '), /read, edit or test what a background run writes only after its exit notification/);
`);
expect(result.status, result.stdout + result.stderr).toBe(0);
expect(result.stdout).toContain("scenario passed");
});
