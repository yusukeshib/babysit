import { expect, test } from "bun:test";
import { runFakeScenario } from "./test-support/fake-babysit.ts";

test('babysit_kill "self" shuts this pi down gracefully, and names its babysit session', () => {
// pi runs as babysit session own-1 (e.g. started by babysit-app). Each
// command the agent runs gets a session of its own, so "self" is how the
// agent ends its own session; pi defers the shutdown until the reply is out.
const result = runFakeScenario(`
let shutdowns = 0;
ctx.shutdown = () => { shutdowns++; };
const guidelines = tools.get('babysit_kill').promptGuidelines.join(' ');
assert.match(guidelines, /babysit session own-1/);
assert.match(guidelines, /id "self"/);
const commandsBefore = read().calls.length;
const ended = await call('kill', { id: 'self' });
assert(!ended.isError, JSON.stringify(ended));
assert.equal(shutdowns, 1);
assert.match(text(ended), /Ending babysit session own-1 once this reply is delivered/);
assert.equal(read().calls.length, commandsBefore, 'no babysit command: pi exits on its own');
// Its babysit id works too.
const byId = await call('kill', { id: 'own-1' });
assert(!byId.isError, JSON.stringify(byId));
assert.equal(shutdowns, 2);
`, {}, { env: { BABYSIT_SESSION_ID: "own-1" } });
expect(result.status, result.stdout + result.stderr).toBe(0);
expect(result.stdout).toContain("scenario passed");
});

test('outside babysit, "self" still ends this pi session', () => {
const result = runFakeScenario(`
let shutdowns = 0;
ctx.shutdown = () => { shutdowns++; };
const ended = await call('kill', { id: 'self' });
assert(!ended.isError, JSON.stringify(ended));
assert.equal(shutdowns, 1);
assert.match(text(ended), /Ending this pi session/);
`, {}, { env: { BABYSIT_SESSION_ID: undefined } });
expect(result.status, result.stdout + result.stderr).toBe(0);
expect(result.stdout).toContain("scenario passed");
});
