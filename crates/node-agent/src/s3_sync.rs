use anyhow::{Context, Result, anyhow};
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use neargpu_protocol::ProviderRuntimeCredentials;
use neargpu_provisioner::aws_client::{
    AwsEndpointOptions, build_s3_client_with_credentials,
};
use serde::{Deserialize, Serialize};
use std::{
    io::SeekFrom,
    path::{Path, PathBuf},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tracing::info;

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
    let client = build_s3_client_with_credentials(&aws_opts, runtime_s3_creds).await?;

    let _ = client.create_bucket().bucket(&bucket).send().await;

    let total_bytes = tokio::fs::metadata(local_path)
        .await
        .with_context(|| format!("missing local model file {}", local_path.display()))?
        .len();

    let manifest_key = manifest_key_for(&key);
    if let Ok(existing_obj) = client
        .get_object()
        .bucket(&bucket)
        .key(&manifest_key)
        .send()
        .await
    {
        if let Ok(raw) = existing_obj.body.collect().await {
            if let Ok(m) = serde_json::from_slice::<ShardedWeightManifest>(&raw.into_bytes()) {
                if m.total_bytes == total_bytes {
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
        }
    }

    let shard_count = total_bytes.div_ceil(SHARD_SIZE_BYTES);
    let s3_shard_count = if is_local_emu {
        shard_count.min(LOCAL_EMULATOR_MAX_S3_SHARDS)
    } else {
        shard_count
    };

    let overflow_dir = if s3_shard_count < shard_count {
        let dir = std::env::current_dir()?.join(".data/s3-overflow").join(&bucket);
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
        concurrency = S3_CONCURRENCY,
        "uploading sharded model weights"
    );

    let path_buf = local_path.to_path_buf();
    let bucket_ref = &bucket;
    let key_ref = &key;
    let client_ref = &client;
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
                    client_ref
                        .put_object()
                        .bucket(bucket_ref)
                        .key(&shard_key)
                        .body(ByteStream::from(Bytes::from(buf)))
                        .send()
                        .await
                        .map_err(|e| anyhow!("S3 PutObject failed on shard {idx}: {e:?}"))?;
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
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    client
        .put_object()
        .bucket(&bucket)
        .key(&manifest_key)
        .body(ByteStream::from(Bytes::from(manifest_bytes)))
        .send()
        .await
        .map_err(|e| anyhow!("S3 PutObject manifest failed: {e:?}"))?;

    info!(
        s3_uri = %s3_uri,
        s3_shards = s3_shard_count,
        total_shards = shard_count,
        "successfully seeded model weights & manifest to S3"
    );
    Ok(())
}

pub async fn ensure_weights_from_s3(
    s3_uri: &str,
    endpoint_url: Option<String>,
    region: String,
    runtime_s3_creds: Option<&ProviderRuntimeCredentials>,
    cache_dir: &Path,
) -> Result<PathBuf> {
    let (bucket, key) = parse_s3_uri(s3_uri)?;
    let client = build_s3_client_with_credentials(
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

    let manifest_key = manifest_key_for(&key);
    let manifest_obj = client
        .get_object()
        .bucket(&bucket)
        .key(&manifest_key)
        .send()
        .await
        .map_err(|e| anyhow!("S3 GetObject manifest failed for {s3_uri}: {e:?}"))?;
    let manifest_raw = manifest_obj.body.collect().await?.into_bytes();
    let manifest: ShardedWeightManifest = serde_json::from_slice(&manifest_raw)?;

    if let Ok(meta) = tokio::fs::metadata(&local_file).await {
        if meta.len() == manifest.total_bytes {
            info!(
                s3_uri = %s3_uri,
                local = %local_file.display(),
                bytes = manifest.total_bytes,
                "verified sharded manifest hit in worker weight cache"
            );
            return Ok(local_file);
        }
    }

    info!(
        s3_uri = %s3_uri,
        bytes = manifest.total_bytes,
        s3_shards = manifest.s3_shard_count,
        total_shards = manifest.shard_count,
        concurrency = S3_CONCURRENCY,
        "streaming sharded model weights concurrently from S3"
    );

    let tmp_file = target_dir.join(format!("{safe_key}.part"));
    {
        let prealloc = tokio::fs::File::create(&tmp_file).await?;
        prealloc.set_len(manifest.total_bytes).await?;
    }

    let bucket_ref = &bucket;
    let key_ref = &key;
    let client_ref = &client;
    let tmp_ref = &tmp_file;
    let shard_sz = manifest.shard_size_bytes;
    let s3_limit = manifest.s3_shard_count;
    let ov_dir = manifest.overflow_dir.as_ref().map(PathBuf::from);
    let ov_ref = ov_dir.as_deref();

    let results: Vec<Result<()>> = stream::iter(0..manifest.shard_count)
        .map(|idx| async move {
            let shard_key = shard_key_for(key_ref, idx);
            let data: Bytes = if idx < s3_limit {
                let obj = client_ref
                    .get_object()
                    .bucket(bucket_ref)
                    .key(&shard_key)
                    .send()
                    .await
                    .map_err(|e| anyhow!("S3 GetObject failed for {shard_key}: {e:?}"))?;
                obj.body.collect().await?.into_bytes()
            } else {
                let dir = ov_ref.ok_or_else(|| {
                    anyhow!("manifest missing overflow_dir for shard {idx}")
                })?;
                let safe_shard = shard_key.replace('/', "__");
                Bytes::from(tokio::fs::read(dir.join(safe_shard)).await?)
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
    let client = build_s3_client_with_credentials(
        &AwsEndpointOptions {
            endpoint_url,
            region,
            ca_bundle_path: None,
        },
        runtime_s3_creds,
    )
    .await?;

    let obj = client
        .get_object()
        .bucket(&bucket)
        .key(&key)
        .send()
        .await
        .map_err(|e| anyhow!("S3 GetObject failed for {s3_uri}: {e:?}"))?;
    let bytes = obj.body.collect().await?.into_bytes();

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

    #[test]
    fn parses_valid_s3_uris_and_rejects_malformed_inputs() {
        let (b, k) =
            parse_s3_uri("s3://r2-weights/models/Qwen3-Coder-30B-Q4_K_M.gguf").unwrap();
        assert_eq!(b, "r2-weights");
        assert_eq!(k, "models/Qwen3-Coder-30B-Q4_K_M.gguf");

        assert!(parse_s3_uri("https://example.com/model.gguf").is_err());
        assert!(parse_s3_uri("s3://bucket-only").is_err());
        assert!(parse_s3_uri("s3:///missing-bucket").is_err());
    }
}
