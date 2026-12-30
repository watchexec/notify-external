//! A [Notify](notify) backend that gets its events from a watcher in another process, or on another machine.
//!
//! [`Server`] has a real watcher, and [`RelayWatcher`] is a [`Watcher`] that stands in for it. There's a stream
//! between them, which can be anything: a socket pair to a helper with more rights, TCP to a file server, or
//! the input and output of `ssh`.
//!
//! Paths are sent as the names below a watched directory, so it can be somewhere else on the other side, and
//! one side can be Windows. If the connection is lost, the program gets an error, and [`RelayWatcher`]
//! connects again. Then there's a rescan event for each watched path, as events were missed.

mod client;
mod server;

pub use client::RelayWatcher;
pub use server::Server;

use notify::{ErrorKind, Event};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

/// Both directions of a connection.
pub struct Connection {
    pub input: Box<dyn Read + Send>,
    pub output: Box<dyn Write + Send>,
}

impl Connection {
    pub fn new(input: impl Read + Send + 'static, output: impl Write + Send + 'static) -> Self {
        let (input, output) = (Box::new(input), Box::new(output));
        Self { input, output }
    }
}

impl TryFrom<std::net::TcpStream> for Connection {
    type Error = io::Error;

    fn try_from(stream: std::net::TcpStream) -> io::Result<Self> {
        // Events are small, and shouldn't wait for more.
        stream.set_nodelay(true)?;
        Ok(Self::new(stream.try_clone()?, stream))
    }
}

#[cfg(unix)]
impl TryFrom<std::os::unix::net::UnixStream> for Connection {
    type Error = io::Error;

    fn try_from(stream: std::os::unix::net::UnixStream) -> io::Result<Self> {
        Ok(Self::new(stream.try_clone()?, stream))
    }
}

/// One line each, as JSON.
#[derive(Debug, Deserialize, Serialize)]
enum Request {
    Watch {
        watch: u64,
        path: Names,
        recursive: bool,
    },
    Unwatch {
        watch: u64,
    },
}

#[derive(Debug, Deserialize, Serialize)]
enum Message {
    /// To the requests, in order.
    Answer(Result<(), Failure>),
    /// The event has no paths, as those can be any bytes. They're next to it, below a watched path each.
    Event {
        event: Event,
        paths: Vec<(u64, Names)>,
    },
    Error {
        failure: Failure,
        paths: Vec<(u64, Names)>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
struct Failure {
    kind: Kind,
    text: String,
}

#[derive(Debug, Deserialize, Serialize)]
enum Kind {
    PathNotFound,
    WatchNotFound,
    MaxFilesWatch,
    Io,
    Other,
}

impl From<&notify::Error> for Failure {
    fn from(error: &notify::Error) -> Self {
        let kind = match &error.kind {
            ErrorKind::PathNotFound => Kind::PathNotFound,
            ErrorKind::WatchNotFound => Kind::WatchNotFound,
            ErrorKind::MaxFilesWatch => Kind::MaxFilesWatch,
            ErrorKind::Io(_) => Kind::Io,
            _ => Kind::Other,
        };
        let text = match &error.kind {
            ErrorKind::Io(error) => error.to_string(),
            ErrorKind::Generic(text) => text.clone(),
            kind => format!("{kind:?}"),
        };
        Self { kind, text }
    }
}

impl From<Failure> for notify::Error {
    fn from(failure: Failure) -> Self {
        // The number of a system error means something else on another system.
        Self::new(match failure.kind {
            Kind::PathNotFound => ErrorKind::PathNotFound,
            Kind::WatchNotFound => ErrorKind::WatchNotFound,
            Kind::MaxFilesWatch => ErrorKind::MaxFilesWatch,
            Kind::Io => ErrorKind::Io(io::Error::other(failure.text)),
            Kind::Other => ErrorKind::Generic(failure.text),
        })
    }
}

/// The parts of a path. A leading empty name is for an absolute path.
#[derive(Debug, Deserialize, Serialize)]
struct Names(Vec<String>);

impl Names {
    fn new(path: &Path) -> Self {
        let names = path.components().map(|part| match part {
            Component::RootDir => String::new(),
            part => encode(part.as_os_str()),
        });
        Self(names.collect())
    }

    /// Whatever the other side sends stays below the path that it's added to.
    fn is_below(&self) -> bool {
        self.0.iter().all(|name| {
            let name = decode(name);
            let mut parts = Path::new(&name).components();
            matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
        })
    }

    fn path(&self) -> PathBuf {
        let mut path = PathBuf::new();
        for name in &self.0 {
            if name.is_empty() {
                // With the other separator, this wouldn't work for all kinds of paths on Windows.
                path.push(std::path::MAIN_SEPARATOR_STR);
            } else {
                path.push(decode(name));
            }
        }
        path
    }
}

/// Text stays as it is, so that it's the same on all systems. Other bytes are written as `%ff`.
#[cfg(unix)]
fn encode(name: &std::ffi::OsStr) -> String {
    use std::{fmt::Write, os::unix::ffi::OsStrExt};
    let mut text = String::new();
    for chunk in name.as_bytes().utf8_chunks() {
        text.push_str(&chunk.valid().replace('%', "%25"));
        for byte in chunk.invalid() {
            write!(text, "%{byte:02x}").unwrap();
        }
    }
    text
}

#[cfg(not(unix))]
fn encode(name: &std::ffi::OsStr) -> String {
    name.to_string_lossy().replace('%', "%25")
}

fn decode(text: &str) -> OsString {
    let mut bytes = vec![];
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('%') {
        bytes.extend(before.as_bytes());
        let byte = after
            .get(..2)
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        bytes.push(byte.unwrap_or(b'%'));
        rest = if byte.is_some() { &after[2..] } else { after };
    }
    bytes.extend(rest.as_bytes());
    #[cfg(unix)]
    return std::os::unix::ffi::OsStringExt::from_vec(bytes);
    #[cfg(not(unix))]
    String::from_utf8_lossy(&bytes).into_owned().into()
}

fn send(output: &mut dyn Write, message: &impl Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    output.write_all(&line)?;
    output.flush()
}
