//! The org a log line is about. A server's pod serves many orgs (its cell's), so each line written while
//! a request or a background round works for one org starts `org=<org> ` (the crates' `eprintln!`), and a
//! pod's lines filter by org. Only a valid org name ([`crate::check_name`]) is ever written.

use std::cell::RefCell;
use std::future::Future;
use std::time::Instant;

use tokio::task::futures::TaskLocalFuture;

use crate::forgets::Begun;

/// The org, and when the work it is done for began ([`Begun`]).
type For = RefCell<(Option<String>, Option<Begun>)>;

tokio::task_local! {
    static ORG: For;
}

/// `fut`, its lines naming `org` (until [`set`] names another). `org` is read now, not held. A round of the engine's
/// begins here ([`Begun::Round`]), unless a request does this work.
pub fn with<F: Future>(org: Option<&str>, fut: F) -> TaskLocalFuture<For, F> {
    ORG.scope(RefCell::new((valid(org), Some(round()))), fut)
}

/// [`with`], for a task that goes on with what this one is doing: it began when this one's work did.
pub fn on<F: Future>(org: Option<&str>, fut: F) -> TaskLocalFuture<For, F> {
    ORG.scope(RefCell::new((valid(org), begun())), fut)
}

fn round() -> Begun {
    match begun() {
        Some(request @ Begun::At(_)) => request,
        _ => Begun::Round(Instant::now()),
    }
}

/// When this task's work began. None: nothing says.
pub fn begun() -> Option<Begun> {
    ORG.try_with(|o| o.borrow().1).ok().flatten()
}

/// From here on this task's work is a request's, let in by the directory as of its change `at`.
pub fn asked(at: i64) {
    let _ = ORG.try_with(|o| o.borrow_mut().1 = Some(Begun::At(at)));
}

/// `fut`, whose writes began when `began` says.
pub async fn since<F: Future>(began: Option<Begun>, fut: F) -> F::Output {
    // Boxed, as [`spawn`] says why.
    ORG.scope(RefCell::new((current(), began)), Box::pin(fut))
        .await
}

/// [`set`], where this task turns to another scope's work, begun now whoever started the task.
pub fn turn(org: Option<&str>) {
    let _ = ORG.try_with(|o| *o.borrow_mut() = (valid(org), Some(Begun::Round(Instant::now()))));
    crate::genai_trace::next_round();
}

/// From here on in this task (one run by [`with`]), lines name `org`: a request's, once its scope is known.
pub fn set(org: Option<&str>) {
    let _ = ORG.try_with(|o| o.borrow_mut().0 = valid(org));
    // A loop turning to another scope's work: its model calls' round ends ([`crate::genai_trace::next_round`]).
    crate::genai_trace::next_round();
}

/// `tokio::spawn`, the new task working for the org this one works for: its model calls count against that org and
/// are held to its limits (`crate::limits`), as the task's that spawned it are. A task spawned plainly works for none.
pub fn spawn<F>(fut: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    // Boxed once, before it is wrapped: each wrapper here keeps what it wraps and also moves it into a task-local
    // scope, so unboxed, each doubles the task, and its first poll lays copies of every layer on a worker's stack. A
    // server's background work (`loads::by` inside these) needed 16 times its own size in stack, and a large one
    // overflowed a worker's 8 MiB: the process aborts. Boxed, every layer holds a pointer.
    tokio::spawn(on(
        current().as_deref(),
        crate::running::carry(crate::genai_trace::carry(Box::pin(fut))),
    ))
}

/// The org this task's lines name now.
pub fn current() -> Option<String> {
    ORG.try_with(|o| o.borrow().0.clone()).ok().flatten()
}

fn valid(org: Option<&str>) -> Option<String> {
    org.filter(|o| crate::check_name("org", o).is_ok())
        .map(str::to_string)
}
