//! A Watcher for Linux that watches whole filesystems with fanotify, which needs root.
//!
//! There is one mark for each filesystem, so nothing has to be listed, and no directory has to be known
//! before something happens in it. Each event has the identity of its directory. Root can open that, and
//! ask the kernel where it is now. Where it was at the time of the event follows from the events that
//! still wait: if there's a later one that moves or deletes the directory, that says where it was before.
//!
//! What has been found out is kept while it's useful, and can be forgotten whenever nothing waits.
//!
//! Not done: links aren't followed, it refuses a directory with mounts inside, and only the
//! nearest of overlapping watches gets an event.

use super::*;
use std::{
    io::{Read, Seek},
    os::unix::ffi::OsStringExt,
};

/// How many directories are kept when nothing waits.
const KEPT: usize = 1024;

/// After how many events in a directory that isn't watched the kernel gets told to ignore those.
const NOISY: u8 = 8;

/// Not directories, which can move into what is watched, nor files that move there.
const NOISE: u64 = libc::FAN_CREATE
    | libc::FAN_DELETE
    | libc::FAN_MODIFY
    | libc::FAN_ATTRIB
    | libc::FAN_CLOSE_WRITE
    | libc::FAN_EVENT_ON_CHILD;

struct WholeLoop {
    fan: OwnedFd,
    poll: mio::Poll,
    messages: mpsc::Receiver<Message>,
    handler: Box<dyn EventHandler>,
    kinds: EventKindMask,
    roots: HashMap<Id, Root>,
    /// A directory of each filesystem, to open others with.
    filesystems: HashMap<u32, OwnedFd>,
    /// Where directories are, at the time of the event that's being handled. None if it's not in anything.
    places: HashMap<Id, Option<Place>>,
    /// What was read. This can grow while it's handled.
    events: Vec<Raw>,
    /// The events that move or delete a directory.
    moves: HashMap<Id, Vec<usize>>,
    has_overflowed: bool,
    /// The mounts of this process. It may not be allowed to open that later.
    mounts: std::fs::File,
    /// How much happened in directories that aren't watched.
    noise: HashMap<Id, u8>,
    is_ignoring: bool,
    buffer: Box<[u8]>,
    tracker: usize,
}

impl Id {
    fn filesystem(&self) -> u32 {
        match self {
            Self::Short { bytes, .. } => bytes[0].into(),
            Self::Long(bytes) => u32::from_ne_bytes(bytes[..4].try_into().unwrap()),
        }
    }

    fn open(&self, filesystem: &OwnedFd) -> io::Result<OwnedFd> {
        let (kind, bytes) = match self {
            Self::Short { size, bytes } => (i32::from(bytes[1]), &bytes[2..2 + usize::from(*size)]),
            Self::Long(bytes) => {
                let kind = i32::from_ne_bytes(bytes[4..8].try_into().unwrap());
                (kind, &bytes[8..])
            }
        };
        #[repr(C, align(4))]
        struct Handle([u8; 136]);
        let mut handle = Handle([0; 136]);
        handle.0[..4].copy_from_slice(&(bytes.len() as u32).to_ne_bytes());
        handle.0[4..8].copy_from_slice(&kind.to_ne_bytes());
        handle.0[8..8 + bytes.len()].copy_from_slice(bytes);
        // SAFETY: The handle is as long as it says, and the descriptor is new.
        unsafe {
            let fd = libc::open_by_handle_at(
                filesystem.as_raw_fd(),
                (&raw mut handle).cast(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NONBLOCK,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(OwnedFd::from_raw_fd(fd))
        }
    }
}

pub(super) fn mark(fan: &OwnedFd, how: u32, fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: Without a path, it's about the open directory.
    let result = unsafe {
        libc::fanotify_mark(
            fan.as_raw_fd(),
            how | libc::FAN_MARK_FILESYSTEM,
            MASK & !libc::FAN_EVENT_ON_CHILD,
            fd.as_raw_fd(),
            std::ptr::null(),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl WholeLoop {
    fn run(mut self) {
        let mut events = mio::Events::with_capacity(4);
        loop {
            match self.poll.poll(&mut events, None) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.handler.handle_event(Err(Error::io(error)));
                    return;
                }
                Ok(()) => {}
            }
            for event in &events {
                if event.token() == EVENTS {
                    self.read_events();
                    continue;
                }
                while let Ok(message) = self.messages.try_recv() {
                    match message {
                        Message::Stop => return,
                        Message::Run(run) => run(),
                        Message::Watch(root, tx) => _ = tx.send(self.watch(root)),
                        Message::Unwatch(path, tx) => _ = tx.send(self.unwatch(&path)),
                        Message::Paths(tx) => {
                            let paths = self
                                .roots
                                .values()
                                .map(|root| WatchedPath::new(root.requested.clone(), root.mode()));
                            _ = tx.send(paths.collect());
                        }
                    }
                }
            }
        }
    }

    fn watch(&mut self, root: Root) -> Result<()> {
        // What happened until now isn't about this.
        self.read_events();
        let fail = |error| Err(Error::io_watch(error).add_path(root.requested.clone()));
        let fd = match open_directory(&root.path) {
            Ok(fd) => fd,
            Err(error) => return fail(error),
        };
        let id = match Id::of_directory(&fd) {
            Ok(id) => id,
            Err(error) => return fail(error),
        };
        match has_mounts(&self.mounts, &root.path) {
            Ok(false) => {}
            Ok(true) => return fail(io::Error::from_raw_os_error(libc::EXDEV)),
            Err(error) => return fail(error),
        }
        if !self.filesystems.contains_key(&id.filesystem()) {
            // Perhaps this filesystem can't open by handle.
            if let Err(error) = id
                .open(&fd)
                .and_then(|_| mark(&self.fan, libc::FAN_MARK_ADD, &fd))
            {
                return fail(error);
            }
            self.filesystems.insert(id.filesystem(), fd);
        }
        // Before anything in it can be missed.
        self.stop_ignoring();
        self.roots.insert(id, root);
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        let root = self.roots.iter().find(|(_, root)| root.path == path);
        let Some(id) = root.map(|(id, _)| id.clone()) else {
            return Err(Error::watch_not_found().add_path(path.to_owned()));
        };
        self.remove_root(&id);
        Ok(())
    }

    fn remove_root(&mut self, id: &Id) {
        self.roots.remove(id);
        let mut others = self.roots.keys();
        if !others.any(|other| other.filesystem() == id.filesystem())
            && let Some(fd) = self.filesystems.get(&id.filesystem())
        {
            // Without the rights to do that, it stays for the next one that's watched there.
            if mark(&self.fan, libc::FAN_MARK_REMOVE, fd).is_ok() {
                self.filesystems.remove(&id.filesystem());
            }
            self.places.clear();
        }
    }

    // ---- The events

    /// Reads everything that waits, after what is known already.
    fn read_waiting(&mut self) {
        let mut new = vec![];
        loop {
            // SAFETY: The kernel writes at most as much as fits.
            let count = unsafe {
                libc::read(
                    self.fan.as_raw_fd(),
                    self.buffer.as_mut_ptr().cast(),
                    self.buffer.len(),
                )
            };
            match usize::try_from(count) {
                Ok(count) if count > 0 => parse(&self.buffer[..count], &mut new),
                _ => break,
            }
        }
        if new.is_empty() {
            return;
        }
        self.has_overflowed |= new.iter().any(|event| event.is(libc::FAN_Q_OVERFLOW));
        for event in sort_merged(new) {
            if event.is(libc::FAN_ONDIR)
                && event.is(libc::FAN_RENAME | libc::FAN_DELETE)
                && let Some(item) = &event.item
            {
                let moves = self.moves.entry(item.clone()).or_default();
                moves.push(self.events.len());
            }
            self.events.push(event);
        }
    }

    fn read_events(&mut self) {
        loop {
            self.read_waiting();
            if self.events.is_empty() {
                break;
            }
            let mut index = 0;
            while index < self.events.len() && !self.has_overflowed {
                let event = self.events[index].clone();
                self.handle(event, index);
                index += 1;
            }
            let events = std::mem::take(&mut self.events);
            self.moves.clear();
            if std::mem::take(&mut self.has_overflowed) {
                self.begin_again();
            } else {
                self.check_renames(&events);
            }
        }
        // Nothing waits, so all of this can be found out again.
        if self.places.len() > KEPT {
            self.places = HashMap::new();
        }
        if self.noise.len() > KEPT {
            self.noise = HashMap::new();
        }
    }

    /// Events were lost.
    fn begin_again(&mut self) {
        self.places.clear();
        for (id, root) in &self.roots {
            let found = open_directory(&root.path).and_then(|fd| Id::of_directory(&fd));
            if found.is_ok_and(|found| found == *id) {
                continue;
            }
            let error = Error::path_not_found().add_path(root.requested.clone());
            self.handler.handle_event(Err(error));
        }
        let event = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        self.handler.handle_event(Ok(event));
    }

    /// Where a directory was when the event at `index` happened.
    fn place(&mut self, id: &Id, index: usize) -> Option<Place> {
        if let Some(place) = self.places.get(id) {
            return place.clone();
        }
        let mut tries = 0;
        let place = loop {
            let found = self.find(id);
            // If something has happened to it since, that has been reported by now.
            self.read_waiting();
            let moves = self.moves.get(id).map_or(&[][..], Vec::as_slice);
            // A directory can be in the event that's being handled as well, for an event about itself.
            if let Some(next) = moves.iter().find(|next| **next > index) {
                let next = &self.events[*next];
                let place = if next.is(libc::FAN_RENAME) {
                    &next.from
                } else {
                    &next.at
                };
                break place.clone();
            }
            match found {
                Ok(place) => break place,
                // It was just deleted, and the event comes in a moment. Unless another directory replaced it,
                // as there is none for that.
                Err(_) if tries < 6 && !self.has_overflowed => {
                    std::thread::sleep(std::time::Duration::from_micros(50 << tries));
                    tries += 1;
                }
                Err(error) => {
                    log::debug!("fanotify: can't find a directory: {error}");
                    break None;
                }
            }
        };
        self.places.insert(id.clone(), place.clone());
        place
    }

    /// Where a directory is now, unless it's the top of the filesystem.
    fn find(&self, id: &Id) -> io::Result<Option<Place>> {
        let Some(filesystem) = self.filesystems.get(&id.filesystem()) else {
            return Ok(None);
        };
        let fd = id.open(filesystem)?;
        // SAFETY: The descriptor is new.
        let above = unsafe {
            let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
            let above = libc::openat(fd.as_raw_fd(), c"..".as_ptr(), flags);
            if above < 0 {
                return Err(io::Error::last_os_error());
            }
            OwnedFd::from_raw_fd(above)
        };
        let parent = Id::of_directory(&above)?;
        if parent == *id || parent.filesystem() != id.filesystem() {
            return Ok(None);
        }
        let path = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
        // While it's being renamed, it can be seen at the new place before that is reported. But the
        // directory above is locked until then, also for listing it.
        let mut some = [0_u8; 512];
        // SAFETY: The kernel writes at most as much as fits.
        unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                above.as_raw_fd(),
                some.as_mut_ptr(),
                some.len(),
            )
        };
        let mut name = path.file_name().unwrap_or_default().as_bytes().to_vec();
        if name.ends_with(b" (deleted)") && fd_is_deleted(&fd) {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        name.shrink_to_fit();
        Ok(Some((parent, OsString::from_vec(name))))
    }

    /// The path that's reported for a place, if it's watched.
    fn path(&mut self, place: &Place, index: usize) -> Option<(PathBuf, Option<u64>)> {
        let mut names = vec![place.1.clone()];
        let mut id = place.0.clone();
        // Not deeper than anything can be, in case it's a circle.
        while names.len() < 1 << 12 {
            if let Some(root) = self.roots.get(&id)
                && (root.recursive || names.len() == 1)
            {
                let size = names.iter().map(|name| name.len() + 1).sum::<usize>();
                let mut path = PathBuf::with_capacity(root.requested.as_os_str().len() + size);
                path.push(&root.requested);
                path.extend(names.iter().rev());
                return Some((path, root.user_data));
            }
            let (above, name) = self.place(&id, index)?;
            names.push(name);
            id = above;
        }
        None
    }

    fn event(&mut self, kind: EventKind, place: &Place, index: usize) -> Option<Event> {
        let (path, data) = self.path(place, index)?;
        let event = Event::new(kind).add_path(path);
        Some(match data {
            Some(data) => event.set_user_data(data),
            None => event,
        })
    }

    fn send(&mut self, event: Event) {
        if self.kinds.matches(&event.kind) {
            self.handler.handle_event(Ok(event));
        }
    }

    fn handle(&mut self, event: Raw, index: usize) {
        let is_dir = event.is(libc::FAN_ONDIR);
        if event.is(libc::FAN_RENAME) {
            if let (Some(item), Some(from), Some(to)) = (&event.item, &event.from, &event.at) {
                self.rename(item, from, to, index, is_dir);
            }
            return;
        }
        let Some(mut at) = event.at.clone() else {
            return;
        };
        if at.1.is_empty() || at.1 == "." {
            // About the directory itself.
            if let Some(root) = self.roots.get(&at.0) {
                if event.is(libc::FAN_ATTRIB) {
                    let kind = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));
                    self.send(root.event(kind));
                }
                return;
            }
            match self.place(&at.0, index) {
                Some(place) => at = place,
                None => return,
            }
        }
        // One path for all that has been merged.
        let Some(found) = self.event(EventKind::Any, &at, index) else {
            if !is_dir {
                self.ignore(&at.0);
            }
            return self.forget(&event);
        };
        let folder = |yes, no| if is_dir { yes } else { no };
        let kinds = [
            (
                libc::FAN_CREATE,
                folder(
                    EventKind::Create(CreateKind::Folder),
                    EventKind::Create(CreateKind::File),
                ),
            ),
            (
                libc::FAN_MODIFY,
                EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            ),
            (
                libc::FAN_ATTRIB,
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            ),
            (
                libc::FAN_CLOSE_WRITE,
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
            ),
            (
                libc::FAN_DELETE,
                folder(
                    EventKind::Remove(RemoveKind::Folder),
                    EventKind::Remove(RemoveKind::File),
                ),
            ),
        ];
        for (mask, kind) in kinds {
            if event.is(mask) {
                let mut event = found.clone();
                event.kind = kind;
                self.send(event);
            }
        }
        self.forget(&event);
    }

    /// The kernel can forget this again whenever it needs memory. That's why it doesn't cost any.
    fn ignore(&mut self, id: &Id) {
        let count = self.noise.entry(id.clone()).or_default();
        *count = count.saturating_add(1);
        if *count != NOISY {
            return;
        }
        let Some(filesystem) = self.filesystems.get(&id.filesystem()) else {
            return;
        };
        if let Ok(fd) = id.open(filesystem) {
            let how = libc::FAN_MARK_ADD | libc::FAN_MARK_EVICTABLE | libc::FAN_MARK_IGNORE_SURV;
            // SAFETY: Without a path, it's about the open directory.
            let result = unsafe {
                libc::fanotify_mark(
                    self.fan.as_raw_fd(),
                    how,
                    NOISE,
                    fd.as_raw_fd(),
                    std::ptr::null(),
                )
            };
            self.is_ignoring |= result == 0;
        }
    }

    /// Something can be inside now that was ignored.
    fn stop_ignoring(&mut self) -> bool {
        self.noise.clear();
        let was_ignoring = std::mem::take(&mut self.is_ignoring);
        if was_ignoring {
            // SAFETY: This is about all marks of directories, not those of filesystems.
            unsafe {
                libc::fanotify_mark(
                    self.fan.as_raw_fd(),
                    libc::FAN_MARK_FLUSH,
                    0,
                    libc::AT_FDCWD,
                    std::ptr::null(),
                )
            };
        }
        was_ignoring
    }

    /// If it's about a directory that's gone.
    fn forget(&mut self, event: &Raw) {
        if event.is(libc::FAN_ONDIR)
            && event.is(libc::FAN_DELETE)
            && let Some(item) = &event.item
        {
            self.places.remove(item);
            if let Some(root) = self.roots.get(item) {
                self.send(root.event(EventKind::Remove(RemoveKind::Folder)));
                self.remove_root(item);
            }
        }
    }

    fn rename(&mut self, item: &Id, from: &Place, to: &Place, index: usize, is_dir: bool) {
        self.tracker = self.tracker.wrapping_add(1);
        let tracker = self.tracker;
        let name = |mode| EventKind::Modify(ModifyKind::Name(mode));
        if let Some(root) = self.roots.get(item) {
            self.send(root.event(name(RenameMode::From)));
        }
        let from_event = self.event(name(RenameMode::From), from, index);
        let to_event = self.event(name(RenameMode::To), to, index);
        if is_dir && let Some(place) = self.places.get_mut(item) {
            *place = Some(to.clone());
        }
        let both = from_event.as_ref().zip(to_event.as_ref());
        let both = both.map(|(from, to)| {
            Event::new(name(RenameMode::Both))
                .add_path(from.paths[0].clone())
                .add_path(to.paths[0].clone())
        });
        let rescan = to_event
            .as_ref()
            .filter(|_| is_dir && from_event.is_none())
            .map(|event| Event::new(EventKind::Other).add_path(event.paths[0].clone()));
        for event in [from_event, to_event, both].into_iter().flatten() {
            self.send(event.set_tracker(tracker));
        }
        if let Some(rescan) = rescan
            && self.stop_ignoring()
        {
            // Until now, what happened in there may have been ignored.
            self.handler.handle_event(Ok(rescan.set_flag(Flag::Rescan)));
        }
    }

    /// Whether `item` is at a place now, if the directory of that place is there.
    fn is_at(&self, place: &Place, item: &Id) -> Option<bool> {
        let filesystem_fd = self.filesystems.get(&place.0.filesystem())?;
        let fd = place.0.open(filesystem_fd).ok()?;
        let name = CString::new(place.1.as_bytes()).ok()?;
        let filesystem = filesystem(&fd).ok()?;
        Some(Id::of(&fd, &name, filesystem).is_ok_and(|found| found == *item))
    }

    /// The same rename twice is one event, if both are waiting. So something can be where another event had
    /// it, or be gone.
    fn check_renames(&mut self, events: &[Raw]) {
        let mut renames: HashMap<&Id, Vec<&Raw>> = HashMap::new();
        for event in events.iter().filter(|event| event.is(libc::FAN_RENAME)) {
            if let Some(item) = &event.item {
                renames.entry(item).or_default().push(event);
            }
        }
        for (item, events) in renames.into_iter().filter(|(_, events)| events.len() > 1) {
            let is_dir = events[0].is(libc::FAN_ONDIR);
            let Some(last) = events.last().and_then(|event| event.at.clone()) else {
                continue;
            };
            if self.is_at(&last, item) != Some(false) {
                continue;
            }
            let mut places = events.iter().flat_map(|event| [&event.from, &event.at]);
            let place = places.find_map(|place| {
                let place = place.as_ref()?;
                (self.is_at(place, item) == Some(true)).then(|| place.clone())
            });
            if let Some(place) = place {
                self.rename(item, &last, &place, usize::MAX, is_dir);
            }
        }
    }
}

/// Whether something is mounted inside, which can be another filesystem.
fn has_mounts(mut file: &std::fs::File, path: &Path) -> io::Result<bool> {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let mut mounts = vec![];
    file.seek(io::SeekFrom::Start(0))?;
    file.read_to_end(&mut mounts)?;
    Ok(mounts.split(|byte| *byte == b'\n').any(|line| {
        // Special characters are written as octal numbers there.
        let mount = line.split(|byte| *byte == b' ').nth(4).unwrap_or_default();
        let mut name = vec![];
        let mut index = 0;
        while index < mount.len() {
            let octal = mount
                .get(index + 1..index + 4)
                .filter(|_| mount[index] == b'\\');
            let octal = octal.and_then(|text| std::str::from_utf8(text).ok());
            match octal.and_then(|text| u8::from_str_radix(text, 8).ok()) {
                Some(byte) => {
                    name.push(byte);
                    index += 4;
                }
                None => {
                    name.push(mount[index]);
                    index += 1;
                }
            }
        }
        let name = Path::new(OsStr::from_bytes(&name));
        name != path && name.starts_with(&path)
    }))
}

fn fd_is_deleted(fd: &OwnedFd) -> bool {
    // SAFETY: The kernel fills it, if that works.
    unsafe {
        let mut stat: libc::stat = std::mem::zeroed();
        libc::fstat(fd.as_raw_fd(), &mut stat) != 0 || stat.st_nlink == 0
    }
}

/// A [`Watcher`] that uses fanotify for whole filesystems, which needs root.
#[derive(Debug)]
pub struct WholeFanotifyWatcher(FanotifyWatcher);

impl WholeFanotifyWatcher {
    /// Does something in the thread that watches. Linux has privileges for each thread.
    pub(crate) fn run(&self, run: impl FnOnce() + Send + 'static) -> Result<()> {
        self.0.ask(|tx| {
            Message::Run(Box::new(move || {
                run();
                let _ = tx.send(());
            }))
        })
    }
}

impl Watcher for WholeFanotifyWatcher {
    fn new<F: EventHandler>(event_handler: F, config: Config) -> Result<Self> {
        let (fan, poll, waker) = open_fan()?;
        let (tx, rx) = mpsc::channel();
        let event_loop = WholeLoop {
            fan,
            poll,
            messages: rx,
            handler: Box::new(event_handler),
            kinds: config.event_kinds(),
            roots: HashMap::new(),
            filesystems: HashMap::new(),
            places: HashMap::new(),
            events: vec![],
            moves: HashMap::new(),
            has_overflowed: false,
            mounts: std::fs::File::open("/proc/self/mountinfo").map_err(Error::io)?,
            noise: HashMap::new(),
            is_ignoring: false,
            buffer: vec![0; 1 << 16].into(),
            tracker: 0,
        };
        FanotifyWatcher::start(tx, waker, move || event_loop.run()).map(Self)
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        self.0.watch(path, recursive_mode)
    }

    fn watch_with(&mut self, path: &Path, config: notify::WatchPathConfig) -> Result<()> {
        self.0.watch_with(path, config)
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        self.0.unwatch(path)
    }

    fn watched_paths(&self) -> Result<Vec<WatchedPath>> {
        self.0.watched_paths()
    }

    fn kind() -> WatcherKind {
        KIND
    }
}
