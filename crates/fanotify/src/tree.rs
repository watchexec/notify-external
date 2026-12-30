//! A Watcher for Linux that uses fanotify, one directory at a time, or with a descriptor from elsewhere.
//!
//! - Each event has the identity of the directory (its file handle), and of what changed in it. A rename
//!   is one event with both names.
//! - So the directories are a tree by identity, and a rename moves one node. No paths are stored.
//! - A directory is opened once, and everything is done with that descriptor: check that it's the
//!   expected one, watch it, and list it. It can't be mixed up with another one at the same path.
//! - The kernel merges what happens to one entry into the first event for it that is still waiting. Their
//!   order is lost, see `sort_merged`.

mod whole;
pub use whole::WholeFanotifyWatcher;

use notify::{
    Config, Error, ErrorKind, EventHandler, RecursiveMode, Result, WatchedPath, Watcher,
    WatcherKind, event::*,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, hash_map::Entry},
    ffi::{CStr, CString, OsStr, OsString},
    hash::{BuildHasher, Hasher, RandomState},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicI32, Ordering},
        mpsc,
    },
};

/// There's no kind for watchers from other crates, and this is the nearest.
pub(crate) const KIND: WatcherKind = WatcherKind::Inotify;

const EVENTS: mio::Token = mio::Token(0);
const MESSAGES: mio::Token = mio::Token(1);

const MASK: u64 = libc::FAN_CREATE
    | libc::FAN_DELETE
    | libc::FAN_RENAME
    | libc::FAN_MODIFY
    | libc::FAN_CLOSE_WRITE
    | libc::FAN_ATTRIB
    | libc::FAN_ONDIR
    | libc::FAN_EVENT_ON_CHILD;

/// For others, the directory above has events for the same.
const ROOT_MASK: u64 = libc::FAN_DELETE_SELF | libc::FAN_MOVE_SELF;

/// The filesystem and the file handle. It stays the same for as long as the file exists.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Id {
    /// Up to 20 bytes of the handle, which is enough for all but overlayfs and a few others.
    Short {
        size: u8,
        bytes: [u8; 22],
    },
    Long(Box<[u8]>),
}

thread_local! {
    /// The filesystems that were seen, so that each file only needs a number.
    static FILESYSTEMS: RefCell<Vec<[u8; 8]>> = const { RefCell::new(vec![]) };
}

impl Id {
    fn new(filesystem: [u8; 8], kind: i32, handle: &[u8]) -> Self {
        let number = FILESYSTEMS.with_borrow_mut(|all| {
            all.iter()
                .position(|known| *known == filesystem)
                .unwrap_or_else(|| {
                    all.push(filesystem);
                    all.len() - 1
                })
        });
        if handle.len() <= 20
            && let (Ok(number), Ok(kind)) = (u8::try_from(number), u8::try_from(kind))
        {
            let mut bytes = [0; 22];
            bytes[0] = number;
            bytes[1] = kind;
            bytes[2..2 + handle.len()].copy_from_slice(handle);
            let size = handle.len() as u8;
            return Self::Short { size, bytes };
        }
        let head = [&(number as u32).to_ne_bytes()[..], &kind.to_ne_bytes()];
        Self::Long([head[0], head[1], handle].concat().into())
    }

    /// The identity of what is called `name` in the directory `at`, or of `at` itself without a name.
    fn of(at: &OwnedFd, name: &CStr, filesystem: [u8; 8]) -> io::Result<Self> {
        #[repr(C)]
        struct Handle {
            head: libc::file_handle,
            bytes: [u8; 128],
        }
        let mut handle: Handle = unsafe { std::mem::zeroed() };
        let mut flags = HANDLE_FLAGS.load(Ordering::Relaxed);
        if name.is_empty() {
            flags |= libc::AT_EMPTY_PATH;
        }
        loop {
            handle.head.handle_bytes = 128;
            // SAFETY: There is room for as many bytes as `handle_bytes` says.
            let result = unsafe {
                libc::name_to_handle_at(
                    at.as_raw_fd(),
                    name.as_ptr(),
                    (&raw mut handle).cast(),
                    &mut 0,
                    flags,
                )
            };
            if result == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINVAL) && flags & libc::AT_HANDLE_FID != 0 {
                // Before Linux 6.5. Then it only works where files can also be opened by handle.
                HANDLE_FLAGS.store(0, Ordering::Relaxed);
                flags &= !libc::AT_HANDLE_FID;
                continue;
            }
            return Err(error);
        }
        let size = handle.head.handle_bytes as usize;
        // SAFETY: The kernel filled `size` bytes, which begin right after the head.
        let bytes =
            unsafe { std::slice::from_raw_parts((&raw const handle).cast::<u8>().add(8), size) };
        Ok(Self::new(filesystem, handle.head.handle_type, bytes))
    }

    fn of_directory(fd: &OwnedFd) -> io::Result<Self> {
        Self::of(fd, c"", filesystem(fd)?)
    }

    /// Whether only the filesystem is another one.
    ///
    /// That's so for the root of a mount, or of a subvolume, when it's seen from outside.
    fn is_seen_from_outside(&self, inside: &Self) -> bool {
        match (self, inside) {
            (
                Self::Short { size, bytes },
                Self::Short {
                    size: other_size,
                    bytes: other,
                },
            ) => size == other_size && bytes[1..] == other[1..],
            (Self::Long(bytes), Self::Long(other)) => bytes[4..] == other[4..],
            _ => false,
        }
    }
}

static HANDLE_FLAGS: AtomicI32 = AtomicI32::new(libc::AT_HANDLE_FID);

fn filesystem(at: &OwnedFd) -> io::Result<[u8; 8]> {
    // SAFETY: It's only used if the kernel filled it, and `fsid_t` has 8 bytes.
    unsafe {
        let mut stat: libc::statfs = std::mem::zeroed();
        if libc::fstatfs(at.as_raw_fd(), &mut stat) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(std::mem::transmute::<libc::fsid_t, [u8; 8]>(stat.f_fsid))
    }
}

/// An entry of a directory.
type Place = (Id, OsString);

/// An event, as the kernel has it.
#[derive(Clone)]
struct Raw {
    mask: u64,
    item: Option<Id>,
    /// Where it happened, or the new name in a rename.
    at: Option<Place>,
    from: Option<Place>,
}

impl Raw {
    fn is(&self, mask: u64) -> bool {
        self.mask & mask != 0
    }

    /// Puts `item` at a place.
    fn arrives(&self, place: &Place, item: &Id) -> bool {
        self.is(libc::FAN_CREATE | libc::FAN_RENAME)
            && self.at.as_ref() == Some(place)
            && self.item.as_ref() == Some(item)
    }
}

fn parse(mut data: &[u8], events: &mut Vec<Raw>) {
    let u32_at = |data: &[u8], at: usize| u32::from_ne_bytes(data[at..at + 4].try_into().unwrap());
    while data.len() >= 24 {
        let length = u32_at(data, 0) as usize;
        let head = usize::from(u16::from_ne_bytes([data[6], data[7]]));
        let mut raw = Raw {
            mask: u64::from_ne_bytes(data[8..16].try_into().unwrap()),
            item: None,
            at: None,
            from: None,
        };
        let mut infos = &data[head..length];
        while infos.len() >= 20 {
            let size = usize::from(u16::from_ne_bytes([infos[2], infos[3]]));
            let count = u32_at(infos, 12) as usize;
            let id = Id::new(
                infos[4..12].try_into().unwrap(),
                u32_at(infos, 16) as i32,
                &infos[20..20 + count],
            );
            let name = infos[20 + count..size].split(|byte| *byte == 0).next();
            let place = (
                id.clone(),
                OsStr::from_bytes(name.unwrap_or_default()).to_owned(),
            );
            match infos[0] {
                // Overlayfs doesn't always know it for a deletion.
                libc::FAN_EVENT_INFO_TYPE_FID if count > 0 => raw.item = Some(id),
                libc::FAN_EVENT_INFO_TYPE_OLD_DFID_NAME => raw.from = Some(place),
                libc::FAN_EVENT_INFO_TYPE_DFID_NAME
                | libc::FAN_EVENT_INFO_TYPE_NEW_DFID_NAME
                | libc::FAN_EVENT_INFO_TYPE_DFID => raw.at = Some(place),
                _ => {}
            }
            infos = &infos[size..];
        }
        events.push(raw);
        data = &data[length..];
    }
}

/// Undoes what merging does to the order.
///
/// A deletion can be merged into an earlier event for the same entry, though the file went away and
/// came back in between. But nothing can happen to a file after its last link is gone.
fn sort_merged(events: Vec<Raw>) -> Vec<Raw> {
    let last: HashMap<_, _> = (events.iter().enumerate())
        .filter_map(|(index, event)| Some((event.item.clone()?, index)))
        .collect();
    let mut sorted = Vec::with_capacity(events.len());
    let mut later: HashMap<usize, Vec<Raw>> = HashMap::new();
    for (index, mut event) in events.into_iter().enumerate() {
        let end = event.item.as_ref().and_then(|item| last.get(item).copied());
        if let Some(end) = end.filter(|end| *end > index && event.is(libc::FAN_DELETE)) {
            later.entry(end).or_default().push(Raw {
                mask: event.mask & (libc::FAN_DELETE | libc::FAN_ONDIR),
                ..event.clone()
            });
            event.mask &= !libc::FAN_DELETE;
        }
        sorted.push(event);
        sorted.extend(later.remove(&index).unwrap_or_default());
    }
    sorted
}

#[derive(Debug)]
struct Root {
    path: PathBuf,
    requested: PathBuf,
    recursive: bool,
    user_data: Option<u64>,
}

impl Root {
    fn mode(&self) -> RecursiveMode {
        if self.recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        }
    }

    fn event(&self, kind: EventKind) -> Event {
        let event = Event::new(kind).add_path(self.requested.clone());
        match self.user_data {
            Some(data) => event.set_user_data(data),
            None => event,
        }
    }
}

/// The number of a directory in the tree.
type Key = u32;
const NONE: Key = Key::MAX;

struct Dir {
    id: Id,
    name: Box<OsStr>,
    parent: Key,
    first_child: Key,
    next: Key,
    previous: Key,
    is_root: bool,
    /// Not if it wasn't where it was said to be. Then there are more events to come.
    watched: bool,
    /// The error was reported.
    refused: bool,
}

/// The directories. There can be very many, so each takes as little as possible.
#[derive(Default)]
struct Tree {
    dirs: Vec<Dir>,
    free: Vec<Key>,
    /// By the hash of the identity, which isn't stored again.
    keys: HashMap<u64, Key, AsItIs>,
    /// Those that have the same hash as another one.
    others: Vec<Key>,
    hasher: RandomState,
    roots: HashMap<Key, Root>,
}

/// For keys that are hashes already.
#[derive(Clone, Default)]
struct AsItIs(u64);

impl BuildHasher for AsItIs {
    type Hasher = Self;

    fn build_hasher(&self) -> Self {
        Self(0)
    }
}

impl Hasher for AsItIs {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, _: &[u8]) {
        unreachable!("only used for u64")
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

impl Tree {
    fn dir(&self, key: Key) -> &Dir {
        &self.dirs[key as usize]
    }

    fn dir_mut(&mut self, key: Key) -> &mut Dir {
        &mut self.dirs[key as usize]
    }

    fn key(&self, id: &Id) -> Option<Key> {
        let key = *self.keys.get(&self.hasher.hash_one(id))?;
        if self.dir(key).id == *id {
            return Some(key);
        }
        let mut others = self.others.iter().copied();
        others.find(|key| self.dir(*key).id == *id)
    }

    fn get(&self, id: &Id) -> Option<&Dir> {
        Some(self.dir(self.key(id)?))
    }

    fn get_mut(&mut self, id: &Id) -> Option<&mut Dir> {
        let key = self.key(id)?;
        Some(self.dir_mut(key))
    }

    fn contains(&self, id: &Id) -> bool {
        self.key(id).is_some()
    }

    fn parent(&self, id: &Id) -> Option<Place> {
        let dir = self.get(id)?;
        (dir.parent != NONE).then(|| (self.dir(dir.parent).id.clone(), (*dir.name).to_owned()))
    }

    fn root(&self, id: &Id) -> Option<&Root> {
        let mut key = self.key(id)?;
        while !self.dir(key).is_root {
            key = self.dir(key).parent;
            if key == NONE {
                return None;
            }
        }
        self.roots.get(&key)
    }

    /// The path of an entry, on the disk or as it is reported.
    fn path(&self, id: &Id, name: &OsStr, requested: bool) -> Option<PathBuf> {
        let mut key = self.key(id)?;
        let mut names = vec![name];
        let mut size = name.len() + 1;
        while !self.dir(key).is_root {
            let dir = self.dir(key);
            names.push(&dir.name);
            size += dir.name.len() + 1;
            key = dir.parent;
            if key == NONE {
                return None;
            }
        }
        let root = &self.roots[&key];
        let root = if requested {
            &root.requested
        } else {
            &root.path
        };
        let mut path = PathBuf::with_capacity(root.as_os_str().len() + size);
        path.push(root);
        path.extend(names.iter().rev().filter(|name| !name.is_empty()));
        Some(path)
    }

    /// Whether `id` is `above`, or in it.
    fn is_in(&self, id: &Id, above: &Id) -> bool {
        let (Some(mut key), Some(above)) = (self.key(id), self.key(above)) else {
            return false;
        };
        while key != above {
            key = self.dir(key).parent;
            if key == NONE {
                return false;
            }
        }
        true
    }

    fn children(&self, key: Key) -> impl Iterator<Item = Key> {
        let some = |key| (key != NONE).then_some(key);
        std::iter::successors(some(self.dir(key).first_child), move |key| {
            some(self.dir(*key).next)
        })
    }

    /// The directory at a place. This goes through all that are next to it.
    fn child(&self, place: &Place) -> Option<&Id> {
        let children = self.children(self.key(&place.0)?);
        children
            .map(|key| self.dir(key))
            .find(|dir| *dir.name == *place.1)
            .map(|dir| &dir.id)
    }

    fn add(&mut self, id: &Id) -> Key {
        if let Some(key) = self.key(id) {
            return key;
        }
        let dir = Dir {
            id: id.clone(),
            name: Box::default(),
            parent: NONE,
            first_child: NONE,
            next: NONE,
            previous: NONE,
            is_root: false,
            watched: false,
            refused: false,
        };
        let key = if let Some(key) = self.free.pop() {
            *self.dir_mut(key) = dir;
            key
        } else {
            self.dirs.push(dir);
            (self.dirs.len() - 1) as Key
        };
        self.index(key);
        key
    }

    fn index(&mut self, key: Key) {
        match self
            .keys
            .entry(self.hasher.hash_one(&self.dirs[key as usize].id))
        {
            Entry::Vacant(entry) => _ = entry.insert(key),
            Entry::Occupied(_) => self.others.push(key),
        }
    }

    fn unindex(&mut self, key: Key) {
        let hash = self.hasher.hash_one(&self.dir(key).id);
        if self.keys.get(&hash) != Some(&key) {
            self.others.retain(|other| *other != key);
            return;
        }
        self.keys.remove(&hash);
        let same = |other: &Key| self.hasher.hash_one(&self.dir(*other).id) == hash;
        if let Some(index) = self.others.iter().position(same) {
            let other = self.others.swap_remove(index);
            self.keys.insert(hash, other);
        }
    }

    fn rename_id(&mut self, old: &Id, new: &Id) {
        if let Some(key) = self.key(old) {
            self.unindex(key);
            self.dir_mut(key).id = new.clone();
            self.index(key);
        }
    }

    fn detach(&mut self, key: Key) {
        let Dir {
            parent,
            next,
            previous,
            ..
        } = *self.dir(key);
        if parent == NONE {
            return;
        }
        match previous {
            NONE => self.dir_mut(parent).first_child = next,
            _ => self.dir_mut(previous).next = next,
        }
        if next != NONE {
            self.dir_mut(next).previous = previous;
        }
        let dir = self.dir_mut(key);
        (dir.parent, dir.next, dir.previous) = (NONE, NONE, NONE);
    }

    /// Puts a directory where it is, and what is in it with it.
    fn attach(&mut self, id: &Id, place: &Place) {
        let parent = self.key(&place.0).expect("a known directory");
        let key = self.add(id);
        self.detach(key);
        let next = std::mem::replace(&mut self.dir_mut(parent).first_child, key);
        if next != NONE {
            self.dir_mut(next).previous = key;
        }
        let dir = self.dir_mut(key);
        dir.parent = parent;
        dir.next = next;
        if *dir.name != *place.1 {
            dir.name = place.1.as_os_str().into();
        }
    }

    /// Removes a directory and what is in it. Returns their identities.
    fn remove(&mut self, id: &Id) -> Vec<Id> {
        let Some(key) = self.key(id) else {
            return vec![];
        };
        self.detach(key);
        let mut todo = vec![key];
        let mut removed = vec![];
        while let Some(key) = todo.pop() {
            todo.extend(self.children(key));
            self.unindex(key);
            self.roots.remove(&key);
            let dir = self.dir_mut(key);
            dir.name = Box::default();
            (dir.parent, dir.first_child) = (NONE, NONE);
            removed.push(dir.id.clone());
            self.free.push(key);
        }
        removed
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Content {
    Silent,
    Created,
}

enum Message {
    /// Something to do in the thread that watches.
    Run(Box<dyn FnOnce() + Send>),
    Watch(Root, mpsc::SyncSender<Result<()>>),
    Unwatch(PathBuf, mpsc::SyncSender<Result<()>>),
    Paths(mpsc::SyncSender<Vec<WatchedPath>>),
    Stop,
}

struct EventLoop {
    fan: OwnedFd,
    /// The whole filesystem is watched already, so directories only have to be known.
    is_whole: bool,
    /// There can be more events in those that were read already.
    is_handling: bool,
    poll: mio::Poll,
    messages: mpsc::Receiver<Message>,
    handler: Box<dyn EventHandler>,
    kinds: EventKindMask,
    tree: Tree,
    unwatched: HashSet<Id>,
    /// What was found in directories by listing, while events for the same can still be waiting.
    listed: HashMap<Id, HashMap<OsString, Id>>,
    /// Events that were read already.
    waiting: Vec<Raw>,
    buffer: Box<[u8]>,
    /// What to report, once everything new is watched.
    report: Vec<Result<Event>>,
    tracker: usize,
    /// Begin again after these events.
    is_mixed_up: bool,
}

impl EventLoop {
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
                match event.token() {
                    EVENTS => self.read_events(),
                    _ => {
                        while let Ok(message) = self.messages.try_recv() {
                            match message {
                                Message::Stop => return,
                                Message::Run(run) => run(),
                                Message::Watch(root, tx) => {
                                    _ = tx.send(self.watch(root));
                                    // There's no other notice for what was read in between.
                                    self.read_events();
                                }
                                Message::Unwatch(path, tx) => _ = tx.send(self.unwatch(&path)),
                                Message::Paths(tx) => {
                                    let paths = self.tree.roots.values().map(|root| {
                                        WatchedPath::new(root.requested.clone(), root.mode())
                                    });
                                    _ = tx.send(paths.collect());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // ---- The tree

    fn is_recursive(&self, id: &Id) -> bool {
        self.tree.root(id).is_some_and(|root| root.recursive)
    }

    fn insert(&mut self, id: &Id, place: &Place) {
        if self.tree.is_in(&place.0, id) {
            // What was found on the disk doesn't fit with the events until now.
            self.is_mixed_up = true;
            return;
        }
        self.tree.attach(id, place);
        let dir = self.tree.get(id).unwrap();
        if !dir.watched && !dir.refused {
            self.unwatched.insert(id.clone());
        }
    }

    /// Forgets a directory and what is in it.
    ///
    /// The kernel stops watching it if it was deleted. If it went elsewhere, it can't be reached to stop
    /// that, so its events are ignored.
    fn forget(&mut self, id: &Id) {
        for id in self.tree.remove(id) {
            self.unwatched.remove(&id);
            self.listed.remove(&id);
        }
    }

    // ---- The disk

    /// Watches a directory of the tree and lists it, in this order, so there's no gap. False if it isn't
    /// where the tree has it: then more events are waiting that say where it went.
    fn enter(&mut self, id: &Id, content: Content) -> bool {
        let Some(path) = self.tree.path(id, OsStr::new(""), false) else {
            return false;
        };
        let refuse = |this: &mut Self, id: &Id, error: Error| {
            let path = this.tree.path(id, OsStr::new(""), true);
            let error = error.add_path(path.unwrap_or_default());
            this.report.push(Err(error));
            this.unwatched.remove(id);
            this.tree.get_mut(id).unwrap().refused = true;
            true
        };
        let fd = match open_directory(&path) {
            Ok(fd) => fd,
            Err(error) if is_gone(&error) => return false,
            Err(error) => return refuse(self, id, Error::io(error)),
        };
        let filesystem = match filesystem(&fd) {
            Ok(filesystem) => filesystem,
            Err(error) => return refuse(self, id, Error::io(error)),
        };
        let inside = match Id::of(&fd, c"", filesystem) {
            Ok(found) if found == *id => None,
            Ok(found) if id.is_seen_from_outside(&found) && !self.tree.contains(&found) => {
                self.unwatched.remove(id);
                self.tree.rename_id(id, &found);
                Some(found)
            }
            Ok(_) => return false,
            Err(error) => return refuse(self, id, Error::io(error)),
        };
        let id = inside.as_ref().unwrap_or(id);
        let is_root = self.tree.get(id).unwrap().is_root;
        if let Err(error) = self.mark(&fd, is_root) {
            return refuse(self, id, mark_error(error));
        }
        let recursive = self.is_recursive(id);
        let names = list(&fd);
        // Gone already, if that fails. There's an event for it.
        let identify = |name: &CStr| Id::of(&fd, name, filesystem).ok();
        let mut found: Vec<_> = (names.into_iter())
            .map(|(name, is_dir)| {
                let item = (is_dir && recursive).then(|| identify(&name)).flatten();
                (name, item, is_dir)
            })
            .collect();
        // Usually nothing has happened since it was marked, so what was found is all there is to know.
        // Otherwise, each entry is needed to tell which of the events are older than the listing.
        self.read_waiting();
        let is_quiet = self.waiting.is_empty() && self.report.is_empty() && !self.is_handling;
        if !is_quiet {
            for (name, item, _) in &mut found {
                *item = item.take().or_else(|| identify(name));
            }
            found.retain(|(_, item, _)| item.is_some());
        }
        let is_followed = |item: &Option<Id>, is_dir: bool| item.is_some() && is_dir && recursive;
        for (_, item, is_dir) in &found {
            if is_followed(item, *is_dir) && self.tree.is_in(id, item.as_ref().unwrap()) {
                // This was above. So this one has moved as well since it was opened.
                return false;
            }
        }
        self.unwatched.remove(id);
        self.tree.get_mut(id).unwrap().watched = true;
        found.retain(|(name, item, is_dir)| {
            // Or it has been found elsewhere since.
            !is_followed(item, *is_dir)
                || !self.tree.contains(item.as_ref().unwrap())
                || identify(name) == *item
        });
        // This goes on in what is in it, and the number of open files is limited.
        drop(fd);
        let found: Vec<_> = (found.into_iter())
            .map(|(name, item, is_dir)| {
                let name = OsStr::from_bytes(name.to_bytes()).to_owned();
                if !is_quiet && let Some(item) = &item {
                    let listed = self.listed.entry(id.clone()).or_default();
                    listed.insert(name.clone(), item.clone());
                }
                let place = (id.clone(), name);
                let item = item.filter(|_| is_dir && recursive);
                if let Some(item) = &item {
                    self.insert(item, &place);
                }
                (place, item, is_dir)
            })
            .collect();
        for (place, item, is_dir) in found {
            if let Some(item) = item {
                if self.tree.parent(&item).as_ref() != Some(&place) {
                    // It was found elsewhere while going through the ones before.
                    continue;
                }
                let at = self.report.len();
                if self.enter(&item, content) {
                    // Before what is in it.
                    if content == Content::Created {
                        let event = self.event(EventKind::Create(CreateKind::Folder), &place);
                        self.report.splice(at..at, event.map(Ok));
                    }
                } else if let Some(listed) = self.listed.get_mut(id) {
                    listed.remove(&place.1);
                }
            } else if content == Content::Created {
                let kind = if is_dir {
                    CreateKind::Folder
                } else {
                    CreateKind::File
                };
                self.tell(EventKind::Create(kind), &place);
            }
        }
        true
    }

    fn mark(&self, fd: &OwnedFd, is_root: bool) -> io::Result<()> {
        if self.is_whole {
            return Ok(());
        }
        // SAFETY: Without a path, it's about the open directory.
        let result = unsafe {
            libc::fanotify_mark(
                self.fan.as_raw_fd(),
                libc::FAN_MARK_ADD,
                if is_root { MASK | ROOT_MASK } else { MASK },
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

    // ---- What was asked for

    fn watch(&mut self, root: Root) -> Result<()> {
        let fail = |error: Error| Err(error.add_path(root.requested.clone()));
        let fd = match open_directory(&root.path) {
            Ok(fd) => fd,
            Err(error) => return fail(Error::io_watch(error)),
        };
        let id = match Id::of_directory(&fd) {
            Ok(id) => id,
            Err(error) => return fail(Error::io_watch(error)),
        };
        if let Err(error) = self.mark(&fd, true) {
            return fail(mark_error(error));
        }
        drop(fd);
        self.forget(&id);
        let key = self.tree.add(&id);
        self.tree.dir_mut(key).is_root = true;
        self.tree.roots.insert(key, root);
        self.enter(&id, Content::Silent);
        self.send();
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        let root = self.tree.roots.iter().find(|(_, root)| root.path == path);
        let Some(&root) = root.map(|(key, _)| key) else {
            return Err(Error::watch_not_found().add_path(path.to_owned()));
        };
        let mut todo = if self.is_whole { vec![] } else { vec![root] };
        while let Some(key) = todo.pop() {
            todo.extend(self.tree.children(key));
            let id = &self.tree.dir(key).id;
            if let Some(path) = self.tree.path(id, OsStr::new(""), false)
                && let Ok(fd) = open_directory(&path)
                && Id::of_directory(&fd).is_ok_and(|found| found == *id)
            {
                // SAFETY: As in `mark`.
                unsafe {
                    libc::fanotify_mark(
                        self.fan.as_raw_fd(),
                        libc::FAN_MARK_REMOVE,
                        MASK | ROOT_MASK,
                        fd.as_raw_fd(),
                        std::ptr::null(),
                    )
                };
            }
        }
        self.forget(&self.tree.dir(root).id.clone());
        Ok(())
    }

    // ---- The events

    /// Reads everything that waits.
    fn read_waiting(&mut self) {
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
                Ok(count) if count > 0 => parse(&self.buffer[..count], &mut self.waiting),
                _ => break,
            }
        }
    }

    fn read_events(&mut self) {
        loop {
            // Everything that waits is needed together, as events get merged into earlier ones.
            self.read_waiting();
            let events = std::mem::take(&mut self.waiting);
            if events.is_empty() {
                // Nothing waits anymore for what was listed until now.
                self.listed = HashMap::new();
                return;
            }
            if events.iter().any(|event| event.is(libc::FAN_Q_OVERFLOW)) {
                self.begin_again();
            } else {
                let events = sort_merged(events);
                for index in 0..events.len() {
                    self.is_handling = index + 1 < events.len();
                    self.handle(&events, index);
                }
                self.check_renames(&events);
                self.enter_unwatched();
                if std::mem::take(&mut self.is_mixed_up) {
                    log::debug!("fanotify: the tree doesn't fit with the events");
                    self.begin_again();
                }
            }
            self.send();
        }
    }

    /// Events were lost.
    fn begin_again(&mut self) {
        let old = std::mem::take(&mut self.tree);
        self.unwatched.clear();
        self.listed.clear();
        // A new tree also gives back the memory for what isn't there anymore.
        for root in old.roots.into_values() {
            let path = root.requested.clone();
            if let Err(error) = self.watch(root) {
                self.report.push(Err(error.add_path(path)));
            }
        }
        self.report
            .push(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)));
    }

    /// Those that weren't where they should have been, after everything is known that happened so far.
    fn enter_unwatched(&mut self) {
        for id in self.unwatched.clone() {
            let Some(place) = self.tree.parent(&id) else {
                continue;
            };
            if self.tree.get(&id).unwrap().watched {
                continue;
            }
            self.enter_and_tell(&id, &place);
        }
    }

    fn enter_and_tell(&mut self, id: &Id, place: &Place) -> bool {
        let at = self.report.len();
        let entered = self.enter(id, Content::Created);
        if entered {
            let event = self.event(EventKind::Create(CreateKind::Folder), place);
            self.report.splice(at..at, event.map(Ok));
        }
        entered
    }

    /// Whether `item` is at a place now, if the directory of that place is where it should be.
    fn is_at(&self, place: &Place, item: &Id) -> Option<bool> {
        let fd = open_directory(&self.tree.path(&place.0, OsStr::new(""), false)?).ok()?;
        let filesystem = filesystem(&fd).ok()?;
        if Id::of(&fd, c"", filesystem).ok()? != place.0 {
            return None;
        }
        let name = CString::new(place.1.as_bytes()).ok()?;
        Some(Id::of(&fd, &name, filesystem).is_ok_and(|found| found == *item))
    }

    /// The same rename twice is one event, if both are waiting. So a file can be where another event had it,
    /// or be gone.
    fn check_renames(&mut self, events: &[Raw]) {
        let mut renames: HashMap<&Id, Vec<&Raw>> = HashMap::new();
        for event in events.iter().filter(|event| event.is(libc::FAN_RENAME)) {
            if let Some(item) = &event.item {
                renames.entry(item).or_default().push(event);
            }
        }
        for (item, events) in renames.into_iter().filter(|(_, events)| events.len() > 1) {
            let Some(last) = events.last().and_then(|event| event.at.clone()) else {
                continue;
            };
            if self.is_at(&last, item) != Some(false) {
                continue;
            }
            let mut places = events.iter().flat_map(|event| [&event.from, &event.at]);
            let place = places
                .find(|place| {
                    let place = place.as_ref();
                    place.is_some_and(|place| self.is_at(place, item) == Some(true))
                })
                .cloned()
                .flatten();
            let path = self.tree.path(&last.0, &last.1, false);
            if place.is_none() && path.is_some_and(|path| path.symlink_metadata().is_ok()) {
                // Something else is there now, and reported.
                continue;
            }
            self.rename(
                item,
                Some(&last),
                place.as_ref(),
                events[0].is(libc::FAN_ONDIR),
            );
        }
    }

    /// Whether the event is from before the directory was listed, and about something else that was at this
    /// place then. What was found came with a later event.
    fn is_outdated(&self, place: &Place, item: &Id, later: &[Raw]) -> bool {
        let listed = self.listed.get(&place.0).and_then(|dir| dir.get(&place.1));
        listed.is_some_and(|listed| {
            listed != item && later.iter().any(|event| event.arrives(place, listed))
        })
    }

    fn handle(&mut self, events: &[Raw], index: usize) {
        let event = &events[index];
        let later = &events[index + 1..];
        let Some(item) = &event.item else {
            if let Some(place) = event.at.as_ref()
                && event.is(libc::FAN_DELETE)
                && self.tree.contains(&place.0)
            {
                let folder = event.is(libc::FAN_ONDIR);
                let kind = if folder {
                    RemoveKind::Folder
                } else {
                    RemoveKind::File
                };
                self.tell(EventKind::Remove(kind), place);
                if folder && let Some(item) = self.tree.child(place).cloned() {
                    self.forget(&item);
                }
                return;
            }
            return self.handle_self(event);
        };
        let is_dir = event.is(libc::FAN_ONDIR);
        if self.is_whole && self.tree.get(item).is_some_and(|dir| dir.is_root) {
            // With a mark for each directory, there are other events for this.
            let root = self.tree.root(item).unwrap();
            if event.is(libc::FAN_RENAME) {
                let kind = ModifyKind::Name(RenameMode::From);
                self.report.push(Ok(root.event(EventKind::Modify(kind))));
            } else if event.is(libc::FAN_DELETE) {
                let kind = EventKind::Remove(RemoveKind::Folder);
                self.report.push(Ok(root.event(kind)));
                return self.forget(item);
            }
        }
        let known = |this: &Self, place: &Option<Place>| {
            let place = place.as_ref()?;
            (this.tree.contains(&place.0) && !this.is_outdated(place, item, later))
                .then(|| place.clone())
        };
        if event.is(libc::FAN_RENAME) {
            let (from, to) = (known(self, &event.from), known(self, &event.at));
            return self.rename(item, from.as_ref(), to.as_ref(), is_dir);
        }
        let Some(mut place) = known(self, &event.at) else {
            return;
        };
        if place.1.is_empty() || place.1 == "." {
            match self.tree.parent(&place.0) {
                Some(above) if self.is_whole => place = above,
                _ => return self.handle_self(event),
            }
        }
        if event.is(libc::FAN_CREATE) {
            self.arrive(item, &place, is_dir);
        }
        if event.is(libc::FAN_MODIFY) {
            self.tell(EventKind::Modify(ModifyKind::Data(DataChange::Any)), &place);
        }
        if event.is(libc::FAN_ATTRIB) {
            let kind = ModifyKind::Metadata(MetadataKind::Any);
            self.tell(EventKind::Modify(kind), &place);
        }
        if event.is(libc::FAN_CLOSE_WRITE) {
            let kind = AccessKind::Close(AccessMode::Write);
            self.tell(EventKind::Access(kind), &place);
        }
        if event.is(libc::FAN_DELETE) {
            let kind = if is_dir {
                RemoveKind::Folder
            } else {
                RemoveKind::File
            };
            self.tell(EventKind::Remove(kind), &place);
            self.leave(item, &place);
            if is_dir {
                self.forget(item);
            }
        }
    }

    fn handle_self(&mut self, event: &Raw) {
        let Some(id) = event.at.as_ref().map(|place| &place.0) else {
            return;
        };
        if self.tree.get(id).is_none_or(|dir| !dir.is_root) {
            return;
        }
        let place = (id.clone(), OsString::new());
        if event.is(libc::FAN_ATTRIB) {
            let kind = ModifyKind::Metadata(MetadataKind::Any);
            self.tell(EventKind::Modify(kind), &place);
        }
        if event.is(libc::FAN_MOVE_SELF) {
            let kind = ModifyKind::Name(RenameMode::From);
            self.tell(EventKind::Modify(kind), &place);
        }
        if event.is(libc::FAN_DELETE_SELF) {
            self.tell(EventKind::Remove(RemoveKind::Folder), &place);
            self.forget(id);
        }
    }

    fn is_listed(&self, item: &Id, place: &Place) -> bool {
        let dir = self.listed.get(&place.0);
        dir.is_some_and(|dir| dir.get(&place.1) == Some(item))
    }

    /// Something is at `place` now that wasn't known.
    fn arrive(&mut self, item: &Id, place: &Place, is_dir: bool) {
        let is_followed = is_dir && self.is_recursive(&place.0);
        if self.is_listed(item, place) && !is_followed || is_followed && self.tree.contains(item) {
            // It was found by listing, perhaps where it went later. A directory is only created once.
            return;
        }
        if !is_followed {
            let kind = if is_dir {
                CreateKind::Folder
            } else {
                CreateKind::File
            };
            return self.tell(EventKind::Create(kind), place);
        }
        self.insert(item, place);
        // If it isn't there, a later event says where it went, and then it's reported.
        self.enter_and_tell(item, place);
    }

    fn leave(&mut self, item: &Id, place: &Place) {
        if self.is_listed(item, place) {
            self.listed.get_mut(&place.0).unwrap().remove(&place.1);
        }
    }

    fn rename(&mut self, item: &Id, from: Option<&Place>, to: Option<&Place>, is_dir: bool) {
        // A directory that was found by listing is further than this event, unless it's about leaving there.
        let found = self.tree.parent(item);
        let found = found.as_ref();
        let is_ahead =
            found.is_some_and(|found| self.is_listed(item, found) && from != Some(found));
        let to = to.filter(|to| !is_ahead || found == Some(*to));
        if let Some(from) = from {
            self.leave(item, from);
        }
        self.tracker = self.tracker.wrapping_add(1);
        let tracker = self.tracker;
        let name = |mode| EventKind::Modify(ModifyKind::Name(mode));
        // Before the tree changes.
        let from_event = from.and_then(|from| self.event(name(RenameMode::From), from));
        let from_path = from_event.as_ref().map(|event| event.paths[0].clone());
        let is_listed = to.is_some_and(|to| self.is_listed(item, to));
        if let Some(to) = to.filter(|_| !is_listed)
            && let Some(listed) = self.listed.get_mut(&to.0)
        {
            // What was there is replaced.
            listed.remove(&to.1);
        }

        // Whether another directory was there, which the program knows.
        let replaced = to
            .filter(|_| is_dir)
            .and_then(|to| self.tree.child(to))
            .filter(|old| *old != item)
            .cloned();
        let is_replacing = replaced.is_some();
        if let Some(replaced) = &replaced {
            self.forget(replaced);
        }
        let dir = self.tree.get(item);
        let is_known = dir.is_some_and(|dir| dir.watched || dir.refused);
        let mut is_new = false;
        let mut content = vec![];
        if is_dir {
            match to.filter(|to| self.is_recursive(&to.0)) {
                Some(to) => {
                    let was_in_tree = self.tree.contains(item);
                    self.insert(item, to);
                    let start = self.report.len();
                    if is_known {
                        // Perhaps it's possible now.
                        if std::mem::take(&mut self.tree.get_mut(item).unwrap().refused) {
                            self.unwatched.insert(item.clone());
                            self.enter(item, Content::Silent);
                        }
                        self.enter_below(item);
                    } else if was_in_tree || from.is_some() {
                        // It was made and renamed before it could be watched, so nobody knows it.
                        is_new = self.enter(item, Content::Created);
                    } else if !self.enter(item, Content::Silent) {
                        return self.report.extend(from_event.map(Ok));
                    }
                    content = self.report.split_off(start);
                }
                // Without a new place, it went where nothing is watched. But if that was a new directory
                // which was listed since, it has been found there.
                None if self.tree.contains(item) && found == from => {
                    self.forget(item);
                }
                None => {}
            }
        }

        self.report
            .extend(from_event.map(|event| Ok(event.set_tracker(tracker))));
        if let Some(to) = to
            && !is_listed
        {
            if is_new && !is_replacing {
                self.tell(EventKind::Create(CreateKind::Folder), to);
            } else if let Some(event) = self.event(name(RenameMode::To), to) {
                let to_path = event.paths[0].clone();
                self.report.push(Ok(event.set_tracker(tracker)));
                if let Some(from_path) = from_path {
                    let event = Event::new(name(RenameMode::Both))
                        .add_path(from_path)
                        .add_path(to_path)
                        .set_tracker(tracker);
                    self.report.push(Ok(event));
                }
            }
        }
        self.report.append(&mut content);
    }

    /// The directories in `id` that couldn't be reached so far.
    fn enter_below(&mut self, id: &Id) {
        for item in self.unwatched.clone() {
            if item != *id
                && self.tree.is_in(&item, id)
                && let Some(place) = self.tree.parent(&item)
            {
                self.enter_and_tell(&item, &place);
            }
        }
    }

    // ---- What is reported

    fn event(&self, kind: EventKind, place: &Place) -> Option<Event> {
        let path = self.tree.path(&place.0, &place.1, true)?;
        let event = Event::new(kind).add_path(path);
        Some(match self.tree.root(&place.0)?.user_data {
            Some(data) => event.set_user_data(data),
            None => event,
        })
    }

    fn tell(&mut self, kind: EventKind, place: &Place) {
        self.report.extend(self.event(kind, place).map(Ok));
    }

    fn send(&mut self) {
        for event in std::mem::take(&mut self.report) {
            if event
                .as_ref()
                .is_ok_and(|event| !self.kinds.matches(&event.kind))
            {
                continue;
            }
            self.handler.handle_event(event);
        }
    }
}

fn is_gone(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP | libc::ESTALE)
    )
}

fn mark_error(error: io::Error) -> Error {
    if error.raw_os_error() == Some(libc::ENOSPC) {
        Error::new(ErrorKind::MaxFilesWatch)
    } else {
        Error::io_watch(error)
    }
}

fn open_directory(path: &Path) -> io::Result<OwnedFd> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: The path ends with NUL, and the descriptor is new.
    unsafe {
        let fd = libc::open(path.as_ptr(), flags);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// The name of each entry, and whether it's a directory.
fn list(fd: &OwnedFd) -> Vec<(CString, bool)> {
    let mut found = vec![];
    // SAFETY: The stream has a descriptor of its own, and an entry is only used until the next one.
    unsafe {
        let stream = libc::fdopendir(libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0));
        if stream.is_null() {
            return found;
        }
        loop {
            let entry = libc::readdir(stream);
            if entry.is_null() {
                break;
            }
            let name = CStr::from_ptr((*entry).d_name.as_ptr());
            if name == c"." || name == c".." {
                continue;
            }
            let is_dir = match (*entry).d_type {
                libc::DT_UNKNOWN => {
                    let mut stat: libc::stat = std::mem::zeroed();
                    let flags = libc::AT_SYMLINK_NOFOLLOW;
                    libc::fstatat(fd.as_raw_fd(), name.as_ptr(), &mut stat, flags) == 0
                        && stat.st_mode & libc::S_IFMT == libc::S_IFDIR
                }
                kind => kind == libc::DT_DIR,
            };
            found.push((name.to_owned(), is_dir));
        }
        libc::closedir(stream);
    }
    found
}

/// Prototype of a [`Watcher`] that uses fanotify.
#[derive(Debug)]
pub struct FanotifyWatcher {
    messages: mpsc::Sender<Message>,
    waker: Arc<mio::Waker>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Watches the whole filesystem that a directory is in, which needs root.
pub fn open_filesystem(path: &Path) -> Result<OwnedFd> {
    let (fan, ..) = open_fan()?;
    let fd = open_directory(path).map_err(Error::io_watch)?;
    whole::mark(&fan, libc::FAN_MARK_ADD, &fd).map_err(Error::io_watch)?;
    Ok(fan)
}

fn open_fan() -> Result<(OwnedFd, mio::Poll, Arc<mio::Waker>)> {
    // SAFETY: The descriptor is new.
    let fan = unsafe {
        let fd = libc::fanotify_init(
            libc::FAN_CLASS_NOTIF
                | libc::FAN_CLOEXEC
                | libc::FAN_NONBLOCK
                | libc::FAN_REPORT_DFID_NAME
                | libc::FAN_REPORT_FID
                | libc::FAN_REPORT_TARGET_FID,
            libc::O_RDONLY as u32,
        );
        if fd < 0 {
            return Err(Error::io(io::Error::last_os_error()));
        }
        OwnedFd::from_raw_fd(fd)
    };
    prepare(fan)
}

fn prepare(fan: OwnedFd) -> Result<(OwnedFd, mio::Poll, Arc<mio::Waker>)> {
    let poll = mio::Poll::new().map_err(Error::io)?;
    let waker = Arc::new(mio::Waker::new(poll.registry(), MESSAGES).map_err(Error::io)?);
    poll.registry()
        .register(
            &mut mio::unix::SourceFd(&fan.as_raw_fd()),
            EVENTS,
            mio::Interest::READABLE,
        )
        .map_err(Error::io)?;
    Ok((fan, poll, waker))
}

impl FanotifyWatcher {
    fn start(
        messages: mpsc::Sender<Message>,
        waker: Arc<mio::Waker>,
        run: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        let thread = std::thread::Builder::new()
            .name("notify-rs fanotify loop".to_owned())
            .spawn(run)
            .map_err(Error::io)?;
        Ok(Self {
            messages,
            waker,
            thread: Some(thread),
        })
    }

    /// Uses what [`open_filesystem`] opened, perhaps in another process. This doesn't need privileges.
    pub fn from_descriptor<F: EventHandler>(
        fan: OwnedFd,
        event_handler: F,
        config: Config,
    ) -> Result<Self> {
        Self::with(prepare(fan)?, true, Box::new(event_handler), config)
    }

    fn with(
        (fan, poll, waker): (OwnedFd, mio::Poll, Arc<mio::Waker>),
        is_whole: bool,
        handler: Box<dyn EventHandler>,
        config: Config,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let event_loop = EventLoop {
            fan,
            is_whole,
            is_handling: false,
            poll,
            messages: rx,
            handler,
            kinds: config.event_kinds(),
            tree: Tree::default(),
            unwatched: HashSet::new(),
            listed: HashMap::new(),
            waiting: vec![],
            buffer: vec![0; 1 << 16].into(),
            report: vec![],
            tracker: 0,
            is_mixed_up: false,
        };
        Self::start(tx, waker, move || event_loop.run())
    }

    fn ask<T>(&self, message: impl FnOnce(mpsc::SyncSender<T>) -> Message) -> Result<T> {
        let (tx, rx) = mpsc::sync_channel(1);
        let stopped = || Error::generic("the watcher has stopped");
        self.messages.send(message(tx)).map_err(|_| stopped())?;
        self.waker.wake().map_err(Error::io)?;
        rx.recv().map_err(|_| stopped())
    }
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Message")
    }
}

impl Watcher for FanotifyWatcher {
    fn new<F: EventHandler>(event_handler: F, config: Config) -> Result<Self> {
        Self::with(open_fan()?, false, Box::new(event_handler), config)
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        self.watch_with(path, notify::WatchPathConfig::new(recursive_mode))
    }

    fn watch_with(&mut self, path: &Path, config: notify::WatchPathConfig) -> Result<()> {
        let root = Root {
            path: std::path::absolute(path)?,
            requested: path.to_owned(),
            recursive: config.recursive_mode() == RecursiveMode::Recursive,
            user_data: config.user_data(),
        };
        self.ask(|tx| Message::Watch(root, tx))?
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        let path = std::path::absolute(path)?;
        self.ask(|tx| Message::Unwatch(path, tx))?
    }

    fn watched_paths(&self) -> Result<Vec<WatchedPath>> {
        self.ask(Message::Paths)
    }

    fn kind() -> WatcherKind {
        KIND
    }
}

impl Drop for FanotifyWatcher {
    fn drop(&mut self) {
        let _ = self.messages.send(Message::Stop);
        let _ = self.waker.wake();
        // So that nothing is reported after this. The handler can also be what drops it.
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}
