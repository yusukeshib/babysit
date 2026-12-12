# Library use (embedding)

babysit is also a library. Everything is reached through a `Babysit` context — an
explicit handle to a state root. The library never reads the environment to find
its root; you pass it in. (The `babysit` binary uses
`~/.babysit`, via `Babysit::from_home`.)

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
