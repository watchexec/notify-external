use notify::{event::*, *};
use notify_batch::{Rescan, Timing, batches};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

const TIMING: Timing = Timing {
    quiet: Duration::from_millis(60),
    longest: Duration::from_millis(300),
};

fn modify(path: &str) -> Result<Event> {
    Ok(Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.into()))
}

fn paths(events: &[Event]) -> Vec<PathBuf> {
    events
        .iter()
        .flat_map(|event| event.paths.clone())
        .collect()
}

#[test]
fn a_batch_ends_when_it_is_quiet() {
    let (mut handler, batches) = batches(TIMING);
    for path in ["a", "b", "a"] {
        handler.handle_event(modify(path));
    }
    let start = Instant::now();
    assert_eq!(
        paths(&batches.next_batch().unwrap().events),
        ["b", "a"].map(PathBuf::from)
    );
    assert!(start.elapsed() < Duration::from_millis(250));
    assert!(batches.next_batch_before(Instant::now()).is_none());
}

#[test]
fn a_batch_ends_even_if_it_never_is_quiet() {
    let (mut handler, batches) = batches(TIMING);
    let start = Instant::now();
    let writer = std::thread::spawn(move || {
        for index in 0..100 {
            handler.handle_event(modify(&index.to_string()));
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let all: Vec<_> = batches.collect();
    writer.join().unwrap();
    // Each takes at least as long as the pause between two events, and at most `longest`.
    let least = start.elapsed().as_millis() / (TIMING.longest.as_millis() * 2);
    assert!(
        all.len() >= 2 && all.len() as u128 >= least,
        "{}",
        all.len()
    );
    // The last one ends with the watcher, and nothing is left out.
    let count: usize = all.iter().map(|batch| batch.events.len()).sum();
    assert_eq!(count, 100);
}

#[test]
fn memory_depends_on_the_files() {
    let (mut handler, batches) = batches(TIMING);
    let start = Instant::now();
    for index in 0..1_000_000 {
        handler.handle_event(modify(["a", "b", "c"][index % 3]));
    }
    println!("{:?} for each event", start.elapsed() / 1_000_000);
    assert_eq!(batches.next_batch().unwrap().events.len(), 3);
}

#[test]
fn renames_keep_their_order_and_halves() {
    let (mut handler, batches) = batches(TIMING);
    let mut events = vec![];
    for (tracker, from, to) in [(1, "a", "b"), (2, "b", "a"), (3, "a", "b")] {
        for (mode, path) in [(RenameMode::From, from), (RenameMode::To, to)] {
            let event = Event::new(EventKind::Modify(ModifyKind::Name(mode)));
            events.push(event.add_path(path.into()).set_tracker(tracker));
        }
    }
    for event in &events {
        handler.handle_event(Ok(event.clone()));
    }
    assert_eq!(batches.next_batch().unwrap().events, events);
}

#[test]
fn rescans_are_merged() {
    let (mut handler, batches) = batches(TIMING);
    let rescan = |path: Option<&str>| {
        let mut event = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        event.paths.extend(path.map(PathBuf::from));
        Ok(event)
    };
    for path in ["b/below", "a", "b"] {
        handler.handle_event(rescan(Some(path)));
    }
    let below = Rescan::Below(vec!["a".into(), "b".into()]);
    assert_eq!(batches.next_batch().unwrap().rescan, below);
    handler.handle_event(rescan(Some("a")));
    handler.handle_event(rescan(None));
    assert_eq!(batches.next_batch().unwrap().rescan, Rescan::Everything);
}
