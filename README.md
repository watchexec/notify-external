# External crates for Notify

Crates that build on top of [Notify](https://github.com/notify-rs/notify), and aren't part of it, or of
[Watchexec](https://github.com/watchexec/watchexec). **They are proofs of concept for now**, and none is published. All work with Notify 9.0.1.

| Crate | What it does | Systems |
| --- | --- | --- |
| [`notify-relay`](crates/relay) | A backend that gets its events from a watcher in another process, or on another machine | Any that Notify works on |
| [`notify-fanotify`](crates/fanotify) | Backends for whole filesystems as root, through a small helper, or without privileges | Linux |
| [`notify-ignore`](crates/ignore) | Leaves out what `.gitignore` and similar files say | Any |
| [`notify-batch`](crates/batch) | Collects events into batches, for programs that do something when files change | Any |

How they came about, with the measurements, is in [file-watch-research](https://github.com/passcod/file-watch-research).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this repository by you, as defined in the
Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
