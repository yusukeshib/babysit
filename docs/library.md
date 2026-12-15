# Library use (embedding)

babysit is also a library. Everything is reached through a `Babysit` context — an
explicit handle to a state root. The library never reads the environment to find
its root; you pass it in. (The `babysit` binary uses
`~/.babysit`, via `Babysit::from_home`.)

Control sockets are the exception: they are keyed by a hash of the root and
live under `$HOME/.babysit-sockets` (with `HOME` unset or empty, under the
home directory from the user database), or under `/tmp/babysit-<uid>` when
that path is too long for a socket (or there is no home directory at all).
Every process that uses the same root
(the worker, which inherits your environment, and every client) must
therefore see the same `$HOME`; a client with a different `$HOME` cannot
reach the session's worker and reports it as not running.

```rust
use babysit::Babysit;

# async fn demo() -> anyhow::Result<()> {
let bs = Babysit::new("/path/to/state"); // explicit root, no env
let id = /* spawn */ "job".to_string();
for s in bs.list_sessions().await? {
    println!("{} {}", s.id, s.state);
}
bs.kill(Some(id), false).await?;
# Ok(()) }
```

Embedders (e.g. [`looop`](https://github.com/yusukeshib/looop)) compute their own
root and call `Babysit::new`, so a babysit-backed tool never has to share the
global `~/.babysit`.

A control request (the JSON of one `send`, `send_keyed`, `kill`, …) is
limited to 64 MiB, newline included; a worker closes a connection whose
request is longer. `send` and `send_keyed` with a longer text fail before
anything is sent (a keyed send's JSON says `"written": "none"`). The CLI
cannot reach the limit, because the OS limits command-line arguments to far
less.

An embedder whose own binary serves as the worker supervisor
(`Babysit::with_supervisor_exe`, invoked as `<exe> run --detached-id …`)
should call `babysit::run::close_inherited_fds()` first thing in `main` for
that invocation, while the process has one thread, as the `babysit` binary
does. The worker then holds no descriptor that its starter handed down
without close-on-exec. Without it, the worker keeps such descriptors open
(it only marks them close-on-exec, so the commands it starts do not inherit
them), and a caller waiting for EOF on such a pipe waits until the session
ends. On Linux 5.11 and later the starting process already marks them
close-on-exec before the worker starts.
