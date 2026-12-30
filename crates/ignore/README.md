# notify-ignore

Leaves out what `.gitignore` and similar files say, for programs that use [Notify](https://github.com/notify-rs/notify). **A proof of
concept**, for Notify 9.0.1 as it's published.

```rust
let rules = Rules::new(&root);
let mut watcher = notify::recommended_watcher(rules.wrap(handler))?;
```

- **Rules are read when they're needed.** The first question about something in a directory reads that directory's file. So nothing has to search the
  project for them first, as Watchexec does with `ignore-files` before it watches.
- **When the rules change**, they are read again, and there's a rescan event with the path of that directory.
- **No async runtime**, and the only dependencies are `ignore` and Notify.
- **It agrees with Git.** For 1,500 random projects with random rules, it gave the same answer as `git ls-files` for every file. `cargo test` tries 60.
  Watchexec's `ignore-files` differed for 1 of 17,532 files.

With [notify-rs/notify#1158](https://github.com/notify-rs/notify/pull/1158), ignored directories aren't watched at all:

```rust
let config = Config::default().with_directory_filter(DirectoryFilter::new(move |path| rules.accepts_directory(path)));
```

When the rules change, and there's a rescan event for that, watch the same path again to go into what is no longer ignored. What is newly ignored stays watched with
inotify and kqueue, but its events are dropped. To give up those watches as well, call `unwatch` first.

## Not done

Git's own settings aren't read: `core.excludesFile` and `.git/info/exclude` have to be given with `Builder::global_file`. Rules above the root
aren't found. A file that Git has in its index is ignored here if a rule says so, but not by Git.
