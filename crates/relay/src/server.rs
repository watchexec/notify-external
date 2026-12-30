use crate::{Connection, Failure, Message, Names, Request, send};
use notify::{Config, Event, EventHandler, RecursiveMode, WatchPathConfig, Watcher};
use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

type Resolve = Box<dyn FnMut(&Path) -> notify::Result<PathBuf> + Send>;
type Watches = Arc<Mutex<HashMap<u64, PathBuf>>>;

/// Watches for a [`RelayWatcher`](crate::RelayWatcher) on the other side.
pub struct Server<W> {
    watcher: W,
    watches: Watches,
    input: BufReader<Box<dyn Read + Send>>,
    output: Arc<Mutex<Box<dyn Write + Send>>>,
    resolve: Resolve,
}

struct Forward {
    watches: Watches,
    output: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl EventHandler for Forward {
    fn handle_event(&mut self, event: notify::Result<Event>) {
        let watches = self.watches.lock().unwrap();
        let below = |path: &PathBuf| {
            // The nearest, if one is in another.
            let found = watches
                .iter()
                .filter_map(|(watch, root)| Some((*watch, path.strip_prefix(root).ok()?)))
                .min_by_key(|(_, rest)| rest.as_os_str().len());
            found.map(|(watch, rest)| (watch, Names::new(rest)))
        };
        let message = match event {
            Ok(mut event) => {
                let all = std::mem::take(&mut event.paths);
                let mut paths: Vec<_> = all.iter().filter_map(below).collect();
                if event.need_rescan() && paths.len() < all.len() {
                    // Something above, so it's about all of them.
                    paths.clear();
                }
                if !all.is_empty() && paths.is_empty() && !event.need_rescan() {
                    return;
                }
                Message::Event { event, paths }
            }
            Err(error) => Message::Error {
                failure: Failure::from(&error),
                paths: error.paths.iter().filter_map(below).collect(),
            },
        };
        drop(watches);
        // If that fails, the connection is gone, and the other direction notices.
        let _ = send(&mut **self.output.lock().unwrap(), &message);
    }
}

impl<W: Watcher> Server<W> {
    /// Uses the watcher `W`. Before anything is watched, `resolve` says which path here is meant by the one the
    /// other side sent, or that it isn't allowed.
    pub fn new(
        connection: Connection,
        config: Config,
        resolve: impl FnMut(&Path) -> notify::Result<PathBuf> + Send + 'static,
    ) -> notify::Result<Self> {
        let watches = Watches::default();
        let output = Arc::new(Mutex::new(connection.output));
        let forward = Forward {
            watches: watches.clone(),
            output: output.clone(),
        };
        Ok(Self {
            watcher: W::new(forward, config)?,
            watches,
            input: BufReader::new(connection.input),
            output,
            resolve: Box::new(resolve),
        })
    }

    /// The watcher that's used here.
    pub fn watcher(&self) -> &W {
        &self.watcher
    }

    /// Answers one request. False if there are no more, as the other side is gone.
    pub fn step(&mut self) -> io::Result<bool> {
        let mut line = String::new();
        if self.input.read_line(&mut line)? == 0 {
            return Ok(false);
        }
        let result = match serde_json::from_str(&line)? {
            Request::Watch {
                watch,
                path,
                recursive,
            } => self.watch(watch, &path.path(), recursive),
            Request::Unwatch { watch } => {
                // Not locked any more while the watcher may wait for `Forward`.
                let path = self.watches.lock().unwrap().remove(&watch);
                path.ok_or_else(notify::Error::watch_not_found)
                    .and_then(|path| self.watcher.unwatch(&path))
            }
        };
        let answer = Message::Answer(result.as_ref().copied().map_err(Failure::from));
        send(&mut **self.output.lock().unwrap(), &answer)?;
        Ok(true)
    }

    /// Answers requests until the other side is gone.
    pub fn run(mut self) -> io::Result<()> {
        while self.step()? {}
        Ok(())
    }

    fn watch(&mut self, watch: u64, path: &Path, recursive: bool) -> notify::Result<()> {
        let path = (self.resolve)(path)?;
        // Events can come before this returns.
        self.watches.lock().unwrap().insert(watch, path.clone());
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        let result = self.watcher.watch_with(&path, WatchPathConfig::new(mode));
        if result.is_err() {
            self.watches.lock().unwrap().remove(&watch);
        }
        result
    }
}
