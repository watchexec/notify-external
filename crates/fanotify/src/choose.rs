//! A Watcher for Linux that chooses what it uses.
//!
//! This is decided for each path, by trying: whether fanotify works depends on the kernel, the privileges,
//! the sandbox, and the filesystem, so its version doesn't say enough. inotify works everywhere.

use crate::{FanotifyWatcher, WholeFanotifyWatcher};
use notify::{
    Config, Error, ErrorKind, Event, EventHandler, INotifyWatcher, RecursiveMode, Result,
    WatchPathConfig, WatchedPath, Watcher, WatcherKind,
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

type Handler = Arc<Mutex<dyn EventHandler>>;

/// A [`Watcher`] that uses fanotify where it can, and otherwise inotify.
#[derive(Debug)]
pub struct LinuxWatcher {
    whole: Option<WholeFanotifyWatcher>,
    tree: Option<FanotifyWatcher>,
    inotify: Arc<Mutex<INotifyWatcher>>,
    /// The absolute path, and what it was watched with.
    paths: Vec<(PathBuf, Choice)>,
}

/// What [`LinuxWatcher`] uses for a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// fanotify for the whole filesystem, as root.
    WholeFanotify,
    /// fanotify for each directory.
    Fanotify,
    /// inotify.
    Inotify,
}

/// Gives events to the program. What fanotify can't watch inside a tree is left to inotify, like another
/// filesystem that is mounted there.
struct Forward {
    handler: Handler,
    inotify: Weak<Mutex<INotifyWatcher>>,
}

impl EventHandler for Forward {
    fn handle_event(&mut self, mut event: Result<Event>) {
        if let Err(error) = &event
            && is_unsupported(error)
            && let [path] = &error.paths[..]
            && let Some(inotify) = self.inotify.upgrade()
        {
            let result = inotify
                .lock()
                .unwrap()
                .watch(path, RecursiveMode::Recursive);
            match result {
                Ok(()) => return,
                Err(error) => event = Err(error),
            }
        }
        self.handler.lock().unwrap().handle_event(event);
    }
}

/// Whether inotify could still work.
fn is_unsupported(error: &Error) -> bool {
    match &error.kind {
        // They have limits of their own.
        ErrorKind::MaxFilesWatch => true,
        ErrorKind::Io(error) => matches!(
            error.raw_os_error(),
            Some(
                libc::EPERM
                    | libc::EINVAL
                    | libc::ENODEV
                    | libc::EXDEV
                    | libc::ENOSYS
                    | libc::EOPNOTSUPP
                    | libc::EOVERFLOW
                    // It can't open by handle, like overlayfs.
                    | libc::ESTALE
            )
        ),
        _ => false,
    }
}

impl LinuxWatcher {
    /// What each path is watched with.
    pub fn choices(&self) -> &[(PathBuf, Choice)] {
        &self.paths
    }

    fn try_watch(&mut self, path: &Path, config: WatchPathConfig, choice: Choice) -> Result<()> {
        let unavailable = || Error::io(std::io::Error::from_raw_os_error(libc::ENOSYS));
        match choice {
            Choice::WholeFanotify => {
                let watcher = self.whole.as_mut().ok_or_else(unavailable)?;
                watcher.watch_with(path, config)
            }
            Choice::Fanotify => {
                let watcher = self.tree.as_mut().ok_or_else(unavailable)?;
                watcher.watch_with(path, config)
            }
            Choice::Inotify => self.inotify.lock().unwrap().watch_with(path, config),
        }
    }
}

impl Watcher for LinuxWatcher {
    fn new<F: EventHandler>(event_handler: F, config: Config) -> Result<Self> {
        let handler: Handler = Arc::new(Mutex::new(event_handler));
        let to_program = handler.clone();
        let inotify = INotifyWatcher::new(
            move |event| to_program.lock().unwrap().handle_event(event),
            config.clone(),
        )?;
        let inotify = Arc::new(Mutex::new(inotify));
        let forward = || Forward {
            handler: handler.clone(),
            inotify: Arc::downgrade(&inotify),
        };
        Ok(Self {
            whole: WholeFanotifyWatcher::new(forward(), config.clone()).ok(),
            tree: FanotifyWatcher::new(forward(), config).ok(),
            inotify,
            paths: vec![],
        })
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> Result<()> {
        self.watch_with(path, WatchPathConfig::new(recursive_mode))
    }

    fn watch_with(&mut self, path: &Path, config: WatchPathConfig) -> Result<()> {
        let absolute = std::path::absolute(path)?;
        let is_directory = absolute
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir());
        let mut choices = [Choice::WholeFanotify, Choice::Fanotify, Choice::Inotify]
            .into_iter()
            .filter(|choice| is_directory || *choice == Choice::Inotify);
        loop {
            let choice = choices.next().unwrap();
            match self.try_watch(path, config.clone(), choice) {
                Err(error) if choice != Choice::Inotify && is_unsupported(&error) => {
                    log::debug!("{} can't use {choice:?}: {error}", path.display());
                }
                Err(error) => return Err(error),
                Ok(()) => {
                    self.paths.retain(|(known, _)| *known != absolute);
                    self.paths.push((absolute, choice));
                    return Ok(());
                }
            }
        }
    }

    fn unwatch(&mut self, path: &Path) -> Result<()> {
        let absolute = std::path::absolute(path)?;
        let index = self.paths.iter().position(|(known, _)| *known == absolute);
        let Some(index) = index else {
            return Err(Error::watch_not_found().add_path(path.to_owned()));
        };
        match self.paths.remove(index).1 {
            Choice::WholeFanotify => self.whole.as_mut().unwrap().unwatch(path),
            Choice::Fanotify => self.tree.as_mut().unwrap().unwatch(path),
            Choice::Inotify => self.inotify.lock().unwrap().unwatch(path),
        }
    }

    fn watched_paths(&self) -> Result<Vec<WatchedPath>> {
        let mut all = vec![];
        if let Some(watcher) = &self.whole {
            all.extend(watcher.watched_paths()?);
        }
        if let Some(watcher) = &self.tree {
            all.extend(watcher.watched_paths()?);
        }
        all.extend(self.inotify.lock().unwrap().watched_paths()?);
        Ok(all)
    }

    fn kind() -> WatcherKind {
        crate::tree::KIND
    }
}
