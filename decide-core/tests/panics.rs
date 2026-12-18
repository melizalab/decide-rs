// The panic hook from #77: a panic is logged through `tracing` at error level, with
// its thread, location and message. Its own test binary, because the hook and the
// subscriber are global.

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

fn panic_in(name: &str, panic: impl FnOnce() + Send + 'static) {
    let joined = thread::Builder::new()
        .name(name.to_string())
        .spawn(panic)
        .unwrap()
        .join();
    assert!(joined.is_err(), "thread {name} did not panic");
}

#[test]
fn panics_are_logged_with_their_thread_location_and_message() {
    let log = Captured::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();
    decide_core::panics::log_panics();

    // a formatted message (a String payload)
    panic_in("sound playback", || {
        panic!("stream ended after {} frames", 42)
    });
    let text = log.text();
    assert!(text.contains("ERROR"), "not at error level: {}", text);
    assert!(
        text.contains(&format!("thread 'sound playback' panicked at {}:", file!())),
        "no thread or location: {}",
        text
    );
    assert!(text.contains("stream ended after 42 frames"), "{}", text);

    // a literal message (a &str payload)
    panic_in("rangefinder", || panic!("measurement failed"));
    let text = log.text();
    assert!(
        text.contains("thread 'rangefinder' panicked at") && text.contains("measurement failed"),
        "{}",
        text
    );
}
