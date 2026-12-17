//! Logging panics through `tracing` (#77). A panic in a component's task is, in 1.x,
//! the only sign that the component has stopped working, so it should be in the
//! log's format, at error level, and say which thread it came from.

use std::panic;
use std::thread;

/// Installs a panic hook that logs each panic at error level through `tracing`, with
/// its thread, location and message, then calls the hook it replaces, so
/// `RUST_BACKTRACE` still works. Call it once the subscriber is set up.
pub fn log_panics() {
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("(no message)");
        let location = info
            .location()
            .map(|l| l.to_string())
            .unwrap_or_else(|| "an unknown location".to_string());
        let current = thread::current();
        let name = current.name().unwrap_or("unnamed");
        tracing::error!("thread '{name}' panicked at {location}: {message}");
        previous(info);
    }));
}
