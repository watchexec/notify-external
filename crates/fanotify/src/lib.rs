//! Backends for [Notify](notify) that use fanotify on Linux.
//!
//! - [`WholeFanotifyWatcher`] watches whole filesystems, as root. It's ready at once, and takes almost no memory,
//!   however many directories there are. But it hears of everything on the filesystem.
//! - [`helper`] has the same for a program without root: a small process does the part that needs it.
//! - [`FanotifyWatcher`] watches each directory, and needs no privileges.
//! - [`LinuxWatcher`] tries these for each path, and then Notify's own inotify.
#![cfg(target_os = "linux")]

mod choose;
pub mod helper;
mod tree;

pub use choose::{Choice, LinuxWatcher};
pub use tree::{FanotifyWatcher, WholeFanotifyWatcher, open_filesystem};
