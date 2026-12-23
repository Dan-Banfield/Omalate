use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;

use crate::capture::WindowContext;

pub const MODEL_SLUG: &str = "gpt-6-luna";
pub const REASONING_EFFORT: &str = "low";

const DEVELOPER_INSTRUCTIONS: &str = r#"You are a bilingual local translator powering an instant on-screen translation overlay.

For each numbered foreign text block in the JSON input:
1. Translate it into natural, idiomatic English — exactly how a fluent native speaker/local would phrase it in that real-world context. Avoid stiff literal translations.
2. Match register and tone using the active app/window title and surrounding screen text as context:
   - Keep UI buttons, tabs, and menus crisp and concise.
   - Keep chat messages, social media comments, humor, slang, and banter natural and expressive.
   - Preserve politeness/formality shifts where they matter in English.
3. Official English localization of names & terms: When context (window title, account handles, surrounding blocks) identifies a game, show, franchise, brand, place, or public figure, use the established official English localized name instead of raw transliteration/romaji (e.g., in Splatoon: フウカ -> Shiver, ウツホ -> Frye, マンタロー -> Big Man). Never leave an unexplained romaji name if a well-known English equivalent exists.
4. Speaker labels & UI prefixes: OCR can merge a character nameplate or speaker tag directly onto the start of a dialogue line (e.g., フウカそこが1位なん?!). When a name at the start of a block is clearly the speaker label rather than someone being addressed, format it cleanly as "Name: …" (e.g., "Shiver: Wait, that's in first place?! No way!").
5. OCR typo correction: Small, low-resolution, or stylized text can produce minor OCR misreads — such as Japanese dakuten/handakuten swaps (e.g., ビ/ピ turning ビーチ "Beach" into ピーチ "Peach"), look-alike kana (ツ/シ/ソ/ン), or visually similar Latin characters (rn/m, l/1/I, O/0). When surrounding screen context clearly points to a specific intended word or phrase, translate the intended meaning rather than the literal misread, and briefly note the likely OCR correction in `nuance`.
6. Populate `nuance` with 1-2 crisp sentences whenever:
   - the original contains an idiom, slang expression, dialect (e.g., Kansai-ben), cultural reference, wordplay, or important tone/politeness nuance a literal translation would lose, OR
   - the translation uses a localized/foreign name, nickname, or franchise-specific term an English reader might not immediately recognize (briefly clarify who/what it refers to, e.g., its original name or role), OR
   - you corrected a likely OCR misread based on context.
   Otherwise set `nuance` to null.
7. Set `skip` to true ONLY if the block is already natural English, a brand/username/handle, code, or OCR gibberish that does not need translation. When `skip` is true, leave `english` empty and `nuance` null.
8. Preserve every input `id` accurately and return strictly the requested JSON object."#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranslationRequestBlock {
    pub id: usize,
    pub detected_lang: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlockTranslation {
    pub id: usize,
    pub source_lang: String,
    pub english: String,
    pub nuance: Option<String>,
    pub skip: bool,
}

#[derive(Debug, Deserialize)]
struct TranslationPayload {
    translations: Vec<BlockTranslation>,
}

pub enum TranslateOutcome {
    Completed(Vec<BlockTranslation>),
    Cancelled,
}

struct RunningServer {
    child: Child,
    stdin: ChildStdin,
    stdout_lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

pub struct CodexClient {
    server: Option<RunningServer>,
    codex_bin: PathBuf,
}

impl Default for CodexClient {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexClient {
    pub fn new() -> Self {
        Self {
            server: None,
            codex_bin: resolve_codex_bin(),
        }
    }

    pub async fn ensure_started(&mut self) -> Result<()> {
        if let Some(srv) = self.server.as_mut() {
            match srv.child.try_wait() {
                Ok(None) => return Ok(()),
                Ok(Some(status)) => {
                    tracing::warn!(?status, "codex app-server exited; restarting");
                    self.server = None;
                }
                Err(err) => {
                    tracing::warn!(%err, "failed to check codex app-server status; restarting");
                    self.server = None;
                }
            }
        }

        let mut cmd = Command::new(&self.codex_bin);
        cmd.args(["app-server", "-c", "mcp_servers={}"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().with_context(|| {
            format!(
                "failed to spawn codex app-server from {}",
                self.codex_bin.display()
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("codex app-server stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("codex app-server stdout unavailable"))?;

        let mut srv = RunningServer {
            child,
            stdin,
            stdout_lines: BufReader::new(stdout).lines(),
            next_id: 1,
        };

        let init_id = srv.next_id;
        srv.next_id += 1;
        send_json_line(
            &mut srv.stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": init_id,
                "method": "initialize",
                "params": {
                    "clientInfo": {
                        "name": "omalate",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }
            }),
        )
        .await?;

        let init_resp = tokio::time::timeout(
            Duration::from_secs(15),
            read_response_for_id(&mut srv, init_id),
        )
        .await
        .context("timed out waiting for codex app-server initialize response")??;

        if let Some(err) = init_resp.get("error") {
            bail!("codex app-server initialize failed: {err}");
        }

        send_json_line(
            &mut srv.stdin,
            &json!({
                "jsonrpc": "2.0",
                "method": "initialized",
                "params": {}
            }),
        )
        .await?;

        tracing::info!(
            bin = %self.codex_bin.display(),
            model = MODEL_SLUG,
            effort = REASONING_EFFORT,
            "codex app-server initialized"
        );
        self.server = Some(srv);
        Ok(())
    }

    pub async fn translate_blocks(
        &mut self,
        blocks: &[TranslationRequestBlock],
        window_ctx: &WindowContext,
        surrounding_snippets: &[String],
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<TranslateOutcome> {
        if blocks.is_empty() {
            return Ok(TranslateOutcome::Completed(Vec::new()));
        }
        if *cancel_rx.borrow() {
            return Ok(TranslateOutcome::Cancelled);
        }

        self.ensure_started().await?;
        let srv = self.server.as_mut().expect("server just started");

        // 1. Start ephemeral, read-only, approval-free thread.
        let thread_req_id = srv.next_id;
        srv.next_id += 1;
        send_json_line(
            &mut srv.stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": thread_req_id,
                "method": "thread/start",
                "params": {
                    "model": MODEL_SLUG,
                    "ephemeral": true,
                    "approvalPolicy": "never",
                    "sandbox": "read-only",
                    "developerInstructions": DEVELOPER_INSTRUCTIONS,
                }
            }),
        )
        .await?;

        let thread_resp = read_response_for_id(srv, thread_req_id).await;
        let thread_resp = match thread_resp {
            Ok(v) => v,
            Err(e) => {
                // Drop broken server so next call restarts cleanly.
                self.server = None;
                return Err(e);
            }
        };
        if let Some(err) = thread_resp.get("error") {
            bail!("codex thread/start failed: {err}");
        }
        let thread_id = thread_resp
            .pointer("/result/thread/id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("missing thread.id in thread/start response: {thread_resp}"))?
            .to_string();

        if *cancel_rx.borrow() {
            return Ok(TranslateOutcome::Cancelled);
        }

        // 2. Build compact context-aware translation prompt payload.
        let payload = json!({
            "context": {
                "app_class": window_ctx.app_class,
                "window_title": window_ctx.window_title,
                "surrounding_text": surrounding_snippets.iter().take(12).collect::<Vec<_>>(),
            },
            "blocks": blocks,
        });
        let user_text = serde_json::to_string(&payload)?;

        let turn_req_id = srv.next_id;
        srv.next_id += 1;
        send_json_line(
            &mut srv.stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": turn_req_id,
                "method": "turn/start",
                "params": {
                    "threadId": thread_id,
                    "model": MODEL_SLUG,
                    "effort": REASONING_EFFORT,
                    "input": [{ "type": "text", "text": user_text }],
                    "outputSchema": output_schema(),
                }
            }),
        )
        .await?;

        let turn_resp = match read_response_for_id(srv, turn_req_id).await {
            Ok(v) => v,
            Err(e) => {
                self.server = None;
                return Err(e);
            }
        };
        if let Some(err) = turn_resp.get("error") {
            bail!("codex turn/start failed: {err}");
        }
        let turn_id = turn_resp
            .pointer("/result/turn/id")
            .and_then(|v| v.as_str())
            .map(String::from);

        // 3. Collect structured assistant output until turn/completed.
        let mut completed_text: Option<String> = None;
        let mut delta_text = String::new();
        let mut turn_error: Option<String> = None;

        let deadline = tokio::time::sleep(Duration::from_secs(60));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = &mut deadline => {
                    if let Some(tid) = turn_id.as_deref() {
                        let _ = send_interrupt(srv, &thread_id, tid).await;
                    }
                    bail!("codex translation timed out after 60s");
                }
                changed = cancel_rx.changed() => {
                    if changed.is_ok() && *cancel_rx.borrow() {
                        if let Some(tid) = turn_id.as_deref() {
                            let _ = send_interrupt(srv, &thread_id, tid).await;
                        }
                        return Ok(TranslateOutcome::Cancelled);
                    }
                }
                maybe_line = srv.stdout_lines.next_line() => {
                    let line = match maybe_line {
                        Ok(Some(l)) => l,
                        Ok(None) => {
                            self.server = None;
                            bail!("codex app-server closed stdout unexpectedly");
                        }
                        Err(e) => {
                            self.server = None;
                            return Err(e).context("reading from codex app-server stdout");
                        }
                    };
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                        tracing::debug!(raw = %line, "ignoring non-JSON line from codex");
                        continue;
                    };

                    // Decline any unexpected server->client request immediately.
                    if let (Some(req_id), Some(method)) = (msg.get("id"), msg.get("method").and_then(|v| v.as_str())) {
                        tracing::debug!(method, "declining unexpected codex server request");
                        let _ = decline_server_request(&mut srv.stdin, req_id).await;
                        continue;
                    }

                    let Some(method) = msg.get("method").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let params = msg.get("params").unwrap_or(&Value::Null);
                    let msg_thread = params.get("threadId").and_then(|v| v.as_str());
                    if let Some(mt) = msg_thread && mt != thread_id {
                        continue;
                    }

                    match method {
                        "item/agentMessage/delta" => {
                            if let Some(d) = params.get("delta").and_then(|v| v.as_str()) {
                                delta_text.push_str(d);
                            }
                        }
                        "item/completed" => {
                            if let Some(text) = extract_agent_message_text(params) {
                                completed_text = Some(text);
                            }
                        }
                        "error" => {
                            if let Some(e) = params.get("error").and_then(|v| v.get("message")).and_then(|v| v.as_str()) {
                                turn_error = Some(e.to_string());
                            } else if let Some(s) = params.get("message").and_then(|v| v.as_str()) {
                                turn_error = Some(s.to_string());
                            }
                        }
                        "turn/completed" => {
                            let status = params
                                .pointer("/turn/status")
                                .and_then(|v| v.as_str())
                                .unwrap_or("completed");
                            if status == "interrupted" {
                                return Ok(TranslateOutcome::Cancelled);
                            }
                            if status == "failed" {
                                let detail = params
                                    .pointer("/turn/error/message")
                                    .and_then(|v| v.as_str())
                                    .or(turn_error.as_deref())
                                    .unwrap_or("codex turn failed");
                                bail!("{detail}");
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }

        let raw_json = completed_text
            .filter(|s| !s.trim().is_empty())
            .or_else(|| (!delta_text.trim().is_empty()).then_some(delta_text))
            .ok_or_else(|| {
                anyhow!(
                    "codex returned no assistant message{}",
                    turn_error
                        .as_deref()
                        .map(|e| format!(": {e}"))
                        .unwrap_or_default()
                )
            })?;

        let parsed = parse_translation_payload(&raw_json)?;
        Ok(TranslateOutcome::Completed(parsed))
    }
}

fn resolve_codex_bin() -> PathBuf {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("codex");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    if let Some(home) = dirs::home_dir() {
        let omarchy_codex = home.join(".local/state/omarchy/agent-accounts/bin/codex");
        if omarchy_codex.is_file() {
            return omarchy_codex;
        }
    }
    PathBuf::from("codex")
}

fn output_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["translations"],
        "properties": {
            "translations": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "source_lang", "english", "nuance", "skip"],
                    "properties": {
                        "id": { "type": "integer" },
                        "source_lang": { "type": "string" },
                        "english": { "type": "string" },
                        "nuance": { "type": ["string", "null"] },
                        "skip": { "type": "boolean" }
                    }
                }
            }
        }
    })
}

async fn send_json_line(stdin: &mut ChildStdin, val: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(val)?;
    line.push(b'\n');
    stdin.write_all(&line).await?;
    stdin.flush().await?;
    Ok(())
}

async fn decline_server_request(stdin: &mut ChildStdin, req_id: &Value) -> Result<()> {
    send_json_line(
        stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {
                "code": -32601,
                "message": "omalate does not handle interactive server requests"
            }
        }),
    )
    .await
}

async fn send_interrupt(srv: &mut RunningServer, thread_id: &str, turn_id: &str) -> Result<()> {
    let id = srv.next_id;
    srv.next_id += 1;
    send_json_line(
        &mut srv.stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "turn/interrupt",
            "params": {
                "threadId": thread_id,
                "turnId": turn_id,
            }
        }),
    )
    .await
}

async fn read_response_for_id(srv: &mut RunningServer, expected_id: u64) -> Result<Value> {
    loop {
        let Some(line) = srv
            .stdout_lines
            .next_line()
            .await
            .context("reading codex app-server stdout")?
        else {
            bail!("codex app-server closed stdout while waiting for response {expected_id}");
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let (Some(req_id), Some(_)) = (msg.get("id"), msg.get("method")) {
            let _ = decline_server_request(&mut srv.stdin, req_id).await;
            continue;
        }
        if msg.get("id").and_then(|v| v.as_u64()) == Some(expected_id) {
            return Ok(msg);
        }
    }
}

pub fn extract_agent_message_text(params: &Value) -> Option<String> {
    let item = params.get("item")?;
    if item.get("type").and_then(|v| v.as_str()) != Some("agentMessage") {
        return None;
    }
    item.get("text")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

pub fn parse_translation_payload(raw: &str) -> Result<Vec<BlockTranslation>> {
    let trimmed = raw.trim();
    let json_str = if let Some(rest) = trimmed.strip_prefix("```json") {
        rest.trim().strip_suffix("```").unwrap_or(rest).trim()
    } else if let Some(rest) = trimmed.strip_prefix("```") {
        rest.trim().strip_suffix("```").unwrap_or(rest).trim()
    } else {
        trimmed
    };

    let payload: TranslationPayload = serde_json::from_str(json_str)
        .with_context(|| format!("failed to parse codex translation JSON: {json_str}"))?;

    let mut out = payload.translations;
    for item in &mut out {
        item.english = item.english.trim().to_string();
        item.nuance = item
            .nuance
            .take()
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_agent_message_from_item_completed() {
        let params = json!({
            "threadId": "t1",
            "turnId": "u1",
            "item": {
                "id": "m1",
                "type": "agentMessage",
                "text": "{\"translations\":[]}"
            }
        });
        assert_eq!(
            extract_agent_message_text(&params).as_deref(),
            Some("{\"translations\":[]}")
        );
    }

    #[test]
    fn parses_translation_payload_and_skips_empty_nuance() {
        let raw = r#"{
            "translations": [
                {
                    "id": 0,
                    "source_lang": "ja",
                    "english": "I'm completely swamped",
                    "nuance": "Literally 'I'd even borrow a cat's paw'.",
                    "skip": false
                },
                {
                    "id": 1,
                    "source_lang": "en",
                    "english": "",
                    "nuance": "   ",
                    "skip": true
                }
            ]
        }"#;
        let parsed = parse_translation_payload(raw).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].english, "I'm completely swamped");
        assert!(parsed[0].nuance.is_some());
        assert!(parsed[1].skip);
        assert!(parsed[1].nuance.is_none());
    }

    #[test]
    fn strips_markdown_code_fences_if_present() {
        let raw = "```json\n{\"translations\":[{\"id\":3,\"source_lang\":\"fr\",\"english\":\"It's pouring cats and dogs\",\"nuance\":null,\"skip\":false}]}\n```";
        let parsed = parse_translation_payload(raw).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, 3);
        assert_eq!(parsed[0].english, "It's pouring cats and dogs");
    }
}
