//! When a stored episode body was last put, and its delete only while it is still the one looked at: what a purge
//! needs to leave alone a body another write put since. A storage's own time and condition, which the tables' file IO
//! has neither of. Google Cloud Storage and Azure refuse the delete themselves when the body was put again. S3 can't
//! tell the same body put again (its tag is one of the content), and a local directory has no such delete, so there the
//! body is looked at once more just before: one put between that look and the delete goes with it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use futures::{StreamExt, TryStreamExt};

/// A body put less than this long ago may be another write's, whose row isn't there yet. Twice what a commit counts as
/// just written (`BODIES_FRESH`), so clocks half of that apart still agree.
pub(crate) const YOUNG: Duration = Duration::from_secs(60 * 60);

/// How many bodies are looked at at once.
const AT_ONCE: usize = 32;

/// What the names of the objects put to read the storage's clock start with. An episode's id is a hash.
#[cfg(feature = "cloud")]
const CLOCK: &str = "clock-";

/// A body as a look found it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Body {
    put: SystemTime,
    /// The storage's name for this very put, or the content's tag (S3).
    version: Option<String>,
}

impl Body {
    pub(crate) fn young(&self, now: SystemTime) -> bool {
        // One put after `now` was taken is younger still.
        now.duration_since(self.put).map_or(true, |age| age < YOUNG)
    }
}

/// Where the bodies beside an episodes table are.
pub(crate) enum StoredBodies {
    Local(PathBuf),
    #[cfg(feature = "cloud")]
    Cloud {
        op: opendal_conditional::Operator,
        service: &'static str,
    },
}

impl StoredBodies {
    /// Those beside `episodes`, reached as its own files are.
    pub(crate) async fn of(episodes: &iceberg::table::Table) -> Result<Self> {
        let props = crate::platform::fresh_props(episodes.file_io().config().props()).await;
        let at = crate::platform::located(episodes.metadata().location(), &props);
        let dir = format!("{}/bodies", at.trim_end_matches('/'));
        crate::platform::cloud_build_needed(&dir)?;
        match dir.split_once("://") {
            None => Ok(StoredBodies::Local(dir.into())),
            Some((scheme, path)) if scheme.eq_ignore_ascii_case("file") => {
                Ok(StoredBodies::Local(path.into()))
            }
            #[cfg(feature = "cloud")]
            Some(_) => {
                let (service, config) = crate::writer::service(&dir, &props)?;
                crate::install_crypto();
                opendal_conditional::init_default_registry();
                let op = opendal_conditional::Operator::via_iter(service, config)
                    .with_context(|| format!("the object store of {dir}"))?
                    .layer(opendal_conditional::layers::TimeoutLayer::new())
                    .layer(opendal_conditional::layers::RetryLayer::new());
                Ok(StoredBodies::Cloud { op, service })
            }
            #[cfg(not(feature = "cloud"))]
            Some(_) => anyhow::bail!("{dir}: not a local directory"),
        }
    }

    /// Whether the storage itself refuses to delete a body put again since it was looked at.
    pub(crate) fn refuses(&self) -> bool {
        match self {
            StoredBodies::Local(_) => false,
            #[cfg(feature = "cloud")]
            StoredBodies::Cloud { service, .. } => *service != "s3",
        }
    }

    /// The time now by the clock that dates the bodies: the storage's own, read off an object put for it. Its name is
    /// its own, as two purges may ask at once. What a server killed in between left goes here, once it is no other
    /// purge's any more.
    pub(crate) async fn now(&self) -> Result<SystemTime> {
        match self {
            StoredBodies::Local(_) => Ok(SystemTime::now()),
            #[cfg(feature = "cloud")]
            StoredBodies::Cloud { op, .. } => {
                let name = format!("{CLOCK}{}", uuid::Uuid::new_v4().simple());
                op.write(&name, "now").await?;
                let now = self.look(&name).await;
                op.delete(&name).await?;
                let now = now?.context("the object just put isn't there")?.put;
                if let Err(e) = self.clear_clocks(now).await {
                    eprintln!("the objects a purge stopped in between left stay: {e:#}");
                }
                Ok(now)
            }
        }
    }

    /// Lists by the start of the name alone, never the bodies.
    #[cfg(feature = "cloud")]
    async fn clear_clocks(&self, now: SystemTime) -> Result<()> {
        let StoredBodies::Cloud { op, .. } = self else {
            return Ok(());
        };
        for e in op.list(CLOCK).await? {
            if e.name().starts_with(CLOCK)
                && self.look(e.name()).await?.is_some_and(|c| !c.young(now))
            {
                op.delete(e.name()).await?;
            }
        }
        Ok(())
    }

    /// The body `id`; None if there is none.
    async fn look(&self, id: &str) -> Result<Option<Body>> {
        match self {
            StoredBodies::Local(dir) => match std::fs::metadata(dir.join(id)) {
                Ok(m) => Ok(Some(Body {
                    put: m.modified()?,
                    version: None,
                })),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e).with_context(|| format!("look at the body of episode {id}")),
            },
            #[cfg(feature = "cloud")]
            StoredBodies::Cloud { op, service } => match op.stat(id).await {
                Ok(m) => {
                    let put = m
                        .last_modified()
                        .context("the object store dates nothing")?;
                    let version = match *service {
                        "gcs" => m.version(),
                        _ => m.etag(),
                    };
                    Ok(Some(Body {
                        put: put.into(),
                        version: version.map(String::from),
                    }))
                }
                Err(e) if e.kind() == opendal_conditional::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e).with_context(|| format!("look at the body of episode {id}")),
            },
        }
    }

    /// The bodies `ids`, those there.
    pub(crate) async fn look_at(&self, ids: &[String]) -> Result<HashMap<String, Body>> {
        futures::stream::iter(ids.iter().cloned().map(|id| async move {
            let body = self.look(&id).await?;
            anyhow::Ok(body.map(|b| (id, b)))
        }))
        .buffer_unordered(AT_ONCE)
        .try_filter_map(|b| std::future::ready(Ok(b)))
        .try_collect()
        .await
    }

    /// Delete the body `id` if it is still `seen`: false if it was put again since.
    pub(crate) async fn delete_seen(&self, id: &str, seen: &Body) -> Result<bool> {
        #[cfg(feature = "cloud")]
        if let StoredBodies::Cloud { op, service } = self
            && let Some(version) = seen.version.as_deref().filter(|_| *service != "s3")
        {
            let delete = op.delete_with(id);
            let done = match *service {
                "gcs" => delete.if_version_match(version).await,
                _ => delete.if_match(version).await,
            };
            return match done {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == opendal_conditional::ErrorKind::ConditionNotMatch => {
                    Ok(false)
                }
                // Another purge had it.
                Err(e) if e.kind() == opendal_conditional::ErrorKind::NotFound => Ok(true),
                Err(e) => Err(e).with_context(|| format!("delete the body of episode {id}")),
            };
        }
        match self.look(id).await? {
            None => return Ok(true),
            Some(now) if now != *seen => return Ok(false),
            Some(_) => {}
        }
        match self {
            StoredBodies::Local(dir) => match std::fs::remove_file(dir.join(id)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(e).with_context(|| format!("delete the body of episode {id}"))
                }
                _ => Ok(true),
            },
            #[cfg(feature = "cloud")]
            StoredBodies::Cloud { op, .. } => {
                op.delete(id).await?;
                Ok(true)
            }
        }
    }
}
