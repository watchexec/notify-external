use crate::{Connection, Message, Names, Request, send};
use notify::{
    Config, Error, Event, EventHandler, EventKind, EventKindMask, RecursiveMode, Result,
    WatchPathConfig, WatchedPath, Watcher, WatcherKind, event::Flag,
};
use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak, mpsc},
    time::Duration,
};

/// How long a request can take.
const PATIENCE: Duration = Duration::from_secs(60);

struct Watch {
    path: PathBuf,
    config: WatchPathConfig,
}

#[derive(Default)]
struct State {
    /// None while there's no connection.
    output: Option<Box<dyn Write + Send>>,
    answers: Option<mpsc::Sender<Result<()>>>,
    watches: HashMap<u64, Watch>,
    next: u64,
    refreshes: bool,
}

type Handler = Arc<Mutex<Box<dyn EventHandler>>>;
type Connect = Box<dyn FnMut() -> io::Result<Connection> + Send>;
type Translate = Box<dyn Fn(&Path) -> PathBuf + Send + Sync>;

/// A [`Watcher`] that gets everything from a [`Server`](crate::Server).
///
/// This needs to know how to connect, which [`Watcher::new`] has no place for. Use [`RelayWatcher::connect`].
pub struct RelayWatcher {
    state: Arc<Mutex<State>>,
    translate: Arc<Translate>,
    /// One request at a time.
    asking: Mutex<()>,
}

impl RelayWatcher {
    /// `connect` is used now, and again whenever the connection is lost.
    ///
    /// `translate` says what a path here is on the other side.
    pub fn connect(
        event_handler: impl EventHandler,
        config: Config,
        mut connect: impl FnMut() -> io::Result<Connection> + Send + 'static,
        translate: impl Fn(&Path) -> PathBuf + Send + Sync + 'static,
    ) -> Result<Self> {
        let connection = connect().map_err(Error::io)?;
        let state = Arc::new(Mutex::new(State {
            output: Some(connection.output),
            ..State::default()
        }));
        let handler: Handler = Arc::new(Mutex::new(Box::new(event_handler)));
        let translate: Arc<Translate> = Arc::new(Box::new(translate));
        let reader = Reader {
            state: Arc::downgrade(&state),
            handler,
            kinds: config.event_kinds(),
            connect: Box::new(connect),
            translate: translate.clone(),
        };
        std::thread::Builder::new()
            .name("notify-relay".to_owned())
            .spawn(move || reader.run(connection.input))
            .map_err(Error::io)?;
        Ok(Self {
            state,
            translate,
            asking: Mutex::default(),
        })
    }

    /// Whether to look at each path here before its event is passed on.
    ///
    /// An event can be here sooner than a network filesystem notices the change by itself. For NFS on Linux,
    /// that takes up to a minute, and until then a new file seems to be missing. This asks the server for the
    /// path and its directory, so it takes about two round trips for each event. On other systems it does
    /// nothing.
    pub fn set_refresh(&self, refresh: bool) {
        self.state.lock().unwrap().refreshes = refresh;
    }

    fn ask(&self, request: &Request) -> Result<()> {
        let _guard = self.asking.lock().unwrap();
        let (tx, rx) = mpsc::channel();
        {
            let mut state = self.state.lock().unwrap();
            let Some(output) = &mut state.output else {
                return Err(Error::generic("there's no connection now"));
            };
            send(&mut **output, request).map_err(Error::io)?;
            state.answers = Some(tx);
        }
        rx.recv_timeout(PATIENCE)
            .unwrap_or_else(|_| Err(Error::generic("the other side didn't answer")))
    }
}

struct Reader {
    state: Weak<Mutex<State>>,
    handler: Handler,
    kinds: EventKindMask,
    connect: Connect,
    translate: Arc<Translate>,
}

impl Reader {
    fn run(mut self, mut input: Box<dyn Read + Send>) {
        loop {
            let error = self.read(input);
            let Some(state) = self.state.upgrade() else {
                return;
            };
            {
                let mut state = state.lock().unwrap();
                state.output = None;
                state.answers = None;
            }
            drop(state);
            self.tell(Err(Error::io(error)));
            let Some(new) = self.connect_again() else {
                return;
            };
            input = new;
        }
    }

    fn tell(&self, event: Result<Event>) {
        self.handler.lock().unwrap().handle_event(event);
    }

    /// Until the connection is lost.
    fn read(&self, input: Box<dyn Read + Send>) -> io::Error {
        for line in BufReader::with_capacity(1 << 16, input).lines() {
            let message = match line.and_then(|line| Ok(serde_json::from_str(&line)?)) {
                Ok(message) => message,
                Err(error) => return error,
            };
            let Some(state) = self.state.upgrade() else {
                return io::ErrorKind::ConnectionAborted.into();
            };
            let state = state.lock().unwrap();
            match message {
                Message::Answer(result) => {
                    if let Some(answers) = &state.answers {
                        let _ = answers.send(result.map_err(Error::from));
                    }
                }
                Message::Event { mut event, paths } => {
                    let count = paths.len();
                    let data = resolve(&state, paths, &mut event.paths);
                    if event.paths.len() < count || !self.kinds.matches(&event.kind) {
                        // It isn't watched any more.
                        continue;
                    }
                    if let Some(data) = data {
                        event = event.set_user_data(data);
                    }
                    let refreshes = state.refreshes;
                    drop(state);
                    if refreshes {
                        event.paths.iter().for_each(|path| refresh(path));
                    }
                    self.tell(Ok(event));
                }
                Message::Error { failure, paths } => {
                    let mut error = Error::from(failure);
                    if let Some(data) = resolve(&state, paths, &mut error.paths) {
                        error = error.set_user_data(data);
                    }
                    drop(state);
                    self.tell(Err(error));
                }
            }
        }
        io::ErrorKind::ConnectionAborted.into()
    }

    /// None if nobody needs it any more.
    fn connect_again(&mut self) -> Option<Box<dyn Read + Send>> {
        let mut pause = Duration::from_millis(100);
        loop {
            self.state.upgrade()?;
            if let Ok(connection) = (self.connect)() {
                let state = self.state.upgrade()?;
                if let Some(input) = self.watch_again(&state, connection) {
                    return Some(input);
                }
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_secs(10));
        }
    }

    /// The answers come through the same connection as events, so they are left for `read`, which doesn't know
    /// who asked. A path that can't be watched any more is an error for the program.
    fn watch_again(
        &self,
        state: &Mutex<State>,
        mut connection: Connection,
    ) -> Option<Box<dyn Read + Send>> {
        let mut state = state.lock().unwrap();
        for (id, watch) in &state.watches {
            let request = watch.request(*id, &self.translate);
            send(&mut *connection.output, &request).ok()?;
        }
        let (tx, rx) = mpsc::channel();
        state.answers = Some(tx);
        state.output = Some(connection.output);
        let paths: Vec<_> = state
            .watches
            .values()
            .map(|watch| watch.path.clone())
            .collect();
        drop(state);
        let handler = self.handler.clone();
        // What happened in between is unknown, but only after it's watched again can it be read again.
        std::thread::spawn(move || {
            for path in paths {
                let event = match rx.recv_timeout(PATIENCE) {
                    Ok(Ok(())) => Ok(Event::new(EventKind::Other)
                        .set_flag(Flag::Rescan)
                        .add_path(path)),
                    Ok(Err(error)) => Err(error.add_path(path)),
                    Err(_) => return,
                };
                handler.lock().unwrap().handle_event(event);
            }
        });
        Some(connection.input)
    }
}

/// Has the filesystem forget what it knew about a path. The directory comes first, as it can say that there's no
/// such file.
#[cfg(target_os = "linux")]
fn refresh(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    for path in path.parent().into_iter().chain([path]) {
        let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return;
        };
        // SAFETY: The path ends with 0, and the result is only for the kernel to write to.
        unsafe {
            let mut result: libc::statx = std::mem::zeroed();
            let flags = libc::AT_STATX_FORCE_SYNC | libc::AT_SYMLINK_NOFOLLOW;
            let wanted = libc::STATX_BASIC_STATS;
            libc::statx(libc::AT_FDCWD, path.as_ptr(), flags, wanted, &mut result);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn refresh(_: &Path) {}

/// Adds what the paths are here. Returns the data for the last of them.
fn resolve(state: &State, paths: Vec<(u64, Names)>, to: &mut Vec<PathBuf>) -> Option<u64> {
    let mut data = None;
    for (watch, names) in paths {
        if let Some(watch) = state.watches.get(&watch)
            && names.is_below()
        {
            data = watch.config.user_data();
            to.push(if names.0.is_empty() {
                watch.path.clone()
            } else {
                watch.path.join(names.path())
            });
        }
    }
    data
}

impl Watch {
    fn request(&self, id: u64, translate: &Translate) -> Request {
        // The other side has its own current directory.
        let path = std::path::absolute(&self.path).unwrap_or_else(|_| self.path.clone());
        Request::Watch {
            watch: id,
            path: Names::new(&translate(&path)),
            recursive: self.config.recursive_mode() == RecursiveMode::Recursive,
        }
    }
}

impl Watcher for RelayWatcher {
    /// Always fails. See [`RelayWatcher::connect`].
    fn new<F: EventHandler>(_: F, _: Config) -> Result<Self> {
        Err(Error::generic("use RelayWatcher::connect"))
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        self.watch_with(path, WatchPathConfig::new(recursive_mode))
    }

    fn watch_with(&mut self, path: &Path, config: WatchPathConfig) -> Result<()> {
        let watch = Watch {
            path: path.to_owned(),
            config,
        };
        let mut state = self.state.lock().unwrap();
        let old = state.watches.iter().find(|(_, watch)| watch.path == path);
        let old = old.map(|(id, _)| *id);
        state.next += 1;
        let id = state.next;
        let request = watch.request(id, &self.translate);
        // Events can come before the answer.
        state.watches.insert(id, watch);
        drop(state);
        let result = self.ask(&request);
        let mut state = self.state.lock().unwrap();
        match &result {
            // The other side has replaced it, as it's the same path there.
            Ok(()) => _ = old.and_then(|old| state.watches.remove(&old)),
            Err(_) => _ = state.watches.remove(&id),
        }
        result.map_err(|error| error.add_path(path.to_owned()))
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let known = state.watches.iter().find(|(_, watch)| watch.path == path);
        let Some(id) = known.map(|(id, _)| *id) else {
            return Err(Error::watch_not_found().add_path(path.to_owned()));
        };
        state.watches.remove(&id);
        drop(state);
        self.ask(&Request::Unwatch { watch: id })
            .map_err(|error| error.add_path(path.to_owned()))
    }

    fn watched_paths(&self) -> Result<Vec<WatchedPath>> {
        let state = self.state.lock().unwrap();
        let watches = state.watches.values();
        Ok(watches
            .map(|watch| WatchedPath::new(watch.path.clone(), watch.config.recursive_mode()))
            .collect())
    }

    /// There's no kind for a watcher from another crate.
    fn kind() -> WatcherKind {
        WatcherKind::NullWatcher
    }
}
