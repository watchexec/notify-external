//! Watches for a program that has no root. See `notify_fanotify::helper`.

#[cfg(target_os = "linux")]
fn main() {
    if let Err(error) = notify_fanotify::helper::run() {
        eprintln!("notify-fanotify-helper: {error}");
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {}
