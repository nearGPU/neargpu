//! Why a provider has not created a machine.
//!
//! What the provider says about it helps the operator. But it can be about the account, and it can
//! repeat the order, which holds storage keys and tokens. So clients only get the status, and each
//! message is searched for secrets before anything else is done with it.

use crate::{CALL_LIMIT, LONGEST_ANSWER, read_body};
use anyhow::Context;
use reqwest::{RequestBuilder, Response, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{collections::HashSet, fmt};

/// How many bytes of a refusal are read. An explanation needs far less.
const LONGEST_REFUSAL: usize = 64 * 1024;

/// So many characters in a row are enough to recognize a secret of which the rest is missing.
const RECOGNIZABLE: usize = 12;

/// The longest run of characters without a space that stays in a message. The name of a role at AWS can
/// be nearly as long. An encoded order is much longer.
const LONGEST_NAME: usize = 100;

const LONGEST_MESSAGE: usize = 500;

/// What a failed create call says about further ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnFailure {
    /// The provider refuses this instance type and may accept another one. There is no machine.
    InstanceTypeRefused,
    /// The provider refuses every order for now, for example because the credit is used up. There is
    /// no machine.
    EveryOrderRefused,
    /// There is no clear answer, so there may be a machine.
    NoClearAnswer,
}

impl SpawnFailure {
    /// Goes by the status and not by the text, because the providers don't document their texts.
    pub(crate) fn from_status(status: u16) -> Self {
        match status {
            401 | 402 | 429 => Self::EveryOrderRefused,
            400..=499 => Self::InstanceTypeRefused,
            _ => Self::NoClearAnswer,
        }
    }
}

/// Why a provider has not created a machine.
///
/// `{}` prints the summary alone, and `{:#}` adds the message. So `{}` is for clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnError {
    pub failure: SpawnFailure,
    /// The status or the error code of the answer, or what has happened instead
    pub summary: String,
    /// What the provider says about it, on one line and without the secrets of the order. It can be
    /// about the account, so it is only for the operator.
    pub message: Option<String>,
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.summary)?;
        match &self.message {
            Some(message) if f.alternate() => write!(f, ": {message}"),
            _ => Ok(()),
        }
    }
}

impl std::error::Error for SpawnError {}

impl SpawnError {
    /// An order that could not even be made. Another type would not help.
    pub(crate) fn unsent(err: impl Into<anyhow::Error>) -> Self {
        Self {
            failure: SpawnFailure::NoClearAnswer,
            summary: "the order could not be made".to_string(),
            message: Some(format!("{:#}", err.into())),
        }
    }

    /// An order that has got no answer, or one that can't be read.
    pub(crate) fn unanswered(
        timed_out: bool,
        err: impl Into<anyhow::Error>,
        secrets: &[&str],
    ) -> Self {
        let summary = if timed_out {
            format!("no answer within {} seconds", CALL_LIMIT.as_secs())
        } else {
            "no clear answer".to_string()
        };
        Self {
            failure: SpawnFailure::NoClearAnswer,
            summary,
            message: without_secrets(&format!("{:#}", err.into()), secrets),
        }
    }
}

/// Sends an order, and reads what the provider says about the new machine. `secrets` are those that
/// the provider gets with it.
pub(crate) async fn send_order<T: DeserializeOwned>(
    order: RequestBuilder,
    secrets: &[&str],
) -> Result<T, SpawnError> {
    let unanswered = |err: reqwest::Error| SpawnError::unanswered(err.is_timeout(), err, secrets);
    let answer = order.send().await.map_err(unanswered)?;
    let status = answer.status();
    if status.is_success() {
        let body = read_body(answer, LONGEST_ANSWER)
            .await
            .map_err(unanswered)?;
        let machine = body
            .context("the answer is too long")
            .and_then(|body| serde_json::from_slice(&body).context("the answer cannot be read"));
        return machine.map_err(|err| SpawnError::unanswered(false, err, secrets));
    }
    let explanation = read_explanation(answer).await;
    Err(SpawnError {
        failure: SpawnFailure::from_status(status.as_u16()),
        summary: describe(status.as_u16()),
        message: explanation.and_then(|text| without_secrets(&text, secrets)),
    })
}

/// A status as text, such as `400 Bad Request`.
pub(crate) fn describe(status: u16) -> String {
    let known = StatusCode::from_u16(status).ok();
    match known.and_then(|status| status.canonical_reason()) {
        Some(reason) => format!("{status} {reason}"),
        None => status.to_string(),
    }
}

/// The text of a refusal, if the provider's answer can be read to its end.
async fn read_explanation(answer: Response) -> Option<String> {
    let body = read_body(answer, LONGEST_REFUSAL).await.ok()??;
    let body = serde_json::from_slice(&body).ok()?;
    let mut texts = Vec::new();
    find_texts(&body, &mut texts);
    texts.retain(|text| !text.trim().is_empty());
    Some(texts.join("; "))
}

/// RunPod explains a refusal in `detail` and in a list of texts called `errors`, Akash and OpenStack in
/// `message`, and Prime Intellect in `details`. Some of these fields are inside of others.
fn find_texts<'a>(value: &'a Value, texts: &mut Vec<&'a str>) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                match (name.as_str(), value) {
                    ("detail" | "details" | "message", Value::String(text)) => texts.push(text),
                    ("errors", Value::Array(errors)) => {
                        texts.extend(errors.iter().filter_map(Value::as_str));
                        find_texts(value, texts);
                    }
                    _ => find_texts(value, texts),
                }
            }
        }
        Value::Array(values) => values.iter().for_each(|value| find_texts(value, texts)),
        _ => {}
    }
}

/// Makes one short line of a text from outside, or nothing if it is blank. A text that repeats a secret
/// is left out as a whole, because the secret can come back escaped or in pieces.
pub(crate) fn without_secrets(text: &str, secrets: &[&str]) -> Option<String> {
    if gives_away(text, secrets) {
        return Some("the message is left out because it repeats a secret".to_string());
    }
    // Before the line breaks are gone, because an encoded order can have some
    let names = text.split(' ').map(|name| {
        let encoded = name.chars().count() > LONGEST_NAME;
        if encoded { "[…]" } else { name }
    });
    let text = names.collect::<Vec<_>>().join(" ");
    let words = text.split(|c: char| c.is_whitespace() || c.is_control());
    let words: Vec<&str> = words.filter(|word| !word.is_empty()).collect();
    let line = words.join(" ").chars().take(LONGEST_MESSAGE).collect();
    (!words.is_empty()).then_some(line)
}

/// Whether the text has a secret in it, or a part of one that is long enough to recognize it.
fn gives_away(text: &str, secrets: &[&str]) -> bool {
    // Escaping and line breaks leave the letters and digits of a secret as they are
    let plain = |text: &str| -> String {
        let characters = text.chars();
        characters.filter(char::is_ascii_alphanumeric).collect()
    };
    let plain_text = plain(text);
    secrets
        .iter()
        .any(|secret| repeats(text, secret) || repeats(&plain_text, &plain(secret)))
}

fn repeats(text: &str, secret: &str) -> bool {
    let length = secret.len().min(RECOGNIZABLE);
    if length == 0 {
        return false;
    }
    let parts: HashSet<&[u8]> = secret.as_bytes().windows(length).collect();
    let mut windows = text.as_bytes().windows(length);
    windows.any(|part| parts.contains(part))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        aws_ec2::render_cloud_init_script,
        test_server::ApiStandIn,
        tests::{CLOUDS, LOGIN, cloud_at, sample_bootstrap, sample_request},
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use neargpu_protocol::ProviderKind;
    use serde_json::json;
    use std::time::Duration;
    use tokio::time::timeout;

    pub(crate) const LEFT_OUT: &str = "the message is left out because it repeats a secret";

    /// How a provider words a refusal with this explanation.
    fn refusal(kind: &ProviderKind, text: &str) -> String {
        let body = match kind {
            ProviderKind::AwsEc2 => {
                let text = text.replace('&', "&amp;").replace('<', "&lt;");
                return format!(
                    "<Response><Errors><Error><Code>NoLuck</Code><Message>{text}</Message></Error>\
                     </Errors><RequestID>request-1</RequestID></Response>"
                );
            }
            ProviderKind::Akash => json!({
                "error": "BadRequestError", "message": text, "code": "no_luck", "type": "client",
            }),
            ProviderKind::Openstack => json!({ "badRequest": { "code": 400, "message": text } }),
            ProviderKind::PrimeIntellect => {
                json!({ "errors": [{ "param": "gpuType", "details": text }] })
            }
            _ => json!({ "title": "Bad Request", "status": 400, "detail": text }),
        };
        body.to_string()
    }

    /// What the driver reports when the provider gives this answer to an order.
    async fn reported(kind: &ProviderKind, status: &str, body: &str) -> SpawnError {
        reported_at(kind, &ApiStandIn::answering(status, body).await).await
    }

    async fn reported_at(kind: &ProviderKind, api: &ApiStandIn) -> SpawnError {
        let (provider, _) = cloud_at(kind, &api.url).await;
        provider.spawn(&sample_request()).await.unwrap_err()
    }

    #[test]
    fn the_status_tells_whether_another_type_can_help() {
        use SpawnFailure::*;
        for (failure, statuses) in [
            (InstanceTypeRefused, vec![400, 403, 404, 409, 413, 422, 499]),
            (EveryOrderRefused, vec![401, 402, 429]),
            (NoClearAnswer, vec![0, 200, 304, 500, 502, 503, 599]),
        ] {
            for status in statuses {
                assert_eq!(SpawnFailure::from_status(status), failure, "{status}");
            }
        }
    }

    #[tokio::test]
    async fn every_driver_reports_how_the_provider_explains_a_refusal() {
        for kind in CLOUDS {
            for (status, failure) in [
                ("400 Bad Request", SpawnFailure::InstanceTypeRefused),
                ("402 Payment Required", SpawnFailure::EveryOrderRefused),
            ] {
                let error = reported(&kind, status, &refusal(&kind, "no capacity")).await;
                let summary = match kind {
                    ProviderKind::AwsEc2 => "NoLuck",
                    _ => status,
                };
                assert_eq!(error.to_string(), summary, "{kind:?}");
                assert_eq!(format!("{error:#}"), format!("{summary}: no capacity"));
                assert_eq!(error.failure, failure, "{kind:?}: {status}");
            }
        }
    }

    #[tokio::test]
    async fn without_an_explanation_every_driver_reports_the_status_alone() {
        let page = "<!DOCTYPE html><html><body>message: who are you?</body></html>";
        let blank = "<Response><Errors><Error><Code></Code><Message> </Message></Error></Errors>\
                     </Response>";
        for kind in CLOUDS {
            for body in [
                "",
                "{}",
                page,
                blank,
                r#"{"detail":{"code":7}}"#,
                r#"{"detail":"\r\n","errors":[""]}"#,
                r#"["message"]"#,
            ] {
                let error = reported(&kind, "403 Forbidden", body).await;
                assert_eq!(format!("{error:#}"), "403 Forbidden", "{kind:?}: {body}");
                assert_eq!(error.failure, SpawnFailure::InstanceTypeRefused);
            }
        }
    }

    #[tokio::test]
    async fn no_driver_takes_an_outage_for_a_refusal() {
        let outages = CLOUDS.map(|kind| {
            tokio::spawn(async move {
                let status = "503 Service Unavailable";
                let error = reported(&kind, status, &refusal(&kind, "be right back")).await;
                assert_eq!(error.failure, SpawnFailure::NoClearAnswer, "{kind:?}");
                assert_eq!(error.message.as_deref(), Some("be right back"), "{kind:?}");
            })
        });
        for outage in outages {
            outage.await.unwrap();
        }
    }

    #[tokio::test]
    async fn an_answer_that_cannot_be_read_is_not_clear() {
        for kind in CLOUDS {
            let without_id = match kind {
                ProviderKind::AwsEc2 => "<RunInstancesResponse/>",
                _ => r#"{"server":{},"data":{}}"#,
            };
            for body in ["Created!", without_id] {
                let error = reported(&kind, "200 OK", body).await;
                assert_eq!(error.failure, SpawnFailure::NoClearAnswer, "{kind:?}");
                assert_eq!(error.to_string(), "no clear answer", "{kind:?}: {body}");
                assert!(error.message.is_some(), "{kind:?}: {body}");
            }
        }
    }

    #[tokio::test]
    async fn no_driver_repeats_a_secret() {
        let worker = sample_bootstrap();
        let settings = serde_json::to_string(&worker).unwrap();
        let token = worker.cluster_token.as_ref().unwrap();
        let script = render_cloud_init_script("worker", &worker).unwrap();
        for kind in CLOUDS {
            let mut texts = vec![
                format!("WORKER_BOOTSTRAP_JSON={settings} is too long"),
                format!("Not allowed for {token}"),
                format!(
                    "Not allowed for {}",
                    worker.s3_access_key_id.as_ref().unwrap()
                ),
                format!(
                    "Not allowed for {}",
                    worker.s3_secret_access_key.as_ref().unwrap()
                ),
                format!("Not allowed for {}", worker.join_token),
                format!("Not allowed for {LOGIN}"),
            ];
            // These two get the order in Base64
            match kind {
                ProviderKind::Openstack => texts.push(BASE64.encode(&settings)),
                ProviderKind::AwsEc2 => texts.push(BASE64.encode(&script)),
                _ => {}
            }
            for text in texts {
                let body = refusal(&kind, &text);
                let error = reported(&kind, "400 Bad Request", &body).await;
                assert_eq!(error.message.as_deref(), Some(LEFT_OUT), "{kind:?}: {text}");
            }
        }
    }

    #[tokio::test]
    async fn an_error_code_that_repeats_a_secret_is_left_out_too() {
        let body = refusal(&ProviderKind::AwsEc2, "no luck").replace("NoLuck", LOGIN);
        let error = reported(&ProviderKind::AwsEc2, "400 Bad Request", &body).await;
        assert_eq!(error.to_string(), LEFT_OUT);
    }

    #[tokio::test]
    async fn a_refusal_is_read_only_up_to_a_limit() {
        // AWS's library reads the answers itself
        for kind in CLOUDS.iter().filter(|kind| **kind != ProviderKind::AwsEc2) {
            for goes_on in [true, false] {
                let api = ApiStandIn::without_an_end("400 Bad Request", goes_on).await;
                let error = timeout(Duration::from_secs(10), reported_at(kind, &api)).await;
                let error = error.expect("the driver goes on reading");
                assert_eq!(format!("{error:#}"), "400 Bad Request", "{kind:?}");
                assert_eq!(error.failure, SpawnFailure::InstanceTypeRefused);
            }
            for (words, read) in [(12_000, true), (14_000, false)] {
                let body = refusal(kind, &"word ".repeat(words));
                let error = reported(kind, "400 Bad Request", &body).await;
                assert_eq!(error.message.is_some(), read, "{kind:?}: {}", body.len());
            }
        }
    }

    #[test]
    fn several_explanations_are_put_together() {
        for (body, expected) in [
            (
                json!({
                    "title": "Bad Request", "status": 400, "detail": "not valid",
                    "errors": ["gpu.id: too long", "disk: too small"],
                }),
                "not valid; gpu.id: too long; disk: too small",
            ),
            (
                json!({ "statusCode": 400, "message": "not valid", "errors": { "issues": [
                    { "path": ["sdl"], "message": "too long" }, { "message": 7 },
                ] } }),
                "not valid; too long",
            ),
        ] {
            let mut texts = Vec::new();
            find_texts(&body, &mut texts);
            assert_eq!(texts.join("; "), expected);
        }
    }

    fn clean(text: &str, secrets: &[&str]) -> String {
        without_secrets(text, secrets).unwrap_or_default()
    }

    /// With all the signs that are escaped somewhere, each of them close to the next one.
    const SECRET: &str = "wJalr/Utn\"FEMI\\K7MD+ENG-bPxR fiCY=EXAMPLE";

    #[test]
    fn a_secret_is_recognized_from_its_twelfth_character_on() {
        let left_out = |text: &str| clean(text, &["", SECRET]) == LEFT_OUT;
        // How much of it has to be there. More of it must not change that.
        let needed = |form: &str| {
            let cut_off = |end: usize| format!("Value: {}", &form[..end]);
            let first = (0..=form.len()).find(|&end| left_out(&cut_off(end)));
            let first = first.unwrap_or_else(|| panic!("not recognized: {form}"));
            assert!((first..=form.len()).all(|end| left_out(&cut_off(end))));
            first
        };
        assert_eq!(needed(SECRET), 12);

        // In these, only the letters and digits count
        let escaped = serde_json::to_string(SECRET).unwrap();
        let twice = serde_json::to_string(&escaped).unwrap();
        let slashes = escaped.replace('/', "\\/");
        let lines = SECRET.as_bytes().chunks(7).map(String::from_utf8_lossy);
        let wrapped = lines.collect::<Vec<_>>().join("\r\n");
        for form in [escaped, twice, slashes, wrapped] {
            let known = &form[..needed(&form)];
            let known = known.chars().filter(char::is_ascii_alphanumeric);
            assert!(known.count() <= 12, "{form}");
        }
    }

    #[test]
    fn a_short_secret_is_recognized_as_a_whole() {
        assert_eq!(clean("key: r2-id", &["r2-id"]), LEFT_OUT);
        assert_eq!(clean("key: r2-i", &["r2-id"]), "key: r2-i");
    }

    #[test]
    fn a_message_is_one_short_line() {
        let clean = |text: &str| clean(text, &[SECRET]);
        let text = "two\r\nlines, \u{1b}[31mred\u{7}\u{2028}and\u{9b}\tmore ";
        assert_eq!(clean(text), "two lines, [31mred and more");

        let name = "x".repeat(100);
        assert_eq!(clean(&name), name);
        let encoded = "x".repeat(101);
        let text = format!("Value: {encoded}. {encoded} is too long");
        assert_eq!(clean(&text), "Value: […] […] is too long");
        // Some programs break encoded text into lines
        let lines = vec!["x".repeat(76); 3].join("\r\n");
        assert_eq!(clean(&format!("Value: {lines}")), "Value: […]");

        for word in ["word ", "é "] {
            assert_eq!(clean(&word.repeat(600)).chars().count(), 500);
        }
    }

    #[test]
    fn a_message_is_cut_only_after_the_search_for_secrets() {
        for before in 440..500 {
            let text = format!("{}{SECRET}", ". ".repeat(before / 2));
            assert_eq!(clean(&text, &[SECRET]), LEFT_OUT, "{before}");
        }
    }
}
