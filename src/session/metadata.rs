//! Disposable metadata cache. The archive remains the source of truth.
use super::*;

#[cfg(test)]
thread_local! { static ARCHIVE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ArchiveMetadata {
    pub(crate) uuid: String,
    #[serde(default)]
    pub(crate) title: String,
    pub(crate) first_message: String,
    pub(crate) created_at: u64,
    pub(crate) updated_at: u64,
    pub(crate) working_dir: String,
    pub(crate) message_count: usize,
    #[serde(default)]
    pub(crate) headless_pending: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
struct CachedMetadata {
    length: u64,
    modified: std::time::SystemTime,
    metadata: ArchiveMetadata,
}

impl SessionManager {
    pub(crate) fn load_metadata(
        &self,
        uuid: &str,
    ) -> Result<Option<ArchiveMetadata>, SessionLoadError> {
        self.read_metadata(&self.session_path(uuid))
    }

    pub(super) fn read_metadata(
        &self,
        path: &std::path::Path,
    ) -> Result<Option<ArchiveMetadata>, SessionLoadError> {
        let attributes = match std::fs::metadata(path) {
            Ok(attributes) => attributes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(SessionLoadError::Read {
                    path: path.into(),
                    error,
                });
            }
        };
        if let Ok(bytes) = std::fs::read(path.with_extension("meta"))
            && let Ok(cached) = serde_json::from_slice::<CachedMetadata>(&bytes)
            && cached.length == attributes.len()
            && attributes.modified().ok() == Some(cached.modified)
        {
            return Ok(Some(cached.metadata));
        }
        #[cfg(test)]
        ARCHIVE_READS.with(|count| count.set(count.get() + 1));
        let bytes = std::fs::read(path).map_err(|error| SessionLoadError::Read {
            path: path.into(),
            error,
        })?;
        let metadata = serde_json::from_slice(&bytes).map_err(|error| SessionLoadError::Parse {
            path: path.into(),
            error,
        })?;
        // Do not publish a cache if another process replaced the archive while reading.
        if let Ok(after) = std::fs::metadata(path)
            && after.len() == attributes.len()
            && after.modified().ok() == attributes.modified().ok()
        {
            Self::cache_metadata(path, &attributes, &metadata);
        }
        Ok(Some(metadata))
    }

    fn cache_metadata(
        path: &std::path::Path,
        attributes: &std::fs::Metadata,
        metadata: &ArchiveMetadata,
    ) {
        let Ok(modified) = attributes.modified() else {
            return;
        };
        let cached = CachedMetadata {
            length: attributes.len(),
            modified,
            metadata: metadata.clone(),
        };
        let Ok(bytes) = serde_json::to_vec(&cached) else {
            return;
        };
        // Cache failure must not turn a successful archive save into a failure.
        // A partial cache is rejected by the reader and rebuilt from the archive.
        let _ = std::fs::write(path.with_extension("meta"), bytes);
    }

    pub(super) fn cache_saved_metadata(&self, snapshot: &SessionSnapshot) {
        let path = self.session_path(&snapshot.uuid);
        let Ok(attributes) = std::fs::metadata(&path) else {
            return;
        };
        let metadata = ArchiveMetadata {
            uuid: snapshot.uuid.clone(),
            title: snapshot.title.clone(),
            first_message: snapshot.first_message.clone(),
            created_at: snapshot.created_at,
            updated_at: snapshot.updated_at,
            working_dir: snapshot.working_dir.clone(),
            message_count: snapshot.message_count,
            headless_pending: snapshot.headless_pending.clone(),
        };
        Self::cache_metadata(&path, &attributes, &metadata);
    }
}

impl ArchiveMetadata {
    pub(super) fn into_session(self) -> SessionMeta {
        SessionMeta {
            uuid: self.uuid,
            title: self.title,
            first_message: self.first_message,
            created_at: self.created_at,
            updated_at: self.updated_at,
            working_dir: self.working_dir,
            message_count: self.message_count,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_metadata_avoids_archive_reads_and_external_updates_invalidate_it() {
        let manager = SessionManager::for_test(
            PathBuf::from("target").join(format!("metadata-{}", uuid_v4())),
        );
        let mut snapshot = manager.create();
        manager.save(&mut snapshot).unwrap();
        ARCHIVE_READS.with(|count| count.set(0));
        for _ in 0..3 {
            assert_eq!(
                manager.load_metadata(&snapshot.uuid).unwrap().unwrap().uuid,
                snapshot.uuid
            );
            assert_eq!(manager.list_all().unwrap().len(), 1);
        }
        ARCHIVE_READS.with(|count| assert_eq!(count.get(), 0));
        snapshot.headless_pending = Some(serde_json::json!({"external": "must survive"}));
        std::fs::write(
            manager.session_path(&snapshot.uuid),
            serde_json::to_vec(&snapshot).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manager
                .load_metadata(&snapshot.uuid)
                .unwrap()
                .unwrap()
                .headless_pending,
            snapshot.headless_pending
        );
        ARCHIVE_READS.with(|count| assert_eq!(count.get(), 1));
        manager.load_metadata(&snapshot.uuid).unwrap();
        ARCHIVE_READS.with(|count| assert_eq!(count.get(), 1));
        manager.delete(&snapshot.uuid).unwrap();
        assert!(
            !manager
                .session_path(&snapshot.uuid)
                .with_extension("meta")
                .exists()
        );
    }

    #[test]
    #[ignore]
    fn benchmark_metadata_listing() {
        let manager = SessionManager::for_test(
            PathBuf::from("target").join(format!("metadata-benchmark-{}", uuid_v4())),
        );
        manager.ensure_dir().unwrap();
        for index in 0..433 {
            let mut value = serde_json::to_value(manager.create()).unwrap();
            value["uuid"] = format!("session-{index}").into();
            value["ignored_payload"] = "x"
                .repeat(if index < 8 { 20 * 1024 * 1024 } else { 1024 })
                .into();
            std::fs::write(
                manager.session_path(&format!("session-{index}")),
                serde_json::to_vec(&value).unwrap(),
            )
            .unwrap();
        }
        let start = std::time::Instant::now();
        assert_eq!(manager.list_all().unwrap().len(), 433);
        eprintln!("legacy scan and cache fill: {:?}", start.elapsed());
        let start = std::time::Instant::now();
        assert_eq!(manager.list_all().unwrap().len(), 433);
        eprintln!("cached list: {:?}", start.elapsed());
    }
}
