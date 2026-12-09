//! SendGrid identities over the v3 Mail Send API. The From address must be a
//! sender verified in the user's SendGrid account; SendGrid refuses others.
//!
//! Campaign sends carry the campaign, step and send as `custom_args` and the
//! `macro-campaign` category, and turn SendGrid's open and click tracking on
//! when the campaign tracks opens. Test sends carry neither. Before a campaign
//! send, the recipient is checked against the account's bounce, spam report,
//! invalid and unsubscribe lists, so a suppressed address is never attempted.
//! Delivery states come back from the Email Activity API (`activity`).

use crate::domain::models::{
    Delivered, DeliveryError, IdentityCredentials, OutboundEmail, ProviderActivity, Secret,
    SendgridDomain, SendgridSenders,
};
use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::{StatusCode, Url};
use serde_json::{Map, Value, json};
use std::time::Duration;

const API: &str = "https://api.sendgrid.com/v3";

/// Suppression lists a campaign send is checked against, with how each
/// reads. Blocks are left out: they are temporary and SendGrid retries them.
const SUPPRESSIONS: [(&str, &str); 4] = [
    ("bounces", "bounce"),
    ("spam_reports", "spam report"),
    ("invalid_emails", "invalid email"),
    ("unsubscribes", "unsubscribe"),
];

/// Category on every campaign send, to filter them in SendGrid.
const CATEGORY: &str = "macro-campaign";

/// Sends from SendGrid identities. Cheap to clone.
#[derive(Clone)]
pub struct SendGridSender {
    http: reqwest::Client,
}

impl Default for SendGridSender {
    fn default() -> Self {
        Self::new()
    }
}

impl SendGridSender {
    /// A client with bounded timeouts.
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("reqwest client with default TLS builds");
        Self { http }
    }

    /// The key is valid and may send mail.
    pub async fn verify(&self, credentials: &IdentityCredentials) -> Result<(), DeliveryError> {
        self.verify_key(&credentials.secret).await
    }

    /// Check the key may send, then read its authenticated domains and
    /// verified single senders. A key without permission to read either list
    /// reports it empty.
    pub async fn senders(&self, key: &Secret) -> Result<SendgridSenders, DeliveryError> {
        self.verify_key(key).await?;
        let domains = self
            .read(key, "whitelabel/domains")
            .await?
            .and_then(|body| body.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|domain| {
                Some(SendgridDomain {
                    domain: domain["domain"].as_str()?.to_ascii_lowercase(),
                    valid: domain["valid"].as_bool().unwrap_or(false),
                })
            })
            .collect();
        let verified_senders = self
            .read(key, "verified_senders")
            .await?
            .map(|body| {
                body["results"]
                    .as_array()
                    .or_else(|| body["result"].as_array())
                    .cloned()
                    .unwrap_or_default()
            })
            .unwrap_or_default()
            .into_iter()
            .filter(|sender| sender["verified"].as_bool().unwrap_or(false))
            .filter_map(|sender| {
                sender["from_email"]
                    .as_str()
                    .or_else(|| sender["from"]["email"].as_str())
                    .map(str::to_ascii_lowercase)
            })
            .collect();
        Ok(SendgridSenders {
            domains,
            verified_senders,
        })
    }

    /// GET one list; `None` when the key may not read it.
    async fn read(&self, key: &Secret, path: &str) -> Result<Option<Value>, DeliveryError> {
        self.read_url(key, endpoint(&[path])?).await
    }

    /// GET a URL under the API; `None` when the key may not read it.
    async fn read_url(&self, key: &Secret, url: Url) -> Result<Option<Value>, DeliveryError> {
        let response = self
            .http
            .get(url)
            .bearer_auth(key.expose())
            .send()
            .await
            .map_err(|err| DeliveryError::Transient(format!("SendGrid unreachable: {err}")))?;
        match response.status() {
            StatusCode::OK => response.json().await.map(Some).map_err(|err| {
                DeliveryError::Transient(format!("SendGrid reply unreadable: {err}"))
            }),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND => Ok(None),
            status => Err(DeliveryError::Transient(format!(
                "SendGrid answered {status}"
            ))),
        }
    }

    async fn verify_key(&self, key: &Secret) -> Result<(), DeliveryError> {
        let response = self
            .http
            .get(format!("{API}/scopes"))
            .bearer_auth(key.expose())
            .send()
            .await
            .map_err(|err| DeliveryError::Transient(format!("SendGrid unreachable: {err}")))?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(DeliveryError::Rejected(
                    "SendGrid refused the API key".into(),
                ));
            }
            status => {
                return Err(DeliveryError::Transient(format!(
                    "SendGrid answered {status}"
                )));
            }
        }
        let body: Value = response
            .json()
            .await
            .map_err(|err| DeliveryError::Transient(format!("SendGrid reply unreadable: {err}")))?;
        let can_send = body["scopes"]
            .as_array()
            .is_some_and(|scopes| scopes.iter().any(|scope| scope == "mail.send"));
        if can_send {
            Ok(())
        } else {
            Err(DeliveryError::Rejected(
                "The SendGrid API key lacks the Mail Send permission".into(),
            ))
        }
    }

    /// Why `email` must not be sent to, when it is on one of the account's
    /// suppression lists. A list the key may not read counts as clear.
    async fn suppressed(&self, key: &Secret, email: &str) -> Result<Option<String>, DeliveryError> {
        for (list, reads_as) in SUPPRESSIONS {
            let url = endpoint(&["suppression", list, email])?;
            let listed = self
                .read_url(key, url)
                .await?
                .is_some_and(|body| body.as_array().is_some_and(|rows| !rows.is_empty()));
            if listed {
                return Ok(Some(format!(
                    "Not sent: {email} is on SendGrid's {reads_as} list"
                )));
            }
        }
        Ok(None)
    }

    /// Delivery state of `from_email`'s messages with events since `since`,
    /// from the Email Activity API (6 requests a minute; a few days kept).
    /// A key without Email Activity access reads as no activity.
    pub async fn activity(
        &self,
        key: &Secret,
        from_email: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<ProviderActivity>, DeliveryError> {
        let stamp = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Secs, true);
        let from = from_email.replace(['"', '\\'], "");
        let query = format!(
            "from_email=\"{from}\" AND last_event_time BETWEEN TIMESTAMP \"{}\" AND TIMESTAMP \"{}\"",
            stamp(since),
            stamp(Utc::now()),
        );
        let mut url = endpoint(&["messages"])?;
        url.query_pairs_mut()
            .append_pair("limit", "1000")
            .append_pair("query", &query);
        let Some(body) = self.read_url(key, url).await? else {
            return Ok(Vec::new());
        };
        Ok(body["messages"]
            .as_array()
            .map(|messages| messages.iter().filter_map(activity_of).collect())
            .unwrap_or_default())
    }

    /// Send one email. Acceptance is SendGrid's 202.
    pub async fn deliver(
        &self,
        credentials: &IdentityCredentials,
        email: &OutboundEmail,
    ) -> Result<Delivered, DeliveryError> {
        if email.campaign_id.is_some()
            && let Some(reason) = self.suppressed(&credentials.secret, &email.to_email).await?
        {
            return Err(DeliveryError::Rejected(reason));
        }
        let response = self
            .http
            .post(format!("{API}/mail/send"))
            .bearer_auth(credentials.secret.expose())
            .json(&payload(credentials, email))
            .send()
            .await
            .map_err(|err| {
                // A refused connection never reached SendGrid; anything later
                // may have.
                if err.is_connect() {
                    DeliveryError::Transient(format!("SendGrid unreachable: {err}"))
                } else {
                    DeliveryError::Uncertain(format!("SendGrid request interrupted: {err}"))
                }
            })?;
        let status = response.status();
        if status == StatusCode::ACCEPTED || status == StatusCode::OK {
            let provider_message_id = response
                .headers()
                .get("x-message-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
                .filter(|id| !id.is_empty());
            return Ok(Delivered {
                email_message_id: None,
                rfc_message_id: email.rfc_message_id.clone(),
                provider_message_id,
            });
        }
        let detail = response.text().await.unwrap_or_default();
        let detail: String = detail.chars().take(500).collect();
        let text = format!("SendGrid answered {status}: {detail}");
        Err(if status == StatusCode::TOO_MANY_REQUESTS {
            DeliveryError::Transient(text)
        } else if status.is_server_error() {
            DeliveryError::Uncertain(text)
        } else {
            DeliveryError::Rejected(text)
        })
    }
}

/// A URL under the API from path segments, each percent-encoded.
fn endpoint(segments: &[&str]) -> Result<Url, DeliveryError> {
    let mut url = Url::parse(API)
        .map_err(|err| DeliveryError::Transient(format!("SendGrid URL invalid: {err}")))?;
    url.path_segments_mut()
        .map_err(|()| DeliveryError::Transient("SendGrid URL invalid".into()))?
        .extend(segments.iter().flat_map(|segment| segment.split('/')));
    Ok(url)
}

/// One Email Activity message. `msg_id` is the X-Message-Id, a dot, then
/// SendGrid's per-recipient suffix.
fn activity_of(message: &Value) -> Option<ProviderActivity> {
    let msg_id = message["msg_id"].as_str()?;
    let provider_message_id = msg_id.split('.').next()?.to_owned();
    if provider_message_id.is_empty() {
        return None;
    }
    let count = |field: &str| {
        message[field]
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0)
    };
    Some(ProviderActivity {
        provider_message_id,
        status: message["status"].as_str().unwrap_or("processed").to_owned(),
        opens: count("opens_count"),
        clicks: count("clicks_count"),
        last_event_at: message["last_event_time"]
            .as_str()
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&Utc)),
    })
}

/// CC addresses for one send: trimmed, once each, never the recipient.
fn cc_list(email: &OutboundEmail) -> Vec<Value> {
    let mut seen = vec![email.to_email.trim().to_ascii_lowercase()];
    let mut out = Vec::new();
    for cc in &email.cc {
        let cc = cc.trim();
        let key = cc.to_ascii_lowercase();
        if cc.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(address(cc, None));
    }
    out
}

fn address(email: &str, name: Option<&str>) -> Value {
    match name.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => json!({ "email": email, "name": name }),
        None => json!({ "email": email }),
    }
}

/// The Mail Send body.
fn payload(credentials: &IdentityCredentials, email: &OutboundEmail) -> Value {
    let identity = &credentials.identity;
    let mut headers = Map::new();
    if let Some(id) = &email.rfc_message_id {
        headers.insert("Message-ID".into(), id.clone().into());
    }
    if let Some(parent) = &email.in_reply_to {
        headers.insert("In-Reply-To".into(), parent.clone().into());
        headers.insert("References".into(), parent.clone().into());
    }
    if let Some(url) = &email.unsubscribe_url {
        headers.insert("List-Unsubscribe".into(), format!("<{url}>").into());
        headers.insert(
            "List-Unsubscribe-Post".into(),
            "List-Unsubscribe=One-Click".into(),
        );
    }
    let mut personalization = json!({
        "to": [address(&email.to_email, email.to_name.as_deref())],
    });
    let cc = cc_list(email);
    if !cc.is_empty() {
        personalization["cc"] = Value::Array(cc);
    }
    // Echoed in Email Activity and on the event webhook, to match events to
    // sends. Values must be strings.
    let mut custom_args = Map::new();
    custom_args.insert("campaign_send_id".into(), email.send_id.to_string().into());
    if let Some(campaign_id) = email.campaign_id {
        custom_args.insert("campaign_id".into(), campaign_id.to_string().into());
    }
    if let Some(step_id) = email.step_id {
        custom_args.insert("step_id".into(), step_id.to_string().into());
    }
    let mut body = json!({
        "personalizations": [personalization],
        "from": address(&identity.from_email, identity.from_name.as_deref()),
        "subject": email.subject,
        "content": [
            { "type": "text/plain", "value": email.body_text },
            { "type": "text/html", "value": email.body_html },
        ],
        "custom_args": Value::Object(custom_args),
        "tracking_settings": {
            "click_tracking": { "enable": email.track, "enable_text": false },
            "open_tracking": { "enable": email.track },
            // Campaigns add their own one-click unsubscribe.
            "subscription_tracking": { "enable": false },
        },
    });
    if email.campaign_id.is_some() {
        body["categories"] = json!([CATEGORY]);
    }
    if !headers.is_empty() {
        body["headers"] = Value::Object(headers);
    }
    body
}

#[cfg(test)]
mod test;
