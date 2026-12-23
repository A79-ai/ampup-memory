//! What a crash says: where it happened, never the panic's message, which can quote what was being read.
//!
//! [`quiet`] is the process's panic hook. A task that panicked hands its message to whoever waits for it, in the text
//! of tokio's `JoinError`: [`stopped`] is the error to pass on instead.

use tokio::task::JoinError;

/// Prints a panic's thread and place, and the stack where `RUST_BACKTRACE` asks for one, in place of the standard hook,
/// which prints its message too. Set before anything that adds to the hook already set (error reporting's).
pub fn quiet() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        let at = info.location().map_or("?".into(), |l| l.to_string());
        let stack = std::backtrace::Backtrace::capture();
        match stack.status() {
            std::backtrace::BacktraceStatus::Captured => {
                eprintln!("thread '{name}' panicked at {at}\n{stack}")
            }
            _ => eprintln!("thread '{name}' panicked at {at}"),
        }
    }));
}

/// A task that ended with no result, in fixed words.
#[derive(Debug)]
pub enum Stopped {
    Panicked,
    Cancelled,
}

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Stopped::Panicked => "a task panicked",
            Stopped::Cancelled => "a task was cancelled",
        })
    }
}

impl std::error::Error for Stopped {}

/// `e` without the panic's message.
pub fn stopped(e: JoinError) -> Stopped {
    match e.is_panic() {
        true => Stopped::Panicked,
        false => Stopped::Cancelled,
    }
}
