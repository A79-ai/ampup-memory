//! Where a slow request spent its time. A request runs inside [`timed`]; the code it passes through calls
//! [`mark`] at its steps (signed in, scope chosen, the session's row written), and the server's slow-request
//! line lists them as milliseconds since the request began. Outside a timed request a mark does nothing.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// A request's marks: when it began, and each step as (prefix, step, ms since). Shared, so a task the request spawns
/// for part of its work ([`carry`]) marks the same list.
type Marks = Arc<Mutex<(Instant, Vec<(&'static str, &'static str, u128)>)>>;

tokio::task_local! {
    /// The request's marks, and the prefix this task's marks take ("" in the request's own task).
    static MARKS: (Marks, &'static str);
    static STUDIO_READ: RefCell<Option<StudioRead>>;
}

/// What [`timed`] saw of a request: its marks as `step ms, step ms, …`, and the Studio read it was, if it named
/// itself one ([`studio_read`]).
pub struct Timed {
    pub marks: String,
    pub studio_read: Option<StudioRead>,
}

/// One of the Studio's reads: which op, of which org's memory.
pub struct StudioRead {
    pub op: &'static str,
    pub org: String,
}

/// Runs `f` with marks recorded, and returns its output with what was seen of it.
pub async fn timed<F: std::future::Future>(f: F) -> (F::Output, Timed) {
    let marks: Marks = Arc::new(Mutex::new((Instant::now(), vec![])));
    MARKS
        .scope((marks, ""), async move {
            STUDIO_READ
                .scope(RefCell::new(None), async move {
                    let out = f.await;
                    let marks = MARKS.with(|(m, _)| {
                        m.lock()
                            .unwrap()
                            .1
                            .iter()
                            .map(|(prefix, what, ms)| format!("{prefix}{what} {ms}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    });
                    let studio_read = STUDIO_READ.with(|r| r.borrow_mut().take());
                    (out, Timed { marks, studio_read })
                })
                .await
        })
        .await
}

/// Names the timed request (if any) as the Studio's read `op` of `org`'s memory, once it is signed in and its
/// scope chosen: the server times it apart (`memstore_studio_read_seconds`).
pub fn studio_read(op: &'static str, org: &str) {
    let _ = STUDIO_READ.try_with(|r| {
        *r.borrow_mut() = Some(StudioRead {
            op,
            org: org.to_string(),
        })
    });
}

/// Notes that the timed request (if any) reached `what`.
pub fn mark(what: &'static str) {
    crate::running::at(what);
    let _ = MARKS.try_with(|(m, prefix)| {
        let mut m = m.lock().unwrap();
        let ms = m.0.elapsed().as_millis();
        m.1.push((prefix, what, ms));
    });
}

/// The timed request this is called in, for marks another task makes on its behalf ([`mark_for`]): a group
/// commit's leader marks each commit it takes on on that commit's own caller's line.
#[derive(Clone)]
pub struct For(Marks);

impl std::fmt::Debug for For {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("phases::For")
    }
}

/// The timed request (if any) this is called in.
pub fn here() -> Option<For> {
    MARKS.try_with(|(m, _)| For(m.clone())).ok()
}

/// Notes that `request` (if any) reached `what`, from whatever task does its work.
pub fn mark_for(request: Option<&For>, what: &'static str) {
    if let Some(For(m)) = request {
        let mut m = m.lock().unwrap();
        let ms = m.0.elapsed().as_millis();
        m.1.push(("", what, ms));
    }
}

/// How long ago the timed request (if any) began: none outside one.
pub fn elapsed() -> Option<std::time::Duration> {
    MARKS.try_with(|(m, _)| m.lock().unwrap().0.elapsed()).ok()
}

/// `f`, to run on a task of its own for the timed request this is called in (if any): its marks go to the
/// request's line, each starting `prefix` (a hook's advice step, which the request waits for only so long, marks
/// as `step: `). A mark made after the line is written is dropped.
pub fn carry<F: std::future::Future>(
    prefix: &'static str,
    f: F,
) -> impl std::future::Future<Output = F::Output> {
    // Boxed, as [`crate::running::carry`]'s is.
    let f = Box::pin(f);
    let marks = MARKS.try_with(|(m, _)| m.clone()).ok();
    async move {
        match marks {
            Some(m) => MARKS.scope((m, prefix), f).await,
            None => f.await,
        }
    }
}
