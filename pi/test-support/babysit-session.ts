// Preloaded by bunfig.toml before any test file. Test files share one module
// cache, and the extension reads BABYSIT_SESSION_ID once at load: what a pi
// starts counts as started there only when it runs as a babysit session
// (startedHere), as every pi in babysit-app does. CI runs outside babysit, so
// every test process pins one. A scenario of a pi outside babysit removes it
// from the environment it spawns.
process.env.BABYSIT_SESSION_ID = "pi-test-runner";
