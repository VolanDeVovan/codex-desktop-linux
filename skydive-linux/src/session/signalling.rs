//! The one HTTP request that starts a session: the offer goes up, the
//! answer comes down. No trickle. Dropping the future drops the request.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::protocol::COMMAND_EXTENSIONS;
use crate::auth::Credentials;

const URL: &str = "https://chatgpt.com/realtime/sd";
/// The macOS client's version; the server asks for one it knows.
const CLIENT_VERSION: &str = "26.1213.1002518";

pub fn offer(sdp: &str, context: &str) -> Value {
    json!({
        "session": {
            "type": "skydive",
            "context": context,
            "frame_telemetry": true,
            "input": [],
            "computer": {
                // The server has two profiles, macos and windows, and
                // refuses any other name. windows is the one with Ctrl
                // shortcuts and a `win` key; the context says the rest.
                "platform": "windows",
                // What the macOS client sends.
                "reasoning_effort": "xhigh",
                "inspect": false,
                "previews": ["label_text"],
                "timing": { "sleep_mode": "relative", "client_action_freshness": true, "client_monotonic": true },
                "command_extensions": COMMAND_EXTENSIONS,
            },
        },
        "transport": { "type": "webrtc", "sdp": sdp, "dcid": 0 },
    })
}

/// POST the offer and return the SDP answer.
pub async fn exchange(credentials: &Credentials, body: &Value) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let response = client
        .post(URL)
        .bearer_auth(&credentials.access_token)
        .header("ChatGPT-Account-ID", &credentials.account_id)
        .header("OAI-Client-Version", CLIENT_VERSION)
        .header("User-Agent", "Skydive/1.0 (Linux) SkydiveEvents/1")
        .json(body)
        .send()
        .await
        .context("POST realtime/sd")?;
    let status = response.status();
    let text = response.text().await.context("reading the answer")?;
    if !status.is_success() {
        bail!(
            "realtime/sd rejected the offer: {status}: {}",
            text.chars().take(300).collect::<String>()
        );
    }
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok(value["transport"]["sdp"]
        .as_str()
        .or_else(|| value["sdp"].as_str())
        .map(str::to_string)
        .unwrap_or(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offer_advertises_what_the_client_does() {
        let body = offer("v=0", "Screen 1024×640.");
        assert_eq!(body["session"]["computer"]["platform"], "windows");
        assert_eq!(
            body["session"]["computer"]["command_extensions"],
            json!(["confirm", "hangup"])
        );
        assert_eq!(body["transport"]["dcid"], 0);
    }
}
