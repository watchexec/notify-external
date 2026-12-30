# notify-relay

A [Notify](https://github.com/notify-rs/notify) backend that gets its events from a watcher in another process, or on another
machine. **A proof of concept**, for Notify 9.0.1 as it's published.

`Server` has a real watcher, and `RelayWatcher` implements `Watcher` on the other side of any stream: a socket to a helper with more rights
(that's what [`notify-fanotify`](../fanotify) does), TCP to a file server, or the input and output of `ssh`.

- **The paths can differ.** They are sent as names below the watched directory, and `RelayWatcher` puts its own path in front. So one side can also be Windows.
- **If the connection is lost,** the program gets an error, and it's made again. Then there's a rescan event for each watched path.
- **Names can be any bytes** on Unix, and what the other side sends always stays below the watched path.
- **The server decides** what may be watched. There's no encryption or login, so use something that has that.

```sh
cargo run --example relay serve 192.0.2.1:7777 /srv/project                    # on the file server
cargo run --example relay watch 192.0.2.1:7777 /mnt/project /srv/project       # where it's mounted
```

## On network filesystems

The event can be faster than the network filesystem, so the program looks and finds everything as it was. In CI, a file was changed on the server 100 times for
each kind, after the client had just looked at it:

| The client still had it as before | New file | Changed file | Removed file |
| --- | --- | --- | --- |
| NFS 4.2 | **100** | 0 | 0 |
| NFS 4.2, with `set_refresh(true)` | 0 | 0 | 0 |
| NFS 4.2, mounted with `lookupcache=none` | 0 | 0 | 0 |
| SMB 3.1.1 | **100** | **100** | 0 |
| SMB 3.1.1, mounted with `cache=none,nolease,nohandlecache,actimeo=0` | **100** | 0 | 0 |

- **`set_refresh`** asks the server for the path and its directory before it passes an event on. That took about 0.3 ms more on one machine. With a real network,
  it's about two round trips for each event.
- **SMB isn't solved.** `set_refresh` changes nothing there. The changes were made on the server itself, which Samba doesn't notice, so it
  doesn't tell the client to forget what it has.
- Half of the events came within 0.1 to 0.35 ms, on one machine.

## Not done

It writes each event by itself as a line of JSON. The debouncers can't use it before
[`notify-outside-backends`](https://github.com/passcod/file-watch-research/tree/main/handoffs/notify-outside-backends). Watching a single file isn't tested.
