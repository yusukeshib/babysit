# pi extension

The [pi](https://github.com/earendil-works/pi) extension pi-babysit (in
[`pi/`](pi/README.md)) ships inside the binary and always has the binary's
version.

```sh
babysit pi install
```

writes it to `~/.babysit/pi/` (each file atomically; files no longer shipped
are removed) and registers that directory with pi (`pi install ~/.babysit/pi`)
unless pi already lists it. Without `pi` on `PATH` it writes the files and
prints the `pi install` command to run. `babysit pi path` prints the
directory, and `babysit pi uninstall` unregisters and deletes it.

Self-update: at session start the extension compares its version with the
local `babysit --version`. When they differ it runs
`babysit pi install --files-only` (rewrite the files without touching pi's
settings) once and asks you to run `/reload`. `babysit upgrade` does the same
right after replacing the binary when `~/.babysit/pi` exists, so running pi
sessions only need `/reload`. A failed refresh is reported as a warning and does
not fail the upgrade.

Quitting pi: by default (`PI_BABYSIT_ON_QUIT=keep`) a real pi quit terminates
only the workers in that pi session's namespace that would never end on their
own: processes started with `timeout: "none"`, subagents with neither a
timeout nor idle reaping, and workers without pi-babysit metadata. Subagents
finish their task and self-reap after their idle grace (or stop at their
timeout), and processes with a finite timeout keep running until they exit.
`PI_BABYSIT_ON_QUIT=terminate` terminates every worker in the namespace
instead. `/reload` and session switches terminate nothing. See
[pi/README.md](pi/README.md#process-ownership-interruption-shutdown-and-reload).

Migrating from npm: pi-babysit is no longer published to npm. Run
`babysit pi install`; it removes the `npm:@yusukeshib/pi-babysit` entry from
pi's settings before registering the local directory, so the two copies never
load together.
