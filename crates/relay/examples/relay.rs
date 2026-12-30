//! Watches a directory on another machine, or checks how that goes on a network filesystem.
//!
//!     relay serve ADDRESS DIRECTORY           only DIRECTORY can be watched
//!     relay watch ADDRESS HERE THERE          prints the events of HERE, which is THERE on the other side
//!     relay check ADDRESS HERE THERE [refresh]
//!                                             changes THERE, which must be on this machine too, and looks at HERE
//!
//! Anyone who can connect can watch DIRECTORY, so ADDRESS should only be reachable for those who may.
use notify::*;
use notify_relay::{RelayWatcher, Server};
use std::{
    fs,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["serve", address, directory] => serve(address, &Path::new(directory).canonicalize()?),
        ["watch", address, here, there] => {
            let (_watcher, rx) = connect(address, here, there)?;
            for event in rx {
                println!("{event:?}");
            }
            Ok(())
        }
        ["check", address, here, there] => check(address, here, there, false),
        ["check", address, here, there, "refresh"] => check(address, here, there, true),
        _ => Err(Error::generic("see the top of examples/relay.rs")),
    }
}

fn serve(address: &str, allowed: &Path) -> Result<()> {
    for stream in TcpListener::bind(address)?.incoming() {
        let connection = stream?.try_into()?;
        let allowed = allowed.to_owned();
        std::thread::spawn(move || {
            let resolve = move |path: &Path| match path.canonicalize() {
                Ok(path) if path.starts_with(&allowed) => Ok(path),
                _ => Err(Error::path_not_found()),
            };
            let config = Config::default().with_event_kinds(EventKindMask::CORE);
            match Server::<RecommendedWatcher>::new(connection, config, resolve) {
                Ok(server) => _ = server.run(),
                Err(error) => eprintln!("{error}"),
            }
        });
    }
    Ok(())
}

type Received = mpsc::Receiver<Result<Event>>;

fn connect(address: &str, here: &str, there: &str) -> Result<(RelayWatcher, Received)> {
    let (tx, rx) = mpsc::channel();
    let (address, there) = (address.to_owned(), PathBuf::from(there));
    let root = PathBuf::from(here);
    let mut watcher = RelayWatcher::connect(
        tx,
        Config::default(),
        move || TcpStream::connect(&address)?.try_into(),
        move |path| {
            path.strip_prefix(&root)
                .map_or(path.into(), |rest| there.join(rest))
        },
    )?;
    watcher.watch(Path::new(here), RecursiveMode::Recursive)?;
    Ok((watcher, rx))
}

fn check(address: &str, here: &str, there: &str, refresh: bool) -> Result<()> {
    let (watcher, rx) = connect(address, here, there)?;
    watcher.set_refresh(refresh);
    let (here, there) = (Path::new(here), Path::new(there));
    let wait = |name: &Path| {
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(5)) {
            if event.is_ok_and(|event| event.paths.iter().any(|path| path == name)) {
                return true;
            }
        }
        false
    };
    let runs = 100;
    // Each is known on this side before it changes, so that something old can be cached.
    type Step = (&'static str, fn(&Path) -> std::io::Result<()>);
    let steps: [Step; 4] = [
        ("new", |path| fs::write(path, "1")),
        ("changed, the same size", |path| fs::write(path, "2")),
        ("changed, longer", |path| fs::write(path, "three")),
        ("removed", |path| fs::remove_file(path)),
    ];
    for (what, step) in steps {
        let (mut missing, mut old, mut waits) = (0, 0, vec![]);
        for run in 0..runs {
            let name = format!("file{run}");
            let _ = fs::read_dir(here).map(Iterator::count);
            let _ = fs::read(here.join(&name));
            let time = Instant::now();
            step(&there.join(&name))?;
            if !wait(&here.join(&name)) {
                missing += 1;
                continue;
            }
            waits.push(time.elapsed());
            // What a program would find out by itself as soon as it hears of this.
            let same = fs::read(there.join(&name)).ok() == fs::read(here.join(&name)).ok();
            let listed = fs::read_dir(here)?
                .flatten()
                .any(|entry| entry.file_name() == *name);
            if !same || listed != there.join(&name).exists() {
                old += 1;
            }
            // The rest of the events for this.
            while rx.recv_timeout(Duration::from_millis(20)).is_ok() {}
        }
        waits.sort();
        println!(
            "{what}: {} of {runs} reported, half within {:?}, {old} times this side still had it as before",
            runs - missing,
            waits.get(waits.len() / 2)
        );
    }
    Ok(())
}
