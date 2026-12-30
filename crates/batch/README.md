# notify-batch

Collects [Notify](https://github.com/notify-rs/notify)'s events into batches, for programs that do something when files change. **A proof of
concept**, for Notify 9.0.1 as it's published.

```rust
let (handler, batches) = notify_batch::batches(Timing::default());
let mut watcher = notify::recommended_watcher(handler)?;
watcher.watch(path, RecursiveMode::Recursive)?;
for batch in batches {
    // What happens in the meantime is the next batch.
}
```

- **The handler never waits**, and takes about 0.14 µs for each event, so the system's queue doesn't overflow because the program is busy.
- **Memory depends on how many files change**, not on how often.
- **Rescan events are merged** into one answer: nothing, below these paths, or everything.

Notify's debouncers answer another question. They try to say what happened to each file in the end. This one says that something happened, and where,
which is enough to run a command again. The ideas are from Watchexec's `Backlog` and `throttle_collect`.

[`examples/rerun.rs`](examples/rerun.rs) is a small Watchexec in 40 lines, with this and [`notify-ignore`](../notify-ignore).
