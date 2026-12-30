use notify::*;
use notify_relay::{RelayWatcher, Server};
use std::{
    fs,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

type Received = mpsc::Receiver<Result<Event>>;

/// The directory has another name on the other side. Returns the last connection, to break it.
fn start(there: &Path, here: &Path) -> (RelayWatcher, Received, Arc<Mutex<Option<TcpStream>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let current = Arc::new(Mutex::new(None));
    let last = current.clone();
    let allowed = there.to_owned();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            *last.lock().unwrap() = Some(stream.try_clone().unwrap());
            let allowed = allowed.clone();
            std::thread::spawn(move || {
                let resolve = move |path: &Path| {
                    if path.starts_with(&allowed) {
                        Ok(path.to_owned())
                    } else {
                        Err(Error::generic("not allowed"))
                    }
                };
                let config = Config::default().with_event_kinds(EventKindMask::CORE);
                let server =
                    Server::<RecommendedWatcher>::new(stream.try_into().unwrap(), config, resolve);
                let _ = server.unwrap().run();
            });
        }
    });
    let (tx, rx) = mpsc::channel();
    let (from, to) = (here.to_owned(), there.to_owned());
    let watcher = RelayWatcher::connect(
        tx,
        Config::default(),
        move || TcpStream::connect(address)?.try_into(),
        move |path| {
            path.strip_prefix(&from)
                .map_or(path.into(), |rest| to.join(rest))
        },
    );
    (watcher.unwrap(), rx, current)
}

/// With a drive on Windows. It doesn't have to exist.
fn here(path: &str) -> PathBuf {
    std::path::absolute(path).unwrap()
}

fn wait(rx: &Received, what: impl Fn(&Result<Event>) -> bool) -> Result<Event> {
    loop {
        let event = rx.recv_timeout(Duration::from_secs(10)).expect("an event");
        if what(&event) {
            return event;
        }
    }
}

fn is_at(path: PathBuf) -> impl Fn(&Result<Event>) -> bool {
    move |event| {
        event
            .as_ref()
            .is_ok_and(|event| event.paths.last() == Some(&path))
    }
}

#[test]
fn events_have_the_paths_from_here() {
    let there = tempfile::tempdir().unwrap();
    let there = there.path().canonicalize().unwrap();
    let here = &here("/somewhere else/project");
    let (mut watcher, rx, _) = start(&there, here);
    fs::create_dir_all(there.join("src/below")).unwrap();
    watcher
        .watch_with(
            &here.join("src"),
            WatchPathConfig::new(RecursiveMode::Recursive).with_user_data(7),
        )
        .unwrap();
    assert_eq!(watcher.watched_paths().unwrap().len(), 1);

    fs::write(there.join("src/below/100% ü.txt"), "x").unwrap();
    let event = wait(&rx, is_at(here.join("src/below/100% ü.txt"))).unwrap();
    assert_eq!(event.user_data(), Some(7));

    watcher.unwatch(&here.join("src")).unwrap();
    assert!(watcher.unwatch(&here.join("src")).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn names_can_be_any_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let there = tempfile::tempdir().unwrap();
    let (mut watcher, rx, _) = start(there.path(), Path::new("/here"));
    watcher
        .watch(Path::new("/here"), RecursiveMode::Recursive)
        .unwrap();
    let name = std::ffi::OsStr::from_bytes(b"\xff%41\n");
    fs::write(there.path().join(name), "x").unwrap();
    wait(&rx, is_at(Path::new("/here").join(name))).unwrap();
}

#[test]
fn what_is_not_allowed_or_missing_fails() {
    let there = tempfile::tempdir().unwrap();
    let there = there.path().canonicalize().unwrap();
    let (mut watcher, ..) = start(&there, &here("/here"));
    let watch = |watcher: &mut RelayWatcher, path| {
        watcher
            .watch(&here(path), RecursiveMode::Recursive)
            .unwrap_err()
    };
    let error = watch(&mut watcher, "/elsewhere");
    assert!(error.to_string().contains("not allowed"), "{error}");
    let error = watch(&mut watcher, "/here/missing");
    assert!(matches!(error.kind, ErrorKind::PathNotFound), "{error:?}");
    assert!(watcher.watched_paths().unwrap().is_empty());
}

#[test]
fn a_lost_connection_leads_to_a_rescan() {
    let there = tempfile::tempdir().unwrap();
    let there = there.path().canonicalize().unwrap();
    let here = &here("/here");
    let (mut watcher, rx, connection) = start(&there, here);
    for name in ["a", "b"] {
        fs::create_dir(there.join(name)).unwrap();
        watcher
            .watch(&here.join(name), RecursiveMode::Recursive)
            .unwrap();
    }
    let stream = connection.lock().unwrap().take().unwrap();
    stream.shutdown(std::net::Shutdown::Both).unwrap();

    wait(&rx, |event| event.is_err()).unwrap_err();
    let mut again = vec![];
    while again.len() < 2 {
        let is_rescan = |event: &Result<Event>| event.as_ref().is_ok_and(Event::need_rescan);
        again.extend(wait(&rx, is_rescan).unwrap().paths);
    }
    again.sort();
    assert_eq!(again, [here.join("a"), here.join("b")]);

    fs::write(there.join("b/new"), "x").unwrap();
    wait(&rx, is_at(here.join("b/new"))).unwrap();
}
