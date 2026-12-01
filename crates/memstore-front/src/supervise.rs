//! The engine's keeper, run by the front on a thread of its own.
//!
//! launchd keeps the front alive (`front --install`), and the front keeps the engine serving: after a reboot, or
//! when the engine stops or dies, it starts the engine again as this binary's `serve --local --background` (in the
//! clean environment, with the keyed port the front forwards to), backing off when a start fails or the engine keeps
//! stopping.
//!
//! It only ever starts an engine on a stopped directory; it never stops or signals one. It stands aside:
//! - while anyone holds the start lock (`<dir>/autostart.lock`): a backup, restore, import or setup at work, or a
//!   coding agent's session starting the engine;
//! - while a process holds the directory's own lock without serving it (an engine starting, an engine command such
//!   as `load` at work, an engine serving it on another port);
//! - while the port is held by another program or another engine;
//! - where the engine's own launchd or systemd service serves the directory (launchd or systemd keeps that one);
//! - where the directory isn't set up for personal mode (no `personal.json`: moved aside, or not restored yet).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::engine::{self, State};
use crate::{files, front};

/// How often the engine is looked at.
const TICK: Duration = Duration::from_secs(5);
/// The wait after the first failed start (or an engine that stopped soon after it started), doubled each time
/// after, up to [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(10);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// An engine serving this long is well: the backoff starts over.
const STABLE: Duration = Duration::from_secs(120);

/// Starts the keeper for `dir` on a thread of its own. It runs as long as the front does.
pub fn spawn(dir: PathBuf) {
    let spawned = std::thread::Builder::new()
        .name("engine-keeper".into())
        .spawn(move || {
            let mut k = Keeper::default();
            loop {
                k.tick(&dir);
                std::thread::sleep(TICK);
            }
        });
    if let Err(e) = spawned {
        log(&format!(
            "couldn't start keeping the engine running ({e}): start it yourself after a reboot"
        ));
    }
}

#[derive(Default)]
struct Keeper {
    /// The last thing said about standing aside or waiting, so it is said once, not every tick.
    said: Option<String>,
    /// The engine last seen serving, since when, and whether this keeper started it.
    serving: Option<(u32, Instant, bool)>,
    /// Failed starts (and quick stops) in a row.
    failures: u32,
    /// No start before this.
    not_before: Option<Instant>,
}

impl Keeper {
    fn say(&mut self, what: String) {
        if self.said.as_deref() != Some(what.as_str()) {
            log(&what);
            self.said = Some(what);
        }
    }

    fn backoff(&mut self) -> Duration {
        self.failures += 1;
        let wait = FIRST_BACKOFF
            .saturating_mul(1u32 << (self.failures - 1).min(10))
            .min(MAX_BACKOFF);
        self.not_before = Some(Instant::now() + wait);
        wait
    }

    fn tick(&mut self, dir: &Path) {
        let Some(personal) = files::read_personal(dir) else {
            self.serving = None;
            return self.say(format!(
                "{} isn't set up for personal mode (no {}): not starting the engine",
                dir.display(),
                files::PERSONAL_FILE
            ));
        };
        if let Some(f) = engine::service_for(dir) {
            self.serving = None;
            return self.say(format!(
                "the engine's own background service ({}) serves {}: launchd or systemd keeps it running, so this \
                 doesn't",
                f.display(),
                dir.display()
            ));
        }
        let port = files::personal_port(&personal).unwrap_or(files::DEFAULT_PORT);
        let keyed = front::keyed_port(dir, port);
        match engine::state(dir, port) {
            State::Serving { pid, .. } => {
                match self.serving {
                    Some((p, since, _)) if p == pid => {
                        if since.elapsed() > STABLE {
                            self.failures = 0;
                        }
                    }
                    _ => {
                        self.serving = Some((pid, Instant::now(), false));
                        self.say(if engine::listener(keyed) == Some(pid) {
                            format!(
                                "the engine is serving on port {port} (pid {pid}), keyed port {keyed}"
                            )
                        } else {
                            format!(
                                "the engine is serving on port {port} (pid {pid}) but not on the keyed port {keyed} \
                                 the front forwards to (it was started some other way): stop it, and this keeper \
                                 starts it again with it"
                            )
                        });
                    }
                }
                return;
            }
            State::Stopped => {}
            st @ State::HeldNotServing { .. } => {
                self.serving = None;
                return self.say(format!("waiting: {}", engine::describe(&st, port)));
            }
            st => {
                self.serving = None;
                return self.say(format!(
                    "not starting the engine: {}; free the port, or move the engine to another (personal.json \
                     `port`)",
                    engine::describe(&st, port)
                ));
            }
        }
        if self.not_before.is_some_and(|t| Instant::now() < t) {
            return;
        }
        // No one else starts, stops or restores it meanwhile; anyone at it already has it.
        let _lock = match engine::try_take(&dir.join(files::START_LOCK)) {
            Ok(Some(l)) => l,
            Ok(None) => {
                return self.say(
                    "waiting: a backup, restore, import, setup or a session's start holds the start lock".into(),
                );
            }
            Err(e) => return self.say(format!("waiting: the start lock: {e:#}")),
        };
        if engine::state(dir, port) != State::Stopped {
            return;
        }
        // Stopped, and no one is at it. An engine this keeper started that stopped soon after counts as a failed
        // start.
        if let Some((pid, since, ours)) = self.serving.take() {
            if ours && since.elapsed() < STABLE {
                let wait = self.backoff();
                return log(&format!(
                    "the engine (pid {pid}) stopped {}s after it started: starting it again in {}s",
                    since.elapsed().as_secs(),
                    wait.as_secs()
                ));
            }
            self.failures = 0;
            log(&format!(
                "the engine (pid {pid}) stopped: starting it again"
            ));
        }
        self.said = None;
        log(&format!(
            "starting the engine on {}: port {port}, keyed port {keyed}",
            dir.display()
        ));
        let started = engine::start(dir, port, keyed);
        match started {
            Ok(pid) => {
                self.serving = Some((pid, Instant::now(), true));
                self.not_before = None;
                log(&format!(
                    "the engine is serving on port {port} (pid {pid}), keyed port {keyed}"
                ));
            }
            Err(e) => {
                let wait = self.backoff();
                log(&format!(
                    "couldn't start the engine ({e:#}): trying again in {}s",
                    wait.as_secs()
                ));
            }
        }
    }
}

fn log(what: &str) {
    eprintln!("{} engine: {what}", files::now_rfc3339());
}
