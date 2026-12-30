//! A small Watchexec: runs a command again when a file changes that Git doesn't ignore.
//!
//!     cargo run --example rerun -- cargo test
use notify::{Config, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use notify_batch::{Rescan, Timing, batches};
use notify_ignore::Rules;
use std::process::Command;

fn main() -> notify::Result<()> {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let root = std::env::current_dir()?;
    let (handler, batches) = batches(Timing::default());
    let config = Config::default().with_event_kinds(EventKindMask::CORE);
    let mut watcher = RecommendedWatcher::new(Rules::new(&root).wrap(handler), config)?;
    watcher.watch(&root, RecursiveMode::Recursive)?;
    loop {
        let status = Command::new(&arguments[0]).args(&arguments[1..]).status()?;
        println!("[{status}]");
        // What happened during the run is one batch already.
        let Some(batch) = batches.next_batch() else {
            return Ok(());
        };
        for path in batch.events.iter().flat_map(|event| &event.paths).take(5) {
            println!("[changed: {}]", path.display());
        }
        if batch.rescan != Rescan::Nothing {
            println!("[changed: {:?}]", batch.rescan);
        }
    }
}
