//! ChatGPT credentials from `codex app-server`, as the macOS client gets them.
//!
//! The app-server owns the login (`~/.codex/auth.json`) and its refresh; we
//! only ask it for the current access token with `getAuthStatus`.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde_json::{Value, json};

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
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl AppServer {
    fn spawn() -> Result<Self> {
        let mut child = Command::new(codex_binary())
            .arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting codex app-server")?;
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Ok(Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        })
    }

    fn notify(&mut self, method: &str) -> Result<()> {
        writeln!(self.stdin, "{}", json!({ "method": method }))?;
        Ok(())
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        writeln!(
            self.stdin,
            "{}",
            json!({ "id": id, "method": method, "params": params })
        )?;
        self.stdin.flush()?;
        let mut line = String::new();
        loop {
            line.clear();
            if self.stdout.read_line(&mut line)? == 0 {
                bail!("codex app-server exited before answering {method}");
            }
            let message: Value = serde_json::from_str(&line)
                .with_context(|| format!("invalid app-server line: {line}"))?;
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

impl Drop for AppServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The signed-in ChatGPT account; None when Codex is not signed in with
/// ChatGPT.
pub fn credentials() -> Result<Option<Credentials>> {
    let mut server = AppServer::spawn()?;
    server.request(
        "initialize",
        json!({ "clientInfo": { "name": "codex-skydive-linux", "version": env!("CARGO_PKG_VERSION") } }),
    )?;
    server.notify("initialized")?;
    let status = server.request(
        "getAuthStatus",
        json!({ "includeToken": true, "refreshToken": true }),
    )?;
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
