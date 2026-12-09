//! One object-store client for content-addressed snapshots, over either the
//! configured cache directory or S3.
use super::*;
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use object_store::{ObjectStore, ObjectStoreExt, PutPayload, path::Path as ObjectPath};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::cache::s3;

/// Concurrent requests for existence checks, ranges and pack uploads.
const REQUESTS: usize = 16;
/// Largest single range request.
const PART: u64 = 8 * 1024 * 1024;

pub(super) struct Remote {
    runtime: tokio::runtime::Runtime,
    store: Arc<dyn ObjectStore>,
    prefix: String,
    timeout: Duration,
}

impl Remote {
    pub(super) fn open(root: &Path, store: &Store) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (store, prefix, timeout): (Arc<dyn ObjectStore>, _, _) = match &store.s3 {
            Some(config) => {
                let (client, timeout) = s3::client(config)?;
                (
                    Arc::new(client),
                    config.prefix.trim_matches('/').to_owned(),
                    timeout,
                )
            }
            None => {
                let directory = root.join(
                    store
                        .directory
                        .as_deref()
                        .unwrap_or(Path::new(".flux/cache")),
                );
                fs::create_dir_all(&directory)?;
                (
                    Arc::new(object_store::local::LocalFileSystem::new_with_prefix(
                        directory,
                    )?),
                    String::new(),
                    Duration::from_secs(24 * 60 * 60),
                )
            }
        };
        Ok(Self {
            runtime,
            store,
            prefix,
            timeout,
        })
    }

    fn location(&self, name: &str) -> Result<ObjectPath> {
        Ok(ObjectPath::parse(if self.prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{}/{name}", self.prefix)
        })?)
    }

    fn run<T>(&self, operation: &str, work: impl Future<Output = Result<T>>) -> Result<T> {
        self.runtime.block_on(async {
            tokio::time::timeout(self.timeout, work)
                .await
                .map_err(|_| anyhow::anyhow!("storage {operation} exceeded {:?}", self.timeout))?
        })
    }

    pub(super) fn get(&self, name: &str) -> Result<Option<Bytes>> {
        let location = self.location(name)?;
        self.run("download", async {
            match self.store.get(&location).await {
                Ok(result) => Ok(Some(
                    result
                        .bytes()
                        .await
                        .map_err(|error| s3::storage_error("download", error))?,
                )),
                Err(object_store::Error::NotFound { .. }) => Ok(None),
                Err(error) => Err(s3::storage_error("download", error)),
            }
        })
    }

    pub(super) fn put(&self, name: &str, bytes: Vec<u8>) -> Result<()> {
        let location = self.location(name)?;
        self.run("upload", async {
            self.store
                .put(&location, PutPayload::from(bytes))
                .await
                .map_err(|error| s3::storage_error("upload", error))?;
            Ok(())
        })
    }

    /// Upload each `(name, file)` pair, several at a time.
    pub(super) fn put_files(&self, files: &[(String, PathBuf)]) -> Result<()> {
        let files = files
            .iter()
            .map(|(name, file)| Ok((self.location(name)?, file)))
            .collect::<Result<Vec<_>>>()?;
        let deadline = tokio::time::Instant::now() + self.timeout;
        self.run("upload", async {
            futures_util::stream::iter(files.iter().map(|(location, file)| {
                s3::upload_file(self.store.as_ref(), location, file, deadline)
            }))
            .buffer_unordered(4)
            .try_collect::<Vec<()>>()
            .await?;
            Ok(())
        })
    }

    /// Which of `names` exist.
    pub(super) fn exists(&self, names: &[String]) -> Result<Vec<bool>> {
        let locations = names
            .iter()
            .map(|name| self.location(name))
            .collect::<Result<Vec<_>>>()?;
        self.run("lookup", async {
            futures_util::stream::iter(locations.iter().map(|location| async move {
                match self.store.head(location).await {
                    Ok(_) => Ok(true),
                    Err(object_store::Error::NotFound { .. }) => Ok(false),
                    Err(error) => Err(s3::storage_error("lookup", error)),
                }
            }))
            .buffered(REQUESTS)
            .try_collect()
            .await
        })
    }

    /// Fetch byte ranges of several objects; `None` for a missing object.
    /// Ranges are split into parts fetched concurrently, so one large blob
    /// does not download as a single serial stream.
    pub(super) fn get_ranges(
        &self,
        requests: &[(String, Vec<Range<u64>>)],
    ) -> Result<Vec<Option<Vec<Bytes>>>> {
        let mut parts = Vec::new();
        for (request, (name, ranges)) in requests.iter().enumerate() {
            let location = self.location(name)?;
            for (index, range) in ranges.iter().enumerate() {
                for start in (range.start..range.end).step_by(PART as usize) {
                    parts.push((
                        request,
                        index,
                        location.clone(),
                        start..(start + PART).min(range.end),
                    ));
                }
            }
        }
        let fetched: Vec<Option<Bytes>> = self.run("download", async {
            futures_util::stream::iter(parts.iter().map(|(_, _, location, range)| async move {
                match self.store.get_range(location, range.clone()).await {
                    Ok(bytes) => {
                        ensure!(
                            bytes.len() as u64 == range.end - range.start,
                            "incomplete storage range response"
                        );
                        Ok(Some(bytes))
                    }
                    Err(object_store::Error::NotFound { .. }) => Ok(None),
                    Err(error) => Err(s3::storage_error("download", error)),
                }
            }))
            .buffered(REQUESTS)
            .try_collect()
            .await
        })?;
        let mut output: Vec<Option<Vec<Vec<u8>>>> = requests
            .iter()
            .map(|(_, ranges)| Some(vec![Vec::new(); ranges.len()]))
            .collect();
        for ((request, index, _, _), bytes) in parts.iter().zip(fetched) {
            match (bytes, &mut output[*request]) {
                (Some(bytes), Some(ranges)) => ranges[*index].extend_from_slice(&bytes),
                (None, slot) => *slot = None,
                (Some(_), None) => (),
            }
        }
        Ok(output
            .into_iter()
            .map(|ranges| ranges.map(|ranges| ranges.into_iter().map(Bytes::from).collect()))
            .collect())
    }

    /// Names under `directory` (relative to the store) and their ages.
    pub(super) fn list(&self, directory: &str) -> Result<Vec<(String, SystemTime)>> {
        let location = self.location(directory)?;
        let strip = if self.prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", self.prefix)
        };
        self.run("list", async {
            let mut listing = self.store.list(Some(&location));
            let mut names = Vec::new();
            while let Some(meta) = listing.next().await {
                let meta = match meta {
                    Ok(meta) => meta,
                    Err(object_store::Error::NotFound { .. }) => break,
                    Err(error) => return Err(s3::storage_error("list", error)),
                };
                let name = meta.location.as_ref();
                let name = name.strip_prefix(&strip).unwrap_or(name).to_owned();
                names.push((name, SystemTime::from(meta.last_modified)));
            }
            Ok(names)
        })
    }

    pub(super) fn delete(&self, name: &str) -> Result<()> {
        let location = self.location(name)?;
        self.run("delete", async {
            match self.store.delete(&location).await {
                Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
                Err(error) => Err(s3::storage_error("delete", error)),
            }
        })
    }
}
