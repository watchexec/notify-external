//! Leaves out what `.gitignore` and similar files say, for programs that use [Notify](notify).
//!
//! [`Rules`] answers whether a path is ignored. The files with the rules aren't searched for first: each
//! directory's file is read when something in that directory is asked about, and kept.
//!
//! There are two places to use it, and both can be used together:
//!
//! - [`Rules::wrap`] goes around the event handler, and works with every backend. It drops the events of
//!   ignored files, and notices when the rules change.
//! - [`Rules::accepts_directory`] keeps a backend from watching ignored directories in the first place. This
//!   needs a Notify with `Config::with_directory_filter`.
//!
//! When a file with rules changes, there's a rescan event for its directory: some things there aren't ignored
//! any more, or are now. A program that uses the directory filter should also watch its paths again then,
//! which adds the directories that were left out before.

use ignore::{
    Match,
    gitignore::{Gitignore, GitignoreBuilder},
};
use notify::{Event, EventHandler, EventKind, Result, event::Flag};
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
    sync::{Arc, RwLock},
};

/// Which files say what to ignore, and what they say. Clones share everything.
#[derive(Clone)]
pub struct Rules(Arc<Shared>);

struct Shared {
    root: PathBuf,
    /// Later ones win.
    files: Vec<String>,
    directories: Vec<String>,
    /// For everything below the root, if nothing in there says otherwise.
    global: Gitignore,
    read: RwLock<HashMap<PathBuf, Option<Arc<Gitignore>>>>,
}

/// Settings for [`Rules`].
pub struct Builder {
    root: PathBuf,
    files: Vec<String>,
    directories: Vec<String>,
    global: GitignoreBuilder,
}

impl Builder {
    /// `root` is the directory of the project, and has to be absolute. Nothing above it is read.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            files: [".gitignore", ".ignore"].map(String::from).into(),
            directories: [".git", ".hg", ".svn", ".jj"].map(String::from).into(),
            global: GitignoreBuilder::new(&root),
            root,
        }
    }

    /// The names of the files with rules, instead of `.gitignore` and `.ignore`. Later ones win over earlier
    /// ones in the same directory.
    #[must_use]
    pub fn files(mut self, names: &[&str]) -> Self {
        self.files = names.iter().map(ToString::to_string).collect();
        self
    }

    /// The names of directories that are always ignored, instead of those of version control systems.
    #[must_use]
    pub fn directories(mut self, names: &[&str]) -> Self {
        self.directories = names.iter().map(ToString::to_string).collect();
        self
    }

    /// Adds a file that's for the whole project but isn't in it, such as `~/.config/git/ignore`, or
    /// `.git/info/exclude`.
    pub fn global_file(mut self, path: &Path) -> std::result::Result<Self, ignore::Error> {
        self.global.add(path).map_or(Ok(self), Err)
    }

    /// Adds one rule for the whole project, as it would be written in a file.
    pub fn global_rule(mut self, rule: &str) -> std::result::Result<Self, ignore::Error> {
        self.global.add_line(None, rule)?;
        Ok(self)
    }

    pub fn build(self) -> std::result::Result<Rules, ignore::Error> {
        Ok(Rules(Arc::new(Shared {
            root: self.root,
            files: self.files,
            directories: self.directories,
            global: self.global.build()?,
            read: RwLock::default(),
        })))
    }
}

impl Rules {
    /// The rules of a project, with the usual settings. See [`Builder`].
    ///
    /// # Panics
    ///
    /// Never, as there are no rules yet that could be wrong.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Builder::new(root).build().expect("no rules")
    }

    /// Whether to go into a directory, for `notify::DirectoryFilter`.
    #[must_use]
    pub fn accepts_directory(&self, path: &Path) -> bool {
        !self.is_ignored(path, true)
    }

    /// Whether a path is ignored, by itself or because it's in an ignored directory. What isn't below the root
    /// never is.
    #[must_use]
    pub fn is_ignored(&self, path: &Path, is_directory: bool) -> bool {
        let Ok(below) = path.strip_prefix(&self.0.root) else {
            return false;
        };
        let mut at = self.0.root.clone();
        // The rules that apply so far, from the root down.
        let mut rules = vec![];
        let mut parts = below.components().peekable();
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return false;
            };
            rules.extend(self.rules_in(&at));
            at.push(name);
            let is_directory = is_directory || parts.peek().is_some();
            if is_directory
                && self
                    .0
                    .directories
                    .iter()
                    .any(|known| name == known.as_str())
            {
                return true;
            }
            // The nearest rule wins. Nothing in an ignored directory can be included again.
            let nearest =
                rules
                    .iter()
                    .rev()
                    .find_map(|rules| match rules.matched(&at, is_directory) {
                        Match::None => None,
                        Match::Ignore(_) => Some(true),
                        Match::Whitelist(_) => Some(false),
                    });
            let is_ignored =
                nearest.unwrap_or_else(|| self.0.global.matched(&at, is_directory).is_ignore());
            if is_ignored {
                return true;
            }
        }
        false
    }

    /// What the files in a directory say, which are read only once.
    fn rules_in(&self, directory: &Path) -> Option<Arc<Gitignore>> {
        if let Some(rules) = self.0.read.read().unwrap().get(directory) {
            return rules.clone();
        }
        let mut builder = GitignoreBuilder::new(directory);
        for name in &self.0.files {
            // What can't be read or understood is left out, as Git does.
            let _ = builder.add(directory.join(name));
        }
        let rules = builder.build().ok().filter(|rules| !rules.is_empty());
        let rules = rules.map(Arc::new);
        let mut read = self.0.read.write().unwrap();
        read.insert(directory.to_owned(), rules.clone());
        rules
    }

    /// Reads the rules in a directory, and everything below it, again when they're needed.
    pub fn forget(&self, directory: &Path) {
        let mut read = self.0.read.write().unwrap();
        read.retain(|known, _| !known.starts_with(directory));
    }

    /// An event handler that only passes on what isn't ignored.
    pub fn wrap<H: EventHandler>(&self, handler: H) -> Filtered<H> {
        Filtered {
            rules: self.clone(),
            handler,
        }
    }
}

/// See [`Rules::wrap`].
pub struct Filtered<H> {
    rules: Rules,
    handler: H,
}

impl<H: EventHandler> EventHandler for Filtered<H> {
    fn handle_event(&mut self, event: Result<Event>) {
        let Ok(mut event) = event else {
            return self.handler.handle_event(event);
        };
        if event.need_rescan() {
            // Rules may have changed as well.
            if event.paths.is_empty() {
                self.rules.forget(&self.rules.0.root);
            }
            event.paths.iter().for_each(|path| self.rules.forget(path));
            return self.handler.handle_event(Ok(event));
        }
        let mut changed = vec![];
        if !matches!(event.kind, EventKind::Access(_)) {
            for path in &event.paths {
                let is_rules =
                    |name: &String| path.file_name().is_some_and(|known| known == name.as_str());
                if self.rules.0.files.iter().any(is_rules) {
                    changed.extend(path.parent().map(Path::to_owned));
                } else if self.rules.0.read.read().unwrap().contains_key(path) {
                    // A directory with this name may be another one now.
                    self.rules.forget(path);
                }
            }
        }
        for directory in &changed {
            self.rules.forget(directory);
        }
        let count = event.paths.len();
        if count > 0 {
            let is_directory = is_directory(&event);
            let mut kept = vec![];
            for path in &event.paths {
                // Without knowing better, it's what is there now.
                let is_directory = is_directory.unwrap_or_else(|| path.is_dir());
                kept.push(!self.rules.is_ignored(path, is_directory));
            }
            if !kept.contains(&true) {
                event.paths.clear();
            }
            // A rename between something ignored and something that isn't has both paths, and also comes in
            // two halves. Only one of them is left then.
            if count > 1 && kept.contains(&false) {
                event.paths.clear();
            }
        }
        if count == 0 || !event.paths.is_empty() {
            self.handler.handle_event(Ok(event));
        }
        for directory in changed {
            let is_visible =
                directory == self.rules.0.root || !self.rules.is_ignored(&directory, true);
            if is_visible {
                let event = Event::new(EventKind::Other)
                    .set_flag(Flag::Rescan)
                    .set_info("the rules for what is ignored have changed")
                    .add_path(directory);
                self.handler.handle_event(Ok(event));
            }
        }
    }
}

fn is_directory(event: &Event) -> Option<bool> {
    use notify::event::{CreateKind, RemoveKind};
    match event.kind {
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder) => Some(true),
        EventKind::Create(CreateKind::File) | EventKind::Remove(RemoveKind::File) => Some(false),
        _ => None,
    }
}
