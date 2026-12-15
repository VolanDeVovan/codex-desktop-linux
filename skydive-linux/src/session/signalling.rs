//! The one HTTP request that starts a session: the offer goes up, the
//! answer comes down. No trickle. Dropping the future drops the request.

use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::protocol::{COMMAND_EXTENSIONS, DRAWING};
use crate::auth::Credentials;

const URL: &str = "https://chatgpt.com/realtime/sd";
/// The macOS client's version; the server asks for one it knows.
const CLIENT_VERSION: &str = "26.1213.1002518";

/// What a session asks the server for.
pub struct Ask<'a> {
    pub sdp: &'a str,
    pub context: &'a str,
    /// `reasoning_effort`: macOS's Default model speed sends `xhigh`.
    pub effort: &'a str,
    /// The client answers `computer.inspect` with a sharper picture.
    pub inspect: bool,
    /// A second offer within one run of the helper, as macOS marks it.
    pub instant_connect: bool,
}

pub fn offer(ask: &Ask) -> Value {
    let mut transport = json!({ "type": "webrtc", "sdp": ask.sdp, "dcid": 0 });
    if ask.instant_connect {
        transport["instant_connect"] = json!(true);
    }
    json!({
        "session": {
            "type": "skydive",
            "context": ask.context,
            "frame_telemetry": true,
            "input": [],
            "computer": {
                // The server has two profiles, macos and windows, and
                // refuses any other name. windows is the one with Ctrl
                // shortcuts and a `win` key; the context says the rest.
                "platform": "windows",
                "reasoning_effort": ask.effort,
                "inspect": ask.inspect,
                "previews": ["label_text"],
                "timing": { "sleep_mode": "relative", "client_action_freshness": true, "client_monotonic": true },
                "command_extensions": COMMAND_EXTENSIONS,
                "drawing": { "supported": DRAWING },
            },
        },
        "transport": transport,
    })
}

/// The server turned the offer down.
#[derive(Debug)]
pub struct Rejected {
    pub status: u16,
    /// The `error.code` of the body, where it has one.
    pub code: Option<String>,
    pub text: String,
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "realtime/sd rejected the offer: {}: {}",
            self.status, self.text
        )
    }
}

impl std::error::Error for Rejected {}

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
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        return Err(Rejected {
            status: status.as_u16(),
            code: body["error"]["code"]
                .as_str()
                .or_else(|| body["code"].as_str())
                .map(str::to_string),
            text: text.chars().take(300).collect(),
        }
        .into());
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
        let ask = |instant_connect| Ask {
            sdp: "v=0",
            context: "Screen 1024×640.",
            effort: "xhigh",
            inspect: true,
            instant_connect,
        };
        let body = offer(&ask(false));
        let computer = &body["session"]["computer"];
        assert_eq!(computer["platform"], "windows");
        assert_eq!(computer["command_extensions"], json!(["confirm", "hangup"]));
        // As macOS asks.
        assert_eq!(
            computer["drawing"],
            json!({"supported": ["ink", "annotations.clear"]})
        );
        assert_eq!(computer["previews"], json!(["label_text"]));
        assert_eq!(computer["inspect"], true);
        assert_eq!(body["transport"]["dcid"], 0);
        assert!(body["transport"].get("instant_connect").is_none());
        assert_eq!(offer(&ask(true))["transport"]["instant_connect"], true);
    }
}
