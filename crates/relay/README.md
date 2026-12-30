# notify-relay

A [Notify](https://github.com/notify-rs/notify) backend that gets its events from a watcher in another process, or on another
machine. **A proof of concept**, for Notify 9.0.1 as it's published.

`Server` has a real watcher, and `RelayWatcher` implements `Watcher` on the other side of any stream: a socket to a helper with more rights
(that's what [`notify-fanotify`](../notify-fanotify) does), TCP to a file server, or the input and output of `ssh`.

- **The paths can differ.** They are sent as names below the watched directory, and `RelayWatcher` puts its own path in front. So one side can also be Windows.
- **If the connection is lost,** the program gets an error, and it's made again. Then there's a rescan event for each watched path.
- **Names can be any bytes** on Unix, and what the other side sends always stays below the watched path.
- **The server decides** what may be watched. There's no encryption or login, so use something that has that.

```sh
cargo run --example relay serve 192.0.2.1:7777 /srv/project                    # on the file server
cargo run --example relay watch 192.0.2.1:7777 /mnt/project /srv/project       # where it's mounted
```

## On network filesystems

RESULTS

## Not done

It writes each event by itself as a line of JSON. The debouncers can't use it before
[`notify-outside-backends`](../handoffs/notify-outside-backends). Watching a single file isn't tested.
