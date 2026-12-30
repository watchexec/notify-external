//! Most of these need root: `sudo -E cargo test`, or they only say that they were left out.
#![cfg(target_os = "linux")]

use notify::*;
use notify_fanotify::{Choice, FanotifyWatcher, LinuxWatcher, WholeFanotifyWatcher, helper};
use std::{fs, path::Path, process::Command, sync::mpsc, time::Duration};

type Received = mpsc::Receiver<Result<Event>>;

fn wait(rx: &Received, path: &Path) -> Event {
    loop {
        let event = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("an event")
            .unwrap();
        if event.paths.last().is_some_and(|last| last == path) {
            return event;
        }
    }
}

/// What every one of them has to get right.
fn try_out(watcher: &mut dyn Watcher, rx: &Received, root: &Path) {
    fs::create_dir_all(root.join("a/b")).unwrap();
    watcher.watch(root, RecursiveMode::Recursive).unwrap();
    fs::write(root.join("a/b/file"), "x").unwrap();
    wait(rx, &root.join("a/b/file"));
    // Quickly, so that the file is there before the directory is known.
    fs::create_dir_all(root.join("a/new/below")).unwrap();
    fs::write(root.join("a/new/below/file"), "x").unwrap();
    wait(rx, &root.join("a/new/below/file"));
    fs::rename(root.join("a"), root.join("c")).unwrap();
    wait(rx, &root.join("c"));
    fs::write(root.join("c/b/after"), "x").unwrap();
    wait(rx, &root.join("c/b/after"));
    fs::remove_dir_all(root.join("c")).unwrap();
    wait(rx, &root.join("c"));
    watcher.unwatch(root).unwrap();
}

fn is_root() -> bool {
    // SAFETY: This can't fail.
    let is_root = unsafe { libc::geteuid() } == 0;
    if !is_root {
        eprintln!("left out, as it needs root");
    }
    is_root
}

fn directory() -> (tempfile::TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().canonicalize().unwrap();
    (directory, path)
}

#[test]
fn each_directory() {
    let (_directory, root) = directory();
    let (tx, rx) = mpsc::channel();
    match FanotifyWatcher::new(tx, Config::default()) {
        Ok(mut watcher) => try_out(&mut watcher, &rx, &root),
        Err(error) => eprintln!("left out: {error}"),
    }
}

#[test]
fn whole_filesystem() {
    if is_root() {
        let (_directory, root) = directory();
        let (tx, rx) = mpsc::channel();
        let mut watcher = WholeFanotifyWatcher::new(tx, Config::default()).unwrap();
        try_out(&mut watcher, &rx, &root);
    }
}

#[test]
fn chooses_what_works() {
    let (_directory, root) = directory();
    let (tx, rx) = mpsc::channel();
    let mut watcher = LinuxWatcher::new(tx, Config::default()).unwrap();
    try_out(&mut watcher, &rx, &root);
    let file = root.join("file");
    fs::write(&file, "").unwrap();
    watcher.watch(&file, RecursiveMode::NonRecursive).unwrap();
    assert_eq!(watcher.choices(), [(file.clone(), Choice::Inotify)]);
    fs::write(&file, "x").unwrap();
    wait(&rx, &file);
}

#[test]
fn through_the_helper() {
    if !is_root() {
        return;
    }
    let (_directory, root) = directory();
    let (tx, rx) = mpsc::channel();
    let command = || Command::new(env!("CARGO_BIN_EXE_notify-fanotify-helper"));
    let mut watcher = helper::watcher(tx, Config::default(), command).unwrap();
    // The first request is what it needs its rights for, so the second one is without.
    for name in ["first", "second"] {
        try_out(&mut watcher, &rx, &root.join(name));
    }
    let status = fs::read_dir("/proc").unwrap().flatten().find_map(|entry| {
        let status = fs::read_to_string(entry.path().join("status")).ok()?;
        (status.starts_with("Name:\tnotify-fanotify")
            && status.contains(&format!("PPid:\t{}", std::process::id())))
        .then(|| (entry.path(), status))
    });
    let (process, status) = status.expect("the helper");
    assert!(status.contains("Seccomp:\t2"), "{status}");
    for thread in fs::read_dir(process.join("task")).unwrap().flatten() {
        let status = fs::read_to_string(thread.path().join("status")).unwrap();
        assert!(
            status.contains("Uid:\t65534\t65534\t65534\t65534"),
            "{status}"
        );
        assert!(status.contains("CapEff:\t0000000000000004"), "{status}");
        assert!(status.contains("CapPrm:\t0000000000000004"), "{status}");
    }
}

/// A debouncer can use a backend from another crate, as long as it needs nothing but a configuration.
#[test]
fn with_the_debouncer() {
    use notify_debouncer_full::{DebounceEventResult, RecommendedCache, new_debouncer_opt};
    let config = notify_debouncer_full::Config::default().with_timeout(Duration::from_millis(50));
    let (_directory, root) = directory();
    let (tx, rx) = mpsc::channel::<DebounceEventResult>();
    let cache = RecommendedCache::new();
    let mut debouncer = new_debouncer_opt::<_, LinuxWatcher, _>(config, tx, cache).unwrap();
    debouncer.watch(&root, RecursiveMode::Recursive).unwrap();
    fs::write(root.join("file"), "x").unwrap();
    let events = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.paths == [root.join("file")])
    );
}
