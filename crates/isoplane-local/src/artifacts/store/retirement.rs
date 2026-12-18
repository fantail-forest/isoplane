//! Retired readers can finish on engine workers. Hand the installation
//! transaction and disk work back to the runtime that opened the image.
use super::{ArtifactLocator, DeploymentRecords, FileId, LocalArtifactStore};
use std::sync::Arc;
use tokio::{runtime::Handle, sync::Mutex};
use tokio_util::task::TaskTracker;

/// Cleanup belonging to one installed reader. Concurrent releases wait
/// here before entering the blocking pool, since selection is serialized.
#[derive(Clone, Default)]
pub struct ArtifactRetirements {
    active: TaskTracker,
    turn: Arc<Mutex<()>>,
}

impl ArtifactRetirements {
    /// Wait for released images after route and worker shutdown.
    pub async fn finish(&self) {
        self.active.close();
        self.active.wait().await;
    }
}

pub(in crate::artifacts) struct LastReader {
    runtime: Handle,
    tasks: ArtifactRetirements,
    retired: Option<RetiredArtifact>,
}

struct RetiredArtifact {
    records: DeploymentRecords,
    key: ArtifactLocator,
    id: FileId,
}

impl LastReader {
    pub(in crate::artifacts) fn new(
        tasks: &ArtifactRetirements,
        records: DeploymentRecords,
        key: ArtifactLocator,
        id: FileId,
    ) -> Self {
        Self {
            runtime: Handle::current(),
            tasks: tasks.clone(),
            retired: Some(RetiredArtifact { records, key, id }),
        }
    }
}

impl Drop for LastReader {
    fn drop(&mut self) {
        let Some(retired) = self.retired.take() else {
            return;
        };
        let turn = self.tasks.turn.clone();
        self.tasks.active.spawn_on(
            async move {
                let _turn = turn.lock().await;
                if tokio::task::spawn_blocking(move || {
                    LocalArtifactStore::retired(&retired.records, &retired.key, retired.id);
                })
                .await
                .is_err()
                {
                    tracing::warn!("retired artifact cleanup stopped before reporting completion");
                }
            },
            &self.runtime,
        );
    }
}
