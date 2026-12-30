use notify::*;
use notify_ignore::{Builder, Rules};
use std::{fs, path::Path, process::Command, sync::mpsc, time::Duration};

/// Random rules in random places. Git is asked what it thinks.
#[test]
fn agrees_with_git() {
    if Command::new("git").arg("--version").output().is_err() {
        return eprintln!("left out, as there's no Git");
    }
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut below = |end: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % end as u64) as usize
    };
    let names = ["a", "b", "ab", "c.o", "d.txt"];
    let patterns = [
        "a", "b", "/a", "a/", "/ab/", "*.o", "*", "!a", "!/a", "!a/", "!*.txt", "a/b", "/a/b",
        "a/*", "a/**", "**/b", "a/**/b", "!a/b", "?", "[ab]", "# a", "\\!a", "d.*", "!d.txt",
        "a b", "", "!*/", "/*", "!/ab",
    ];
    for run in 0..60 {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let git = |arguments: &[&str]| {
            let mut command = Command::new("git");
            command.arg("-C").arg(&root).args(arguments);
            command
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        fs::write(root.join(".git/info/exclude"), "").unwrap();
        let mut paths = vec![];
        let mut directories = vec![root.clone()];
        for depth in 0..3 {
            for parent in std::mem::take(&mut directories) {
                for name in names {
                    let path = parent.join(name);
                    if depth < 2 && !name.contains('.') && below(3) > 0 {
                        fs::create_dir(&path).unwrap();
                        directories.push(path.clone());
                    } else {
                        fs::write(&path, "").unwrap();
                    }
                    paths.push(path);
                }
                if depth == 0 || below(3) == 0 {
                    let rules: Vec<_> = (0..1 + below(4))
                        .map(|_| patterns[below(patterns.len())])
                        .collect();
                    fs::write(parent.join(".gitignore"), rules.join("\n")).unwrap();
                }
            }
        }
        let rules = Builder::new(&root).files(&[".gitignore"]).build().unwrap();
        let wanted = git(&["ls-files", "-z", "--others", "--exclude-standard"]).stdout;
        let wanted = String::from_utf8(wanted).unwrap();
        let wanted: Vec<_> = wanted.split('\0').filter(|name| !name.is_empty()).collect();
        for path in paths.iter().filter(|path| path.is_file()) {
            let name = path
                .strip_prefix(&root)
                .unwrap()
                .to_str()
                .unwrap()
                .replace('\\', "/");
            let is_ignored = !wanted.contains(&name.as_str());
            if rules.is_ignored(path, false) != is_ignored {
                for path in &paths {
                    if let Ok(text) = fs::read_to_string(path.join(".gitignore")) {
                        eprintln!("{}: {text:?}", path.display());
                    }
                }
                eprintln!("{:?}", fs::read_to_string(root.join(".gitignore")));
                panic!("run {run}: for Git, {name} is ignored: {is_ignored}");
            }
        }
    }
}

#[test]
fn events_of_ignored_files_are_dropped_until_the_rules_change() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("target/debug")).unwrap();
    fs::write(root.join(".gitignore"), "target\n*.log\n").unwrap();
    let rules = Rules::new(&root);
    let (tx, rx) = mpsc::channel();
    let config = Config::default().with_event_kinds(EventKindMask::CORE);
    let mut watcher = RecommendedWatcher::new(rules.wrap(tx), config).unwrap();
    watcher.watch(&root, RecursiveMode::Recursive).unwrap();
    // FSEvents also sends what happened just before.
    std::thread::sleep(Duration::from_secs(1));
    while rx.try_recv().is_ok() {}
    // Only what was asked for, until the last file.
    let wait = |last: &Path| {
        let mut events: Vec<Event> = vec![];
        loop {
            let event = rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
            let is_last = event.paths.iter().any(|path| path == last);
            events.push(event);
            if is_last {
                return events;
            }
        }
    };
    let names = |events: &[Event]| -> Vec<String> {
        let all = events.iter().flat_map(|event| &event.paths);
        let mut all: Vec<_> = all
            .map(|path| path.strip_prefix(&root).unwrap().display().to_string())
            .collect();
        all.sort();
        all.dedup();
        all
    };

    fs::write(root.join("target/debug/out"), "").unwrap();
    fs::write(root.join("a.log"), "").unwrap();
    fs::write(root.join("kept"), "").unwrap();
    let events = wait(&root.join("kept"));
    assert!(
        names(&events)
            .iter()
            .all(|name| name == "kept" || name.is_empty()),
        "{events:?}"
    );

    fs::write(root.join(".gitignore"), "*.log\n").unwrap();
    let is_rescan = |event: &Event| event.need_rescan() && event.paths == [root.clone()];
    while !rx
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .is_ok_and(|event| is_rescan(&event))
    {}
    fs::write(root.join("b.log"), "").unwrap();
    fs::write(root.join("target/debug/new"), "").unwrap();
    let events = wait(&root.join("target/debug/new"));
    assert!(!names(&events).contains(&"b.log".to_owned()), "{events:?}");
}
