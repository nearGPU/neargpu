use crate::{
    CALL_LIMIT, aws_keys,
    spawn_error::{describe, without_secrets},
};
use anyhow::{Context, Result};
use aws_config::{BehaviorVersion, Region, SdkConfig};
use aws_credential_types::Credentials;
use aws_sdk_ec2::config::timeout::TimeoutConfig;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_smithy_http_client::{
    Builder as HttpClientBuilder,
    tls::{self, rustls_provider::CryptoMode},
};
use http::Uri;
use neargpu_protocol::ProviderRuntimeCredentials;
use std::{net::IpAddr, path::Path};

#[derive(Debug, Clone)]
pub struct AwsEndpointOptions {
    pub endpoint_url: Option<String>,
    pub region: String,
    pub ca_bundle_path: Option<String>,
}

impl AwsEndpointOptions {
    /// Whether the endpoint is on this machine, as only the AWS emulator is. Without an endpoint, the
    /// SDK takes the one in the environment, so that one counts then.
    pub fn is_local_emulator(&self) -> bool {
        let endpoint = self
            .endpoint_url
            .clone()
            .or_else(|| std::env::var("AWS_ENDPOINT_URL").ok());
        // With the SDK's own parser, this is the host that the SDK connects to. Another parser can
        // find a different one in the same address.
        let Some(uri) = endpoint.and_then(|endpoint| endpoint.parse::<Uri>().ok()) else {
            return false;
        };
        let host = uri.host().unwrap_or_default();
        let ip = host.trim_start_matches('[').trim_end_matches(']');
        host.eq_ignore_ascii_case("localhost")
            || ip.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }
}

/// The provider's keys for AWS itself.
fn aws_login(creds: Option<&ProviderRuntimeCredentials>) -> Option<Credentials> {
    let creds = creds?;
    Some(Credentials::new(
        creds.aws_access_key_id.clone()?,
        creds.aws_secret_access_key.clone()?,
        creds.aws_session_token.clone(),
        None,
        "provider-runtime-aws",
    ))
}

/// The provider's keys for its S3-compatible storage. That storage often belongs to another company,
/// so these keys must not sign calls to any other service.
fn storage_login(creds: Option<&ProviderRuntimeCredentials>) -> Option<Credentials> {
    let creds = creds?;
    Some(Credentials::new(
        creds.s3_access_key_id.clone()?,
        creds.s3_secret_access_key.clone()?,
        None,
        None,
        "provider-runtime-s3",
    ))
}

/// Without a `login`, calls are signed with the AWS credentials of the environment. For the emulator, its
/// own keys take their place unless `AWS_ACCESS_KEY_ID` is set.
///
/// The emulator's keys and its certificate come from files in the current folder, and that can be
/// anybody's. So neither of them counts for another endpoint.
async fn build_aws_sdk_config(
    opts: &AwsEndpointOptions,
    login: Option<Credentials>,
) -> Result<SdkConfig> {
    let ca_path = opts
        .ca_bundle_path
        .clone()
        .or_else(|| std::env::var("AWS_CA_BUNDLE").ok())
        .or_else(|| {
            opts.is_local_emulator()
                .then(|| ".data/aws-emulator/9297/ca.pem".to_string())
        });

    let mut loader =
        aws_config::defaults(BehaviorVersion::latest()).region(Region::new(opts.region.clone()));

    if let Some(ref endpoint) = opts.endpoint_url {
        loader = loader.endpoint_url(endpoint.clone());
    }

    if let Some(ref pem_file) = ca_path
        && Path::new(pem_file).exists()
    {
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

    if let Some(creds) = login {
        loader = loader.credentials_provider(creds);
    } else if opts.is_local_emulator() && std::env::var("AWS_ACCESS_KEY_ID").is_err() {
        loader = loader.credentials_provider(build_emulator_or_fallback_credentials());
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
    let login = aws_login(runtime_creds).or_else(|| storage_login(runtime_creds));
    let sdk_cfg = build_aws_sdk_config(opts, login).await?;
    let s3_cfg = aws_sdk_s3::config::Builder::from(&sdk_cfg)
        .force_path_style(true)
        .request_checksum_calculation(aws_sdk_s3::config::RequestChecksumCalculation::WhenRequired)
        .response_checksum_validation(aws_sdk_s3::config::ResponseChecksumValidation::WhenRequired)
        .build();
    Ok(aws_sdk_s3::Client::from_conf(s3_cfg))
}

/// Every key that can sign the calls of an S3 client, if it was built with these credentials.
fn s3_keys(runtime_creds: Option<&ProviderRuntimeCredentials>) -> Vec<String> {
    let storage = runtime_creds
        .into_iter()
        .flat_map(|creds| [&creds.s3_access_key_id, &creds.s3_secret_access_key]);
    let environment = [
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
    ]
    .into_iter()
    .filter_map(|name| std::env::var(name).ok());
    let mut keys = aws_keys(runtime_creds);
    keys.extend(storage.flatten().cloned());
    keys.extend(environment);
    keys
}

/// Why a call to an S3-compatible storage has failed, in one line: the status, the error code and the
/// message of its answer, or why there was none. `runtime_creds` are those that the client was built with.
///
/// Nothing else of an answer is repeated. Amazon S3 adds the ID of a key that it doesn't know, and at a
/// wrong address the answer can be a whole web page. A code or a message with a key in it is left out.
pub fn explain_s3_error<E>(
    err: SdkError<E>,
    runtime_creds: Option<&ProviderRuntimeCredentials>,
) -> String
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    let keys = s3_keys(runtime_creds);
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let clean = |text: &str| without_secrets(text, &keys);
    let status = err.raw_response().map(|answer| answer.status().as_u16());
    let Some(status @ 300..) = status else {
        return clean(&format!("{:#}", anyhow::Error::from(err))).unwrap_or_default();
    };
    let mut explanation = describe(status);
    if let Some(code) = err.code().and_then(clean) {
        explanation += &format!(", {code}");
    }
    if let Some(message) = err.message().and_then(clean) {
        explanation += &format!(": {message}");
    }
    explanation
}

pub async fn build_ec2_client(opts: &AwsEndpointOptions) -> Result<aws_sdk_ec2::Client> {
    build_ec2_client_with_credentials(opts, None).await
}

pub async fn build_ec2_client_with_credentials(
    opts: &AwsEndpointOptions,
    runtime_creds: Option<&ProviderRuntimeCredentials>,
) -> Result<aws_sdk_ec2::Client> {
    let sdk_cfg = build_aws_sdk_config(opts, aws_login(runtime_creds)).await?;
    // By itself, the SDK limits only the time it takes to connect. This covers its retries as well.
    let limit = TimeoutConfig::builder()
        .operation_timeout(CALL_LIMIT)
        .build();
    let ec2_cfg = aws_sdk_ec2::config::Builder::from(&sdk_cfg)
        .timeout_config(limit)
        .build();
    Ok(aws_sdk_ec2::Client::from_conf(ec2_cfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ComputeProvider, InstanceHandle, aws_ec2::AwsEc2Provider, test_server::ApiStandIn,
    };
    use neargpu_protocol::ProviderKind;

    const AWS_KEY: &str = "AKIAPROVIDERAWSKEY00";
    const STORAGE_KEY: &str = "provider-storage-key";
    const GATEWAY_KEY: &str = "AKIAGATEWAYROLE00000";

    fn storage_keys_only() -> ProviderRuntimeCredentials {
        ProviderRuntimeCredentials {
            s3_access_key_id: Some(STORAGE_KEY.to_string()),
            s3_secret_access_key: Some("storage-secret".to_string()),
            ..Default::default()
        }
    }

    fn both_kinds_of_keys() -> ProviderRuntimeCredentials {
        ProviderRuntimeCredentials {
            aws_access_key_id: Some(AWS_KEY.to_string()),
            aws_secret_access_key: Some("aws-secret".to_string()),
            ..storage_keys_only()
        }
    }

    /// Runs a test again with these variables in its environment. The SDK reads that of its process, so
    /// the test gets one of its own.
    async fn run_again_with(variables: [(&str, &str); 2], test: &str) {
        let run = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("aws_client::tests::{test}")])
            .envs(variables)
            .output()
            .await
            .unwrap();
        let report = String::from_utf8_lossy(&run.stdout);
        assert!(report.contains("1 passed"), "{report}");
    }

    async fn run_again_with_keys(test: &str) {
        let keys = [
            ("AWS_ACCESS_KEY_ID", GATEWAY_KEY),
            ("AWS_SECRET_ACCESS_KEY", "gateway-secret"),
        ];
        run_again_with(keys, test).await;
    }

    fn is_local_emulator(address: Option<&str>) -> bool {
        let opts = AwsEndpointOptions {
            endpoint_url: address.map(str::to_string),
            region: "us-east-1".to_string(),
            ca_bundle_path: None,
        };
        opts.is_local_emulator()
    }

    #[test]
    fn the_emulator_is_on_this_machine() {
        for address in [
            "https://127.0.0.1:9297",
            "http://127.0.0.2",
            "https://localhost:9297/",
            "https://LocalHost",
            "https://[::1]:9297",
        ] {
            assert!(is_local_emulator(Some(address)), "{address}");
        }
        for address in [
            "https://localhost.example.com",
            "https://127.0.0.1.example.com:9297",
            "https://127.0.0.1@example.com",
            "https://example.com/localhost?at=127.0.0.1",
            "https://10.0.0.5:9297",
            // 127.0.0.1 for some parsers, and 177.0.0.1 or an unknown name when the SDK connects
            "https://0177.0.0.1:9297",
            "https://127.0.0.1.:9297",
            "",
        ] {
            assert!(!is_local_emulator(Some(address)), "{address}");
        }
    }

    #[tokio::test]
    async fn without_an_address_the_one_in_the_environment_counts() {
        // The SDK then takes it from there by itself
        const ADDRESS: &str = "https://127.0.0.1:9297";
        if std::env::var("AWS_ENDPOINT_URL").as_deref() == Ok(ADDRESS) {
            assert!(is_local_emulator(None));
            assert!(!is_local_emulator(Some("https://example.com")));
            return;
        }
        let variables = [("AWS_ENDPOINT_URL", ADDRESS), ("AWS_REGION", "us-east-1")];
        let this = "without_an_address_the_one_in_the_environment_counts";
        run_again_with(variables, this).await;
    }

    /// The ID of the key that a request is signed with.
    fn signer(request: &str) -> String {
        let (_, credential) = request.split_once("Credential=").expect("not signed");
        credential.split('/').next().unwrap().to_string()
    }

    async fn ec2_signer(creds: &ProviderRuntimeCredentials) -> String {
        let mut api = ApiStandIn::answering("400 Bad Request", "").await;
        let region = "us-east-1".to_string();
        let provider =
            AwsEc2Provider::new_with_credentials(Some(api.url.clone()), region, Some(creds))
                .await
                .unwrap();
        let machine = InstanceHandle {
            provider_kind: ProviderKind::AwsEc2,
            instance_id: "i-0123456789abcdef0".to_string(),
        };
        let _ = provider.terminate(&machine).await;
        signer(&api.next_request().await)
    }

    #[tokio::test]
    async fn ec2_uses_the_aws_keys_of_the_provider() {
        assert_eq!(ec2_signer(&both_kinds_of_keys()).await, AWS_KEY);
    }

    #[tokio::test]
    async fn ec2_on_the_emulator_uses_the_emulators_keys_next_to_storage_keys() {
        // Keys in the environment come first, also when these tests run
        let expected = std::env::var("AWS_ACCESS_KEY_ID")
            .unwrap_or_else(|_| "AKIAEMULATORLOCAL000".to_string());
        assert_eq!(ec2_signer(&storage_keys_only()).await, expected);
    }

    #[tokio::test]
    async fn ec2_uses_the_gateways_own_login_next_to_storage_keys() {
        if std::env::var("AWS_ACCESS_KEY_ID").as_deref() == Ok(GATEWAY_KEY) {
            assert_eq!(ec2_signer(&storage_keys_only()).await, GATEWAY_KEY);
            return;
        }
        run_again_with_keys("ec2_uses_the_gateways_own_login_next_to_storage_keys").await;
    }

    async fn s3_at(url: &str, creds: Option<&ProviderRuntimeCredentials>) -> aws_sdk_s3::Client {
        let opts = AwsEndpointOptions {
            endpoint_url: Some(url.to_string()),
            region: "auto".to_string(),
            ca_bundle_path: None,
        };
        build_s3_client_with_credentials(&opts, creds)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn s3_still_uses_storage_keys() {
        let mut api = ApiStandIn::answering("400 Bad Request", "").await;
        let s3 = s3_at(&api.url, Some(&storage_keys_only())).await;
        let _ = s3.head_object().bucket("weights").key("model").send().await;
        assert_eq!(signer(&api.next_request().await), STORAGE_KEY);
    }

    /// How a download and an upload that fail at this address are explained.
    async fn explained(url: &str, creds: Option<&ProviderRuntimeCredentials>) -> [String; 2] {
        let s3 = s3_at(url, creds).await;
        let download = s3.get_object().bucket("weights").key("model").send().await;
        let upload = s3.put_object().bucket("weights").key("model").send().await;
        [
            explain_s3_error(download.unwrap_err(), creds),
            explain_s3_error(upload.unwrap_err(), creds),
        ]
    }

    /// The answer of an S3-compatible storage that refuses a call.
    fn refusal(code: &str, message: &str, more: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>{code}</Code>\
             <Message>{message}</Message>{more}<RequestId>R1</RequestId></Error>"
        )
    }

    #[tokio::test]
    async fn a_refusal_by_the_storage_is_explained_without_the_rest_of_its_answer() {
        let key_id = format!("<AWSAccessKeyId>{STORAGE_KEY}</AWSAccessKeyId>");
        let unknown = "The AWS Access Key Id you provided does not exist in our records.";
        let page = format!("<!DOCTYPE html><html>{}</html>", "Sorry. ".repeat(3000));
        let left_out = "the message is left out because it repeats a secret";
        for (status, answer, expected) in [
            (
                "403 Forbidden",
                refusal("AccessDenied", "Access Denied", ""),
                "403 Forbidden, AccessDenied: Access Denied",
            ),
            (
                "403 Forbidden",
                refusal("InvalidAccessKeyId", unknown, &key_id),
                &format!("403 Forbidden, InvalidAccessKeyId: {unknown}"),
            ),
            (
                "403 Forbidden",
                refusal("SignatureDoesNotMatch", "Check your key.", &key_id),
                "403 Forbidden, SignatureDoesNotMatch: Check your key.",
            ),
            (
                "404 Not Found",
                refusal("NoSuchKey", "The key does not exist.", ""),
                "404 Not Found, NoSuchKey: The key does not exist.",
            ),
            (
                "404 Not Found",
                refusal("NoSuchBucket", "The bucket does not exist.", ""),
                "404 Not Found, NoSuchBucket: The bucket does not exist.",
            ),
            (
                "301 Moved Permanently",
                refusal("PermanentRedirect", "Use another endpoint.", ""),
                "301 Moved Permanently, PermanentRedirect: Use another endpoint.",
            ),
            // Some storages name the key in the message itself
            (
                "403 Forbidden",
                refusal(
                    "InvalidAccessKeyId",
                    &format!("The key '{STORAGE_KEY}' is not valid"),
                    "",
                ),
                &format!("403 Forbidden, InvalidAccessKeyId: {left_out}"),
            ),
            ("403 Forbidden", page, "403 Forbidden"),
            ("403 Forbidden", String::new(), "403 Forbidden"),
        ] {
            let api = ApiStandIn::answering(status, &answer).await;
            let explained = explained(&api.url, Some(&storage_keys_only())).await;
            assert_eq!(explained, [expected; 2]);
        }
    }

    #[tokio::test]
    async fn a_storage_that_cannot_be_reached_is_explained_too() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let nobody = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        for explained in explained(&nobody, Some(&storage_keys_only())).await {
            assert!(explained.contains("Connection refused"), "{explained}");
        }
    }

    #[tokio::test]
    async fn an_explanation_does_not_repeat_a_key_from_the_environment_either() {
        if std::env::var("AWS_ACCESS_KEY_ID").as_deref() == Ok(GATEWAY_KEY) {
            let message = format!("The key '{GATEWAY_KEY}' is not valid");
            let answer = refusal("InvalidAccessKeyId", &message, "");
            let api = ApiStandIn::answering("403 Forbidden", &answer).await;
            for explained in explained(&api.url, None).await {
                assert!(explained.contains("InvalidAccessKeyId"), "{explained}");
                assert!(!explained.contains(GATEWAY_KEY), "{explained}");
            }
            return;
        }
        run_again_with_keys("an_explanation_does_not_repeat_a_key_from_the_environment_either")
            .await;
    }
}
