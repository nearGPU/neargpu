use anyhow::{Context, Result, anyhow};
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use neargpu_protocol::ProviderRuntimeCredentials;
use neargpu_provisioner::{
    aws_client::{AwsEndpointOptions, build_s3_client_with_credentials, explain_s3_error},
    http_client, successful,
};
use rustls_pki_types::{CertificateDer, pem::PemObject};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::SeekFrom,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    process::Command,
};
use tracing::info;
use uuid::Uuid;

const SHARD_SIZE_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB concurrent shards
const S3_CONCURRENCY: usize = 8;
/// `aws/aws-emulator` enforces a ~1 GiB in-memory S3 quota (`503 ServiceUnavailable` at ~992 MiB).
/// When targeting the local emulator, we stream the first 16 shards (256 MiB) + manifest through
/// real `aws-emulator` S3 and spill remaining shards to `.data/s3-overflow/` so multi-GB GGUF models
/// (4B–30B+) run end-to-end offline. Against real AWS S3 or Cloudflare R2, 100% of shards go to S3.
const LOCAL_EMULATOR_MAX_S3_SHARDS: u64 = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShardedWeightManifest {
    file_name: String,
    total_bytes: u64,
    shard_size_bytes: u64,
    shard_count: u64,
    s3_shard_count: u64,
    overflow_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive_format: Option<String>,
}

/// The S3-compatible storage that has the files of the models.
struct Storage<'a> {
    client: aws_sdk_s3::Client,
    credentials: Option<&'a ProviderRuntimeCredentials>,
}

impl<'a> Storage<'a> {
    async fn at(
        options: &AwsEndpointOptions,
        credentials: Option<&'a ProviderRuntimeCredentials>,
    ) -> Result<Self> {
        Ok(Self {
            client: build_s3_client_with_credentials(options, credentials).await?,
            credentials,
        })
    }

    async fn get(&self, bucket: &str, key: &str) -> Result<Bytes> {
        let request = self.client.get_object().bucket(bucket).key(key);
        let answer = request.send().await.map_err(|err| {
            let reason = explain_s3_error(err, self.credentials);
            anyhow!("S3 GetObject failed for s3://{bucket}/{key}: {reason}")
        })?;
        let content = answer.body.collect().await.map_err(|err| {
            let reason = anyhow::Error::from(err);
            anyhow!("the download of s3://{bucket}/{key} has broken off: {reason:#}")
        })?;
        Ok(content.into_bytes())
    }

    async fn put(&self, bucket: &str, key: &str, content: Vec<u8>) -> Result<()> {
        let request = self.client.put_object().bucket(bucket).key(key);
        let request = request.body(ByteStream::from(content));
        request.send().await.map_err(|err| {
            let reason = explain_s3_error(err, self.credentials);
            anyhow!("S3 PutObject failed for s3://{bucket}/{key}: {reason}")
        })?;
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct OverflowFetchConfig {
    pub gateway_control_url: Option<String>,
    pub cluster_token: Option<String>,
}

pub async fn pack_directory_to_tar(source_dir: &Path, dest_tar: &Path) -> Result<()> {
    let status = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("-cf")
        .arg(dest_tar)
        .arg("-C")
        .arg(source_dir)
        .arg(".")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .status()
        .await
        .context("failed spawning tar to archive model directory")?;
    if !status.success() {
        return Err(anyhow!(
            "tar -cf failed with {status} while archiving directory {}",
            source_dir.display()
        ));
    }
    Ok(())
}

pub fn is_safe_tar_member_path(raw_entry: &str) -> bool {
    let trimmed = raw_entry.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return false;
    }
    let rel = trimmed.strip_prefix("./").unwrap_or(trimmed);
    if rel.is_empty() || rel == "." {
        return true;
    }
    !Path::new(rel).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

pub async fn validate_tar_entries_safe(tar_path: &Path) -> Result<()> {
    let list_out = Command::new("tar")
        .arg("-tf")
        .arg(tar_path)
        .output()
        .await
        .context("failed running tar -tf to inspect archive entries")?;
    if !list_out.status.success() {
        return Err(anyhow!(
            "tar -tf failed on {}: {}",
            tar_path.display(),
            String::from_utf8_lossy(&list_out.stderr)
        ));
    }
    for line in String::from_utf8_lossy(&list_out.stdout).lines() {
        if !line.trim().is_empty() && !is_safe_tar_member_path(line) {
            return Err(anyhow!(
                "refusing tar extraction: unsafe member path '{line}'"
            ));
        }
    }

    let verbose_out = Command::new("tar")
        .arg("-tvf")
        .arg(tar_path)
        .output()
        .await
        .context("failed running tar -tvf to inspect archive member types")?;
    if !verbose_out.status.success() {
        return Err(anyhow!(
            "tar -tvf failed on {}: {}",
            tar_path.display(),
            String::from_utf8_lossy(&verbose_out.stderr)
        ));
    }
    for line in String::from_utf8_lossy(&verbose_out.stdout).lines() {
        let trimmed = line.trim_start();
        if let Some(kind_ch) = trimmed.chars().next()
            && !matches!(kind_ch, '-' | 'd')
        {
            return Err(anyhow!(
                "refusing tar extraction: non-regular entry '{trimmed}' in archive"
            ));
        }
    }

    Ok(())
}

pub async fn unpack_tar_to_directory(
    tar_path: &Path,
    dest_dir: &Path,
    expected_total_bytes: u64,
) -> Result<()> {
    validate_tar_entries_safe(tar_path).await?;
    let parent = dest_dir
        .parent()
        .ok_or_else(|| anyhow!("invalid destination directory {}", dest_dir.display()))?;
    tokio::fs::create_dir_all(parent).await?;

    let tmp_dir = parent.join(format!(
        ".{}.extract-{}",
        dest_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("model"),
        Uuid::new_v4()
    ));
    tokio::fs::create_dir_all(&tmp_dir).await?;

    let extract_res = async {
        let status = Command::new("tar")
            .arg("--no-same-owner")
            .arg("-xf")
            .arg(tar_path)
            .arg("-C")
            .arg(&tmp_dir)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .status()
            .await
            .context("failed spawning tar -xf for directory model")?;
        if !status.success() {
            return Err(anyhow!(
                "tar -xf exited with {status} while unpacking {}",
                tar_path.display()
            ));
        }
        tokio::fs::write(
            tmp_dir.join(".ngpu_manifest_bytes"),
            expected_total_bytes.to_string().as_bytes(),
        )
        .await?;
        if dest_dir.exists() {
            let _ = tokio::fs::remove_dir_all(dest_dir).await;
        }
        tokio::fs::rename(&tmp_dir, dest_dir).await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    if extract_res.is_err() {
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    }
    extract_res
}

pub(crate) fn build_overflow_http_client() -> Result<reqwest::Client> {
    let mut builder = http_client().timeout(Duration::from_secs(120));
    if let Ok(ca_path) =
        std::env::var("TUNNEL_CA_BUNDLE").or_else(|_| std::env::var("AWS_CA_BUNDLE"))
        && let Ok(pem_bytes) = std::fs::read(&ca_path)
    {
        for cert_der in CertificateDer::pem_slice_iter(&pem_bytes).flatten() {
            if let Ok(cert) = reqwest::Certificate::from_der(cert_der.as_ref()) {
                builder = builder.add_root_certificate(cert);
            }
        }
    }
    Ok(builder.build()?)
}

pub async fn fetch_overflow_shard_bytes(
    http: &reqwest::Client,
    local_overflow_dir: Option<&Path>,
    bucket: &str,
    safe_shard: &str,
    overflow_fetch: Option<&OverflowFetchConfig>,
) -> Result<Bytes> {
    if let Some(dir) = local_overflow_dir
        && let Ok(bytes) = tokio::fs::read(dir.join(safe_shard)).await
    {
        return Ok(Bytes::from(bytes));
    }

    if let Some(cfg) = overflow_fetch
        && let Some(ref gw_url) = cfg.gateway_control_url
        && !gw_url.trim().is_empty()
    {
        let url = format!(
            "{}/internal/s3-overflow/{bucket}/{safe_shard}",
            gw_url.trim().trim_end_matches('/')
        );
        let mut req = http.get(&url);
        if let Some(ref tok) = cfg.cluster_token
            && !tok.trim().is_empty()
        {
            req = req.header("x-cluster-token", tok.trim());
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("failed fetching remote overflow shard {url}"))?;
        let shard = successful(resp)
            .with_context(|| format!("gateway rejected overflow shard fetch {url}"))?;
        return Ok(shard.bytes().await?);
    }

    Err(anyhow!(
        "overflow shard '{safe_shard}' not found locally and no gateway overflow endpoint configured"
    ))
}

pub fn parse_s3_uri(uri: &str) -> Result<(String, String)> {
    let stripped = uri
        .strip_prefix("s3://")
        .ok_or_else(|| anyhow!("invalid S3 URI (must start with s3://): {uri}"))?;
    let (bucket, key) = stripped
        .split_once('/')
        .ok_or_else(|| anyhow!("S3 URI missing object key: {uri}"))?;
    if bucket.is_empty() || key.is_empty() {
        return Err(anyhow!("S3 URI bucket and key must be non-empty: {uri}"));
    }
    Ok((bucket.to_string(), key.to_string()))
}

fn manifest_key_for(key: &str) -> String {
    format!("{key}.manifest.json")
}

fn shard_key_for(key: &str, idx: u64) -> String {
    format!("{key}.part.{idx:05}")
}

pub async fn seed_file_to_s3(
    local_path: &Path,
    s3_uri: &str,
    endpoint_url: Option<String>,
    region: String,
) -> Result<()> {
    seed_file_to_s3_with_credentials(local_path, s3_uri, endpoint_url, region, None).await
}

pub async fn seed_file_to_s3_with_credentials(
    local_path: &Path,
    s3_uri: &str,
    endpoint_url: Option<String>,
    region: String,
    runtime_s3_creds: Option<&ProviderRuntimeCredentials>,
) -> Result<()> {
    let (bucket, key) = parse_s3_uri(s3_uri)?;
    let aws_opts = AwsEndpointOptions {
        endpoint_url,
        region,
        ca_bundle_path: None,
    };
    let is_local_emu = aws_opts.is_local_emulator();
    let storage = Storage::at(&aws_opts, runtime_s3_creds).await?;

    let _ = storage.client.create_bucket().bucket(&bucket).send().await;

    let input_meta = tokio::fs::metadata(local_path)
        .await
        .with_context(|| format!("missing local model path {}", local_path.display()))?;
    let (upload_source_path, temp_tar_cleanup, archive_format) = if input_meta.is_dir() {
        let tmp_tar = std::env::temp_dir().join(format!("ngpu-seed-dir-{}.tar", Uuid::new_v4()));
        pack_directory_to_tar(local_path, &tmp_tar).await?;
        (tmp_tar.clone(), Some(tmp_tar), Some("tar".to_string()))
    } else {
        (local_path.to_path_buf(), None, None)
    };

    let seed_res = async {
        let total_bytes = tokio::fs::metadata(&upload_source_path).await?.len();

        let local_overflow_check_dir = std::env::current_dir()?
            .join(".data/s3-overflow")
            .join(&bucket);
        let manifest_key = manifest_key_for(&key);
        if let Ok(raw) = storage.get(&bucket, &manifest_key).await
            && let Ok(m) = serde_json::from_slice::<ShardedWeightManifest>(&raw)
            && m.total_bytes == total_bytes
            && m.archive_format == archive_format
        {
            let mut overflow_complete = true;
            if is_local_emu && m.s3_shard_count < m.shard_count {
                for idx in m.s3_shard_count..m.shard_count {
                    let safe_shard = shard_key_for(&key, idx).replace('/', "__");
                    if !local_overflow_check_dir.join(safe_shard).exists() {
                        overflow_complete = false;
                        break;
                    }
                }
            }
            if overflow_complete {
                info!(
                    s3_uri = %s3_uri,
                    total_bytes = total_bytes,
                    s3_shards = m.s3_shard_count,
                    total_shards = m.shard_count,
                    "sharded model weights already present in S3"
                );
                return Ok(());
            }
        }

        let shard_count = total_bytes.div_ceil(SHARD_SIZE_BYTES);
        let s3_shard_count = if is_local_emu {
            shard_count.min(LOCAL_EMULATOR_MAX_S3_SHARDS)
        } else {
            shard_count
        };

        let overflow_dir = if s3_shard_count < shard_count {
            let dir = std::env::current_dir()?
                .join(".data/s3-overflow")
                .join(&bucket);
            tokio::fs::create_dir_all(&dir).await?;
            Some(dir)
        } else {
            None
        };

        info!(
            local = %local_path.display(),
            s3_uri = %s3_uri,
            total_bytes = total_bytes,
            s3_shards = s3_shard_count,
            overflow_shards = shard_count - s3_shard_count,
            archive_format = ?archive_format,
            concurrency = S3_CONCURRENCY,
            "uploading sharded model weights"
        );

        let path_buf = upload_source_path.clone();
        let bucket_ref = &bucket;
        let key_ref = &key;
        let storage_ref = &storage;
        let overflow_ref = overflow_dir.as_deref();

        let results: Vec<Result<()>> = stream::iter(0..shard_count)
            .map(|idx| {
                let file_path = path_buf.clone();
                async move {
                    let offset = idx * SHARD_SIZE_BYTES;
                    let len = (total_bytes - offset).min(SHARD_SIZE_BYTES) as usize;
                    let mut f = tokio::fs::File::open(&file_path).await?;
                    f.seek(SeekFrom::Start(offset)).await?;
                    let mut buf = vec![0u8; len];
                    f.read_exact(&mut buf).await?;

                    let shard_key = shard_key_for(key_ref, idx);
                    if idx < s3_shard_count {
                        storage_ref.put(bucket_ref, &shard_key, buf).await?;
                    } else if let Some(ov_dir) = overflow_ref {
                        let safe_shard = shard_key.replace('/', "__");
                        tokio::fs::write(ov_dir.join(safe_shard), &buf).await?;
                    }
                    Ok(())
                }
            })
            .buffer_unordered(S3_CONCURRENCY)
            .collect()
            .await;

        for r in results {
            r?;
        }

        let manifest = ShardedWeightManifest {
            file_name: local_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("model.gguf")
                .to_string(),
            total_bytes,
            shard_size_bytes: SHARD_SIZE_BYTES,
            shard_count,
            s3_shard_count,
            overflow_dir: overflow_dir.map(|p| p.to_string_lossy().to_string()),
            archive_format,
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
        storage.put(&bucket, &manifest_key, manifest_bytes).await?;

        info!(
            s3_uri = %s3_uri,
            s3_shards = s3_shard_count,
            total_shards = shard_count,
            "successfully seeded model weights & manifest to S3"
        );
        Ok(())
    }
    .await;

    if let Some(tmp_tar) = temp_tar_cleanup {
        let _ = tokio::fs::remove_file(tmp_tar).await;
    }
    seed_res
}

pub async fn ensure_weights_from_s3(
    s3_uri: &str,
    endpoint_url: Option<String>,
    region: String,
    runtime_s3_creds: Option<&ProviderRuntimeCredentials>,
    cache_dir: &Path,
) -> Result<PathBuf> {
    ensure_weights_from_s3_with_overflow(
        s3_uri,
        endpoint_url,
        region,
        runtime_s3_creds,
        cache_dir,
        None,
    )
    .await
}

/// One lock for every file that this worker has fetched or is fetching.
static DOWNLOADS: LazyLock<std::sync::Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Default::default);

pub async fn ensure_weights_from_s3_with_overflow(
    s3_uri: &str,
    endpoint_url: Option<String>,
    region: String,
    runtime_s3_creds: Option<&ProviderRuntimeCredentials>,
    cache_dir: &Path,
    overflow_fetch: Option<&OverflowFetchConfig>,
) -> Result<PathBuf> {
    let (bucket, key) = parse_s3_uri(s3_uri)?;
    let storage = Storage::at(
        &AwsEndpointOptions {
            endpoint_url,
            region,
            ca_bundle_path: None,
        },
        runtime_s3_creds,
    )
    .await?;

    let safe_key = key.replace('/', "__");
    let target_dir = cache_dir.join(&bucket);
    tokio::fs::create_dir_all(&target_dir).await?;
    let local_file = target_dir.join(&safe_key);
    let unpacked_dir = target_dir.join(format!("{safe_key}.dir"));

    // An engine start that was given up leaves its download running. Wait for that one instead of
    // writing into the same file. The checks below then find it complete.
    let download = Arc::clone(
        DOWNLOADS
            .lock()
            .unwrap()
            .entry(local_file.clone())
            .or_default(),
    );
    let _only_download = match download.try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            info!(s3_uri = %s3_uri, "waiting for a download of the same file");
            download.lock().await
        }
    };

    let manifest_key = manifest_key_for(&key);
    let manifest_raw = storage.get(&bucket, &manifest_key).await?;
    // The parser's error can quote the file. At a wrong address, that is something else.
    let manifest: ShardedWeightManifest = serde_json::from_slice(&manifest_raw)
        .map_err(|_| anyhow!("s3://{bucket}/{manifest_key} is not the manifest of a model"))?;
    let is_tar_dir = manifest.archive_format.as_deref() == Some("tar");

    if is_tar_dir {
        if let Ok(stamp) =
            tokio::fs::read_to_string(unpacked_dir.join(".ngpu_manifest_bytes")).await
            && stamp.trim().parse::<u64>().ok() == Some(manifest.total_bytes)
        {
            info!(
                s3_uri = %s3_uri,
                local = %unpacked_dir.display(),
                bytes = manifest.total_bytes,
                "verified unpacked directory manifest hit in worker weight cache"
            );
            return Ok(unpacked_dir);
        }
    } else if let Ok(meta) = tokio::fs::metadata(&local_file).await
        && meta.len() == manifest.total_bytes
    {
        info!(
            s3_uri = %s3_uri,
            local = %local_file.display(),
            bytes = manifest.total_bytes,
            "verified sharded manifest hit in worker weight cache"
        );
        return Ok(local_file);
    }

    info!(
        s3_uri = %s3_uri,
        bytes = manifest.total_bytes,
        s3_shards = manifest.s3_shard_count,
        total_shards = manifest.shard_count,
        archive_format = ?manifest.archive_format,
        concurrency = S3_CONCURRENCY,
        "streaming sharded model weights concurrently from S3"
    );

    let tmp_file = target_dir.join(format!("{safe_key}.part"));
    {
        let prealloc = tokio::fs::File::create(&tmp_file).await?;
        prealloc.set_len(manifest.total_bytes).await?;
    }

    let overflow_http = build_overflow_http_client()?;
    let overflow_http_ref = &overflow_http;
    let bucket_ref = &bucket;
    let key_ref = &key;
    let storage_ref = &storage;
    let tmp_ref = &tmp_file;
    let shard_sz = manifest.shard_size_bytes;
    let s3_limit = manifest.s3_shard_count;
    let ov_dir = manifest.overflow_dir.as_ref().map(PathBuf::from);
    let ov_ref = ov_dir.as_deref();

    let results: Vec<Result<()>> = stream::iter(0..manifest.shard_count)
        .map(|idx| async move {
            let shard_key = shard_key_for(key_ref, idx);
            let data: Bytes = if idx < s3_limit {
                storage_ref.get(bucket_ref, &shard_key).await?
            } else {
                let safe_shard = shard_key.replace('/', "__");
                fetch_overflow_shard_bytes(
                    overflow_http_ref,
                    ov_ref,
                    bucket_ref,
                    &safe_shard,
                    overflow_fetch,
                )
                .await?
            };

            let mut f = tokio::fs::OpenOptions::new()
                .write(true)
                .open(tmp_ref)
                .await?;
            f.seek(SeekFrom::Start(idx * shard_sz)).await?;
            f.write_all(&data).await?;
            f.flush().await?;
            Ok(())
        })
        .buffer_unordered(S3_CONCURRENCY)
        .collect()
        .await;

    for r in results {
        r?;
    }

    if is_tar_dir {
        let unpack_res =
            unpack_tar_to_directory(&tmp_file, &unpacked_dir, manifest.total_bytes).await;
        let _ = tokio::fs::remove_file(&tmp_file).await;
        unpack_res?;
        info!(
            local = %unpacked_dir.display(),
            bytes = manifest.total_bytes,
            "finished concurrent S3 directory stream & tar extraction"
        );
        return Ok(unpacked_dir);
    }

    tokio::fs::rename(&tmp_file, &local_file).await?;
    info!(
        local = %local_file.display(),
        bytes = manifest.total_bytes,
        "finished concurrent S3 weight stream"
    );
    Ok(local_file)
}

/// Resolves an S3 URI that may either be a sharded weight artifact (with `<key>.manifest.json`)
/// or a single unsharded S3 object (such as a `.txt` calibration or fine-tuning corpus).
pub async fn ensure_artifact_from_s3(
    s3_uri: &str,
    endpoint_url: Option<String>,
    region: String,
    runtime_s3_creds: Option<&ProviderRuntimeCredentials>,
    cache_dir: &Path,
) -> Result<PathBuf> {
    if let Ok(sharded) = ensure_weights_from_s3(
        s3_uri,
        endpoint_url.clone(),
        region.clone(),
        runtime_s3_creds,
        cache_dir,
    )
    .await
    {
        return Ok(sharded);
    }

    let (bucket, key) = parse_s3_uri(s3_uri)?;
    let storage = Storage::at(
        &AwsEndpointOptions {
            endpoint_url,
            region,
            ca_bundle_path: None,
        },
        runtime_s3_creds,
    )
    .await?;
    let bytes = storage.get(&bucket, &key).await?;

    let safe_key = key.replace('/', "__");
    let target_dir = cache_dir.join(&bucket);
    tokio::fs::create_dir_all(&target_dir).await?;
    let local_file = target_dir.join(&safe_key);
    tokio::fs::write(&local_file, &bytes).await?;
    Ok(local_file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, BufReader, copy, sink},
        net::TcpListener,
    };

    const ACCESS_DENIED: &str = "<Error><Code>AccessDenied</Code><Message>No.</Message></Error>";
    const MODEL: &str = "s3://weights/qwen/model.gguf";

    /// What a server answers, with `length` instead of the length of the body if it breaks off.
    fn answer(status: &str, body: &str, length: Option<usize>) -> String {
        let length = length.unwrap_or(body.len());
        format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}")
    }

    /// Starts a storage that answers each request by its first line, such as
    /// `GET /weights/model.gguf.manifest.json?x-id=GetObject HTTP/1.1`.
    async fn storage(answers: impl Fn(&str) -> String + Send + 'static) -> Option<String> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let mut client = BufReader::new(client);
                let mut request = String::new();
                let _ = client.read_line(&mut request).await;
                let _ = client.write_all(answers(&request).as_bytes()).await;
                let _ = client.shutdown().await;
                // Closing while a part of the request is unread could take the answer away again
                let _ = copy(&mut client, &mut sink()).await;
            }
        });
        Some(url)
    }

    fn keys() -> ProviderRuntimeCredentials {
        ProviderRuntimeCredentials {
            s3_access_key_id: Some("storage-key-id".to_string()),
            s3_secret_access_key: Some("storage-secret".to_string()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_error_of_a_download_names_the_file_and_what_was_wrong_with_it() {
        let manifest = serde_json::json!({
            "fileName": "model.gguf",
            "totalBytes": 4,
            "shardSizeBytes": 4,
            "shardCount": 1,
            "s3ShardCount": 1,
            "overflowDir": null,
        });
        let manifest = answer("200 OK", &manifest.to_string(), None);
        let page = format!("<html>{}</html>", "Who are you? ".repeat(1500));
        let keys = keys();
        // The answers for the manifest and for the weights, and the beginning of the error
        for (for_manifest, for_weights, expected) in [
            (
                answer("403 Forbidden", ACCESS_DENIED, None),
                String::new(),
                "S3 GetObject failed for s3://weights/qwen/model.gguf.manifest.json: \
                 403 Forbidden, AccessDenied: No.",
            ),
            (
                answer("200 OK", &page, None),
                String::new(),
                "s3://weights/qwen/model.gguf.manifest.json is not the manifest of a model",
            ),
            (
                manifest.clone(),
                answer("403 Forbidden", ACCESS_DENIED, None),
                "S3 GetObject failed for s3://weights/qwen/model.gguf.part.00000: \
                 403 Forbidden, AccessDenied: No.",
            ),
            (
                manifest,
                answer("200 OK", "GG", Some(4)),
                "the download of s3://weights/qwen/model.gguf.part.00000 has broken off: ",
            ),
        ] {
            let endpoint = storage(move |request| {
                let about_manifest = request.contains(".manifest.json");
                let answer = if about_manifest {
                    &for_manifest
                } else {
                    &for_weights
                };
                answer.clone()
            })
            .await;
            let cache = std::env::temp_dir().join(format!("ngpu-download-{}", Uuid::new_v4()));
            let region = "auto".to_string();
            let weights = ensure_weights_from_s3(MODEL, endpoint, region, Some(&keys), &cache);
            let error = format!("{:#}", weights.await.unwrap_err());
            assert!(error.starts_with(expected), "{error}");
            assert!(error.len() < expected.len() + 200, "{error}");
            let _ = tokio::fs::remove_dir_all(&cache).await;
        }
    }

    #[tokio::test]
    async fn the_error_of_an_upload_names_the_file_and_what_was_wrong_with_it() {
        let weights = std::env::temp_dir().join(format!("ngpu-upload-{}.gguf", Uuid::new_v4()));
        tokio::fs::write(&weights, b"GGUF").await.unwrap();
        let keys = keys();
        for refused in ["model.gguf.part.00000", "model.gguf.manifest.json"] {
            let endpoint = storage(move |request| {
                if request.contains(refused) {
                    answer("403 Forbidden", ACCESS_DENIED, None)
                } else {
                    answer("200 OK", "", None)
                }
            })
            .await;
            let region = "auto".to_string();
            let upload =
                seed_file_to_s3_with_credentials(&weights, MODEL, endpoint, region, Some(&keys));
            assert_eq!(
                format!("{:#}", upload.await.unwrap_err()),
                format!(
                    "S3 PutObject failed for s3://weights/qwen/{refused}: \
                     403 Forbidden, AccessDenied: No."
                )
            );
        }
        tokio::fs::remove_file(&weights).await.unwrap();
    }

    #[test]
    fn parses_valid_s3_uris_and_rejects_malformed_inputs() {
        let (b, k) = parse_s3_uri("s3://r2-weights/models/Qwen3-Coder-30B-Q4_K_M.gguf").unwrap();
        assert_eq!(b, "r2-weights");
        assert_eq!(k, "models/Qwen3-Coder-30B-Q4_K_M.gguf");

        assert!(parse_s3_uri("https://example.com/model.gguf").is_err());
        assert!(parse_s3_uri("s3://bucket-only").is_err());
        assert!(parse_s3_uri("s3:///missing-bucket").is_err());
    }

    #[tokio::test]
    async fn packs_and_unpacks_model_directory_tar_and_rejects_unsafe_tar_members() {
        assert!(is_safe_tar_member_path("./config.json"));
        assert!(is_safe_tar_member_path("weights/model-00001.safetensors"));
        assert!(!is_safe_tar_member_path("../escape.txt"));
        assert!(!is_safe_tar_member_path("./sub/../../escape.txt"));
        assert!(!is_safe_tar_member_path("/etc/passwd"));

        let tmp = std::env::temp_dir().join(format!("ngpu-tar-sync-test-{}", Uuid::new_v4()));
        let src_dir = tmp.join("mlx-model-src");
        tokio::fs::create_dir_all(src_dir.join("sub"))
            .await
            .unwrap();
        tokio::fs::write(src_dir.join("config.json"), br#"{"model_type":"qwen3"}"#)
            .await
            .unwrap();
        tokio::fs::write(src_dir.join("sub/weights.safetensors"), b"TENSOR_BYTES_42")
            .await
            .unwrap();

        let tar_file = tmp.join("bundle.tar");
        pack_directory_to_tar(&src_dir, &tar_file).await.unwrap();
        let tar_len = tokio::fs::metadata(&tar_file).await.unwrap().len();
        assert!(tar_len > 0);

        let unpacked = tmp.join("unpacked.dir");
        unpack_tar_to_directory(&tar_file, &unpacked, tar_len)
            .await
            .unwrap();
        assert_eq!(
            tokio::fs::read_to_string(unpacked.join("config.json"))
                .await
                .unwrap(),
            r#"{"model_type":"qwen3"}"#
        );
        assert_eq!(
            tokio::fs::read(unpacked.join("sub/weights.safetensors"))
                .await
                .unwrap(),
            b"TENSOR_BYTES_42"
        );
        assert_eq!(
            tokio::fs::read_to_string(unpacked.join(".ngpu_manifest_bytes"))
                .await
                .unwrap()
                .trim(),
            tar_len.to_string()
        );

        #[cfg(unix)]
        {
            let bad_src = tmp.join("bad-src");
            tokio::fs::create_dir_all(&bad_src).await.unwrap();
            std::os::unix::fs::symlink("/etc/hosts", bad_src.join("evil_link")).unwrap();
            let bad_tar = tmp.join("bad.tar");
            pack_directory_to_tar(&bad_src, &bad_tar).await.unwrap();
            assert!(
                unpack_tar_to_directory(&bad_tar, &tmp.join("bad-out"), 100)
                    .await
                    .is_err(),
                "expected symlink entry inside tar archive to be rejected"
            );
        }

        let _ = tokio::fs::remove_dir_all(&tmp).await;
    }

    #[tokio::test]
    async fn fetches_missing_local_overflow_shards_from_authenticated_gateway_endpoint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut tcp, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = tcp.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let has_auth = req
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case("x-cluster-token: sec-tok-99"));

                let resp = if !has_auth {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else if first_line.starts_with(
                    "GET /internal/s3-overflow/inference-weights/model.gguf.part.00016 ",
                ) {
                    let payload = "REMOTE_OVERFLOW_SHARD_DATA";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = tcp.write_all(resp.as_bytes()).await;
            }
        });

        let http = reqwest::Client::new();
        let absent_dir = std::env::temp_dir().join(format!("ngpu-absent-{}", Uuid::new_v4()));

        // 1. Wrong token -> fails on 401
        let unauth_err = fetch_overflow_shard_bytes(
            &http,
            Some(&absent_dir),
            "inference-weights",
            "model.gguf.part.00016",
            Some(&OverflowFetchConfig {
                gateway_control_url: Some(format!("http://{addr}")),
                cluster_token: Some("wrong-tok".to_string()),
            }),
        )
        .await;
        assert!(unauth_err.is_err());

        // 2. Valid token -> streams shard over HTTP
        let ok_bytes = fetch_overflow_shard_bytes(
            &http,
            Some(&absent_dir),
            "inference-weights",
            "model.gguf.part.00016",
            Some(&OverflowFetchConfig {
                gateway_control_url: Some(format!("http://{addr}")),
                cluster_token: Some("sec-tok-99".to_string()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(ok_bytes.as_ref(), b"REMOTE_OVERFLOW_SHARD_DATA");

        srv.abort();
    }
}
