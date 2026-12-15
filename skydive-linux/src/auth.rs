//! ChatGPT credentials from `codex app-server`, as the macOS client gets them.
//!
//! The app-server owns the login (`~/.codex/auth.json`) and its refresh; we
//! only ask it for the current access token with `getAuthStatus`. The asking
//! is one future: dropping it stops the app-server.

use std::process::Stdio;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub struct Credentials {
    pub access_token: String,
    pub account_id: String,
}

/// The codex binary: `CODEX_CLI_PATH` (set by ChatGPT Community's launcher),
/// otherwise `codex` from PATH.
fn codex_binary() -> String {
    std::env::var("CODEX_CLI_PATH").unwrap_or_else(|_| "codex".to_string())
}

struct AppServer {
    /// Killed when dropped.
    _child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl AppServer {
    fn spawn() -> Result<Self> {
        let mut child = Command::new(codex_binary())
            .arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("starting codex app-server")?;
        let stdin = child.stdin.take().context("the app-server's stdin")?;
        let stdout = child.stdout.take().context("the app-server's stdout")?;
        Ok(Self {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout).lines(),
            next_id: 1,
        })
    }

    async fn send(&mut self, message: Value) -> Result<()> {
        self.stdin
            .write_all(format!("{message}\n").as_bytes())
            .await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "id": id, "method": method, "params": params }))
            .await?;
        loop {
            let Some(line) = self.stdout.next_line().await? else {
                bail!("codex app-server exited before answering {method}");
            };
            let message: Value =
                serde_json::from_str(&line).context("an invalid app-server line")?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue; // notifications and other traffic
            }
            if let Some(error) = message.get("error") {
                bail!("codex app-server rejected {method}: {error}");
            }
            return message
                .get("result")
                .cloned()
                .ok_or_else(|| anyhow!("{method}: response without result"));
        }
    }
}

/// The signed-in ChatGPT account; None when Codex is not signed in with
/// ChatGPT.
pub async fn credentials() -> Result<Option<Credentials>> {
    let mut server = AppServer::spawn()?;
    server
        .request(
            "initialize",
            json!({ "clientInfo": { "name": "codex-skydive-linux", "version": env!("CARGO_PKG_VERSION") } }),
        )
        .await?;
    server.send(json!({ "method": "initialized" })).await?;
    let status = server
        .request(
            "getAuthStatus",
            json!({ "includeToken": true, "refreshToken": true }),
        )
        .await?;
    let token = status.get("authToken").and_then(Value::as_str);
    let (Some("chatgpt"), Some(access_token)) =
        (status.get("authMethod").and_then(Value::as_str), token)
    else {
        return Ok(None);
    };
    Ok(Some(Credentials {
        account_id: account_id(access_token)?,
        access_token: access_token.to_string(),
    }))
}

/// `chatgpt_account_id` from the access token's auth claim.
fn account_id(token: &str) -> Result<String> {
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| anyhow!("access token is not a JWT"))?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .context("decoding the access token")?;
    let claims: Value = serde_json::from_slice(&bytes)?;
    claims["https://api.openai.com/auth"]["chatgpt_account_id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("access token has no chatgpt_account_id"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_account_is_read_from_the_token() {
        let claims = json!({ "https://api.openai.com/auth": { "chatgpt_account_id": "acct" } });
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        assert_eq!(account_id(&format!("h.{payload}.s")).unwrap(), "acct");
        assert!(account_id("not a token").is_err());
    }
}
