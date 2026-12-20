use anyhow::{Context, Result};
use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_credential_types::Credentials;
use aws_smithy_http_client::{
    Builder as HttpClientBuilder,
    tls::{self, rustls_provider::CryptoMode},
};
use neargpu_protocol::ProviderRuntimeCredentials;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct AwsEndpointOptions {
    pub endpoint_url: Option<String>,
    pub region: String,
    pub ca_bundle_path: Option<String>,
}

impl AwsEndpointOptions {
    pub fn is_local_emulator(&self) -> bool {
        self.endpoint_url
            .as_deref()
            .is_some_and(|u| u.contains("127.0.0.1") || u.contains("localhost"))
    }
}

pub async fn build_aws_sdk_config(opts: &AwsEndpointOptions) -> Result<SdkConfig> {
    build_aws_sdk_config_with_credentials(opts, None).await
}

pub async fn build_aws_sdk_config_with_credentials(
    opts: &AwsEndpointOptions,
    runtime_creds: Option<&ProviderRuntimeCredentials>,
) -> Result<SdkConfig> {
    let ca_path = opts
        .ca_bundle_path
        .clone()
        .or_else(|| std::env::var("AWS_CA_BUNDLE").ok())
        .or_else(|| {
            let local_default = ".data/aws-emulator/9297/ca.pem";
            if Path::new(local_default).exists() {
                Some(local_default.to_string())
            } else {
                None
            }
        });

    let mut loader =
        aws_config::defaults(BehaviorVersion::latest()).region(Region::new(opts.region.clone()));

    if let Some(ref endpoint) = opts.endpoint_url {
        loader = loader.endpoint_url(endpoint.clone());
    }

    if let Some(ref pem_file) = ca_path {
        if Path::new(pem_file).exists() {
            let pem_bytes = std::fs::read(pem_file)
                .with_context(|| format!("failed reading AWS CA bundle at {pem_file}"))?;
            let trust_store = tls::TrustStore::default().with_pem_certificate(pem_bytes.as_slice());
            let tls_ctx = tls::TlsContext::builder()
                .with_trust_store(trust_store)
                .build()
                .context("failed building custom rustls TlsContext")?;
            let http_client = HttpClientBuilder::new()
                .tls_provider(tls::Provider::Rustls(CryptoMode::Ring))
                .tls_context(tls_ctx)
                .build_https();
            loader = loader.http_client(http_client);
        }
    }

    // 1. Prefer explicit decrypted per-provider AWS/S3 credentials if supplied
    let explicit_aws =
        runtime_creds.and_then(
            |rc| match (&rc.aws_access_key_id, &rc.aws_secret_access_key) {
                (Some(k), Some(s)) => Some(Credentials::new(
                    k.clone(),
                    s.clone(),
                    rc.aws_session_token.clone(),
                    None,
                    "provider-runtime-aws",
                )),
                _ => match (&rc.s3_access_key_id, &rc.s3_secret_access_key) {
                    (Some(k), Some(s)) => Some(Credentials::new(
                        k.clone(),
                        s.clone(),
                        None,
                        None,
                        "provider-runtime-s3",
                    )),
                    _ => None,
                },
            },
        );

    if let Some(creds) = explicit_aws {
        loader = loader.credentials_provider(creds);
    } else if opts.is_local_emulator() && std::env::var("AWS_ACCESS_KEY_ID").is_err() {
        // 2. Fallback to `aws/aws-emulator` local credentials when targeting localhost
        let creds = build_emulator_or_fallback_credentials();
        loader = loader.credentials_provider(creds);
    }

    Ok(loader.load().await)
}

fn build_emulator_or_fallback_credentials() -> Credentials {
    let creds_file = Path::new(".data/aws-emulator/9297/emulator_credentials");
    if let Ok(raw) = std::fs::read_to_string(creds_file) {
        let mut key_id = None;
        let mut secret = None;
        let mut token = None;
        for line in raw.lines() {
            let trimmed = line.trim();
            if let Some(v) = trimmed.strip_prefix("aws_access_key_id") {
                key_id = v.split('=').nth(1).map(|s| s.trim().to_string());
            } else if let Some(v) = trimmed.strip_prefix("aws_secret_access_key") {
                secret = v.split('=').nth(1).map(|s| s.trim().to_string());
            } else if let Some(v) = trimmed.strip_prefix("aws_session_token") {
                token = v.split('=').nth(1).map(|s| s.trim().to_string());
            }
        }
        if let (Some(k), Some(s)) = (key_id, secret) {
            return Credentials::new(k, s, token, None, "aws-emulator-file");
        }
    }
    Credentials::new(
        "AKIAEMULATORLOCAL000",
        "emulator-local-secret-key",
        None,
        None,
        "emulator-fallback",
    )
}

pub async fn build_s3_client(opts: &AwsEndpointOptions) -> Result<aws_sdk_s3::Client> {
    build_s3_client_with_credentials(opts, None).await
}

pub async fn build_s3_client_with_credentials(
    opts: &AwsEndpointOptions,
    runtime_creds: Option<&ProviderRuntimeCredentials>,
) -> Result<aws_sdk_s3::Client> {
    let sdk_cfg = build_aws_sdk_config_with_credentials(opts, runtime_creds).await?;
    let s3_cfg = aws_sdk_s3::config::Builder::from(&sdk_cfg)
        .force_path_style(true)
        .request_checksum_calculation(aws_sdk_s3::config::RequestChecksumCalculation::WhenRequired)
        .response_checksum_validation(aws_sdk_s3::config::ResponseChecksumValidation::WhenRequired)
        .build();
    Ok(aws_sdk_s3::Client::from_conf(s3_cfg))
}

pub async fn build_ec2_client(opts: &AwsEndpointOptions) -> Result<aws_sdk_ec2::Client> {
    build_ec2_client_with_credentials(opts, None).await
}

pub async fn build_ec2_client_with_credentials(
    opts: &AwsEndpointOptions,
    runtime_creds: Option<&ProviderRuntimeCredentials>,
) -> Result<aws_sdk_ec2::Client> {
    let sdk_cfg = build_aws_sdk_config_with_credentials(opts, runtime_creds).await?;
    Ok(aws_sdk_ec2::Client::new(&sdk_cfg))
}
