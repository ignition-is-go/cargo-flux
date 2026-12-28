//! Native S3-compatible transport. Every client is built from explicit Flux
//! credentials; compiler-cache credentials and ambient cloud providers are not read.
use anyhow::{Context, Result, anyhow, ensure};
use futures_util::{StreamExt, TryStreamExt, stream::FuturesUnordered};
use object_store::{
    ClientOptions, GetOptions, GetRange, ObjectStore, ObjectStoreExt, RetryConfig,
    aws::AmazonS3Builder, path::Path as ObjectPath,
};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{S3, configured_value};

const PART_SIZE: u64 = 8 * 1024 * 1024;

fn credential(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{name} is missing or empty"))
}

pub(crate) fn storage_error(operation: &str, error: impl std::fmt::Display) -> anyhow::Error {
    // Do not forward HTTP diagnostics that may contain request/auth material.
    let message = error.to_string();
    let category = [
        "AccessDenied",
        "Forbidden",
        "InvalidAccessKeyId",
        "SignatureDoesNotMatch",
        "NoSuchBucket",
        "RequestTimeTooSkewed",
        "certificate",
        "Connection refused",
    ]
    .into_iter()
    .find(|code| message.contains(code))
    .unwrap_or("storage error");
    anyhow!(
        "S3 cache {operation} failed ({category}); check endpoint, client and bucket permissions"
    )
}

pub(crate) fn deadline_after(duration: Duration) -> Option<tokio::time::Instant> {
    (!duration.is_zero()).then(|| tokio::time::Instant::now() + duration)
}

pub(crate) async fn within<F: Future>(
    deadline: Option<tokio::time::Instant>,
    work: F,
) -> Result<F::Output, tokio::time::error::Elapsed> {
    match deadline {
        Some(at) => tokio::time::timeout_at(at, work).await,
        None => Ok(work.await),
    }
}

/// Build a client from explicit Flux credentials, with the request deadline.
pub(crate) fn client(config: &S3) -> Result<(object_store::aws::AmazonS3, Duration)> {
    let bucket = configured_value(&config.bucket, &config.bucket_env, "bucket")?
        .context("S3 cache requires bucket or bucket_env")?;
    ensure!(
        !bucket.is_empty() && !bucket.contains('/'),
        "invalid cache bucket"
    );
    let endpoint = configured_value(&config.endpoint, &config.endpoint_env, "endpoint")?;
    if let Some(endpoint) = &endpoint {
        ensure!(
            (endpoint.starts_with("http://") || endpoint.starts_with("https://"))
                && !endpoint.contains(['@', '?', '#']),
            "cache endpoint must not contain credentials or query parameters"
        );
    }
    let duration = Duration::from_secs(config.timeout_seconds);
    // Keep connection attempts and retries bounded even without a transfer deadline.
    let retry_budget = if duration.is_zero() {
        Duration::from_secs(super::default_timeout())
    } else {
        duration
    };
    let region = std::env::var("CARGO_FLUX_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
    ensure!(!region.is_empty(), "CARGO_FLUX_S3_REGION is empty");
    let mut builder = AmazonS3Builder::new()
        .with_bucket_name(bucket)
        .with_access_key_id(credential("CARGO_FLUX_S3_ACCESS_KEY_ID")?)
        .with_secret_access_key(credential("CARGO_FLUX_S3_SECRET_ACCESS_KEY")?)
        .with_region(region)
        .with_virtual_hosted_style_request(false)
        .with_client_options(
            ClientOptions::new()
                .with_timeout_disabled()
                .with_connect_timeout(retry_budget.min(Duration::from_secs(5))),
        )
        .with_retry(RetryConfig {
            max_retries: 2,
            retry_timeout: retry_budget,
            ..Default::default()
        });
    if let Some(endpoint) = endpoint {
        builder = builder
            .with_allow_http(endpoint.starts_with("http://"))
            .with_endpoint(endpoint);
    }
    if let Ok(token) = std::env::var("CARGO_FLUX_S3_SESSION_TOKEN")
        && !token.is_empty()
    {
        builder = builder.with_token(token);
    }
    let store = builder
        .build()
        .map_err(|error| storage_error("configuration", error))?;
    Ok((store, duration))
}

pub(crate) fn transfer(
    config: &S3,
    key: &str,
    operation: &str,
    file: &Path,
    reserve: u64,
) -> Result<bool> {
    let (store, duration) = client(config)?;
    let location = ObjectPath::parse(format!("{}/{key}.tar", config.prefix.trim_matches('/')))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let deadline = deadline_after(duration);
        let expired = || {
            anyhow!(
                "S3 cache {operation} exceeded {} seconds",
                config.timeout_seconds
            )
        };
        if operation == "download" {
            return within(deadline, async {
                let metadata = match store.head(&location).await {
                    Ok(result) => result,
                    Err(object_store::Error::NotFound { .. }) => return Ok(false),
                    Err(error) => return Err(storage_error(operation, error)),
                };
                crate::storage::space::check(file, metadata.size, reserve)?;
                let mut destination = tokio::fs::File::create(file).await?;
                destination.set_max_buf_size(PART_SIZE as usize);
                let mut output = tokio::io::BufWriter::with_capacity(4 * 1024 * 1024, destination);
                let length = metadata.size;
                if length >= 64 * 1024 * 1024 && metadata.e_tag.is_some() {
                    let etag = metadata.e_tag.clone();
                    // Pin concurrent ranges to the probed ETag so a writer
                    // replacing the cache cannot mix object versions.
                    let mut chunks =
                        futures_util::stream::iter((0..length).step_by(PART_SIZE as usize))
                            .map(|start| {
                                let range = start..start.saturating_add(PART_SIZE).min(length);
                                let options = GetOptions {
                                    if_match: etag.clone(),
                                    range: Some(GetRange::Bounded(range.clone())),
                                    ..Default::default()
                                };
                                let store = &store;
                                let location = &location;
                                async move {
                                    let response = store
                                        .get_opts(location, options)
                                        .await
                                        .map_err(|error| storage_error(operation, error))?;
                                    ensure!(
                                        response.range == range,
                                        "S3 range response did not match requested bytes"
                                    );
                                    let bytes = response
                                        .bytes()
                                        .await
                                        .map_err(|error| storage_error(operation, error))?;
                                    ensure!(
                                        bytes.len() as u64 == range.end - range.start,
                                        "incomplete S3 range response"
                                    );
                                    Ok::<_, anyhow::Error>(bytes)
                                }
                            })
                            .buffered(4);
                    while let Some(bytes) = chunks.try_next().await? {
                        output.write_all(&bytes).await?;
                    }
                } else {
                    let result = store
                        .get(&location)
                        .await
                        .map_err(|error| storage_error(operation, error))?;
                    let mut stream = result.into_stream();
                    while let Some(bytes) = stream
                        .try_next()
                        .await
                        .map_err(|error| storage_error(operation, error))?
                    {
                        output.write_all(&bytes).await?;
                    }
                }
                output.flush().await?;
                Ok(true)
            })
            .await
            .map_err(|_| expired())?;
        }

        upload_file(&store, &location, file, deadline)
            .await
            .map(|()| true)
            .map_err(|error| {
                if error.is::<tokio::time::error::Elapsed>() {
                    expired()
                } else {
                    error
                }
            })
    })
}

/// Upload a file in fixed-size parts within `deadline`. Shared by the build
/// cache and the content-addressed snapshot store.
pub(crate) async fn upload_file(
    store: &dyn ObjectStore,
    location: &ObjectPath,
    file: &Path,
    deadline: Option<tokio::time::Instant>,
) -> Result<()> {
    let operation = "upload";
    let length = std::fs::metadata(file)?.len();
    if length <= PART_SIZE {
        let bytes = within(deadline, tokio::fs::read(file)).await??;
        within(deadline, store.put(location, bytes.into()))
            .await?
            .map_err(|error| storage_error(operation, error))?;
        return Ok(());
    }
    // Fixed-size parts bound memory and work with MinIO and other S3 stores.
    let mut upload = within(deadline, store.put_multipart(location))
        .await?
        .map_err(|error| storage_error(operation, error))?;
    let result = within(deadline, async {
        let mut input = tokio::fs::File::open(file).await?;
        input.set_max_buf_size(PART_SIZE as usize);
        let mut remaining = length;
        let mut pending = FuturesUnordered::new();
        while remaining > 0 {
            let size = remaining.min(PART_SIZE) as usize;
            let mut bytes = vec![0; size];
            input.read_exact(&mut bytes).await?;
            pending.push(upload.put_part(bytes.into()));
            if pending.len() >= 4 {
                pending
                    .try_next()
                    .await
                    .map_err(|error| storage_error(operation, error))?;
            }
            remaining -= size as u64;
        }
        while pending
            .try_next()
            .await
            .map_err(|error| storage_error(operation, error))?
            .is_some()
        {}
        upload
            .complete()
            .await
            .map_err(|error| storage_error(operation, error))?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    if result.is_err() {
        // Cleanup has its own short bound; never turn a failed upload into
        // a published cache entry or an unbounded teardown.
        let _ = tokio::time::timeout(Duration::from_secs(5), upload.abort()).await;
    }
    result
}
