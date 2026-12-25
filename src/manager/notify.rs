//! Telling people elsewhere: webhooks, Discord, ntfy.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::json;
use tracing::warn;

use super::settings::{Webhook, WebhookKind};

/// Event kinds, as offered in the settings.
pub const EVENTS: &[(&str, &str)] = &[
    ("request_pending", "A request waits for approval"),
    ("request_approved", "A request was approved"),
    ("request_denied", "A request was denied"),
    ("online", "A title can be streamed"),
    ("local", "A title was saved to the server"),
    ("failed", "Something needs attention"),
];

#[derive(Debug, Clone)]
pub struct Message {
    pub event: &'static str,
    pub title: String,
    pub text: String,
}

/// Send to every webhook that wants this event, in the background.
pub fn send(client: &reqwest::Client, hooks: &[Webhook], m: Message) {
    for h in hooks {
        if !h.enabled || !h.events.is_empty() && !h.events.iter().any(|e| e == m.event) {
            continue;
        }
        let (client, h, m) = (client.clone(), h.clone(), m.clone());
        tokio::spawn(async move {
            for attempt in 1..=3u64 {
                match deliver(&client, &h, &m).await {
                    Ok(()) => return,
                    Err(e) if attempt == 3 => warn!("notification {}: {e:#}", h.name),
                    Err(_) => tokio::time::sleep(Duration::from_secs(5 * attempt)).await,
                }
            }
        });
    }
}

pub async fn deliver(client: &reqwest::Client, h: &Webhook, m: &Message) -> Result<()> {
    let req = client.post(&h.url).timeout(Duration::from_secs(20));
    let req = match h.kind {
        WebhookKind::Json => {
            req.json(&json!({ "event": m.event, "title": m.title, "message": m.text }))
        }
        WebhookKind::Discord => req.json(&json!({
            "embeds": [{ "title": m.title, "description": m.text }],
            // Titles are user input: ping nobody.
            "allowed_mentions": { "parse": [] },
        })),
        // Headers are ASCII only, so the title goes in the text.
        WebhookKind::Ntfy => req.body(format!("{}\n{}", m.title, m.text)),
    };
    // The URL is the credential: keep it out of the log.
    let r = req.send().await.map_err(|e| anyhow!(e.without_url()))?;
    if !r.status().is_success() {
        bail!("HTTP {}", r.status());
    }
    Ok(())
}
