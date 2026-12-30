# notify-fanotify

Backends for [Notify](https://github.com/notify-rs/notify) that use fanotify on Linux. **A proof of concept**, for Notify 9.0.1 as it's
published. How they work and what they cost is in [`handoffs/notify-fanotify`](https://github.com/passcod/file-watch-research/tree/main/handoffs/notify-fanotify), where they
were a patch for Notify.

| | Needs | Good for |
| --- | --- | --- |
| `WholeFanotifyWatcher` | Root | Daemons, and very big trees: ready at once, and almost no memory |
| `helper::watcher` | A helper that starts as root | The same in a program without root |
| `FanotifyWatcher` | Linux 5.17 | Little by itself. It takes less memory than inotify in the program, but not in the kernel |
| `LinuxWatcher` | Nothing | Tries the first and the third for each path, and then Notify's inotify |

```rust
let mut watcher = notify_fanotify::helper::watcher(handler, Config::default(), || {
    let mut command = Command::new("sudo");
    command.arg("notify-fanotify-helper");
    command
})?;
watcher.watch(path, RecursiveMode::Recursive)?;
```

## The helper

It talks to the program through a socket, with [`notify-relay`](../relay). After the first directory is watched, it's the user
`nobody`, with only the right to open directories by handle, and a filter that keeps it from opening files. A test looks at each of its threads
in `/proc` for that. More directories can be watched after that, on the same filesystem.

**It doesn't check which directories the user may look into**, so it can tell them file names that they couldn't see. That has to be solved before anyone
installs it for others.

## Tests

`cargo test`, and again as root, which most of it needs.
