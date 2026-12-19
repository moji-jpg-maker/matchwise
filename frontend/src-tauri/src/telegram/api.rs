//! Talking to Telegram. The bot logic never touches the network: it depends on [`TelegramApi`], which has an
//! HTTP implementation for production and is trivially replaced in tests.

use super::render::fit_html;
use super::types::{Keyboard, Reply, Update};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum TgError {
    /// The token is wrong or was revoked (HTTP 401).
    Unauthorized,
    /// The user blocked the bot or deleted the chat (HTTP 403).
    Forbidden,
    /// Another process is polling this bot with the same token (HTTP 409).
    Conflict,
    /// Too many requests; wait this long.
    RateLimited { retry_after_secs: u64 },
    /// Telegram rejected the request itself; retrying will not help.
    BadRequest(String),
    /// Connection problem or timeout; worth retrying.
    Network(String),
    Other(String),
}

impl std::fmt::Display for TgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TgError::Unauthorized => write!(f, "Telegram rejected the bot token"),
            TgError::Forbidden => write!(f, "the person blocked the bot or left the chat"),
            TgError::Conflict => write!(f, "another process is polling this bot"),
            TgError::RateLimited { retry_after_secs } => write!(f, "rate limited, retry in {retry_after_secs}s"),
            TgError::BadRequest(m) => write!(f, "Telegram rejected the request: {m}"),
            TgError::Network(m) => write!(f, "network problem: {m}"),
            TgError::Other(m) => write!(f, "{m}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BotInfo {
    pub id: i64,
    pub username: String,
}

/// What Telegram says about a file before it is fetched: where to get it and how big it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub file_id: String,
    /// The path on Telegram's file server. It is only meaningful together with the bot token.
    pub file_path: String,
    /// `None` when Telegram did not say.
    pub file_size: Option<i64>,
}

#[async_trait]
pub trait TelegramApi: Send + Sync {
    async fn get_me(&self) -> Result<BotInfo, TgError>;
    async fn get_updates(&self, offset: i64, timeout_secs: u32) -> Result<Vec<Update>, TgError>;
    async fn send_message(&self, chat_id: i64, html: &str, keyboard: Option<&Keyboard>) -> Result<i64, TgError>;
    async fn send_reply(&self, chat_id: i64, html: &str, keyboard: Option<&Keyboard>, _reply_to: i64) -> Result<i64, TgError> {
        self.send_message(chat_id, html, keyboard).await
    }
    /// Send a message with a reply keyboard whose button asks Telegram to share the person's phone number.
    async fn send_contact_request(&self, chat_id: i64, html: &str, button_text: &str, extra_button: Option<&str>) -> Result<i64, TgError> {
        let _ = (button_text, extra_button);
        self.send_message(chat_id, html, None).await
    }
    /// Send a message and remove any reply keyboard the chat still shows.
    async fn send_remove_keyboard(&self, chat_id: i64, html: &str) -> Result<i64, TgError> {
        self.send_message(chat_id, html, None).await
    }
    /// Send one photo already known to Telegram by its `file_id`.
    async fn send_voice(&self, _chat_id: i64, _file_id: &str, _caption: &str, _keyboard: &Keyboard) -> Result<i64, TgError> {
        Err(TgError::Other("Voice delivery is unavailable".into()))
    }

    async fn send_relay_photo(&self, _chat_id: i64, _file_id: &str, _caption: &str, _keyboard: &Keyboard) -> Result<i64, TgError> {
        Err(TgError::Other("Photo relay is unavailable".into()))
    }

    async fn send_photo(&self, chat_id: i64, file_id: &str) -> Result<(), TgError> {
        let _ = (chat_id, file_id);
        Ok(())
    }
    /// Upload photo bytes that Telegram does not have yet.
    async fn send_photo_bytes(&self, chat_id: i64, bytes: Vec<u8>, mime: &str) -> Result<(), TgError> {
        let _ = (chat_id, bytes, mime);
        Ok(())
    }
    /// Send 2–10 photos already known to Telegram as one album.
    async fn send_media_group(&self, chat_id: i64, file_ids: &[String]) -> Result<(), TgError> {
        let _ = (chat_id, file_ids);
        Ok(())
    }
    async fn answer_callback(&self, id: &str, text: Option<&str>) -> Result<(), TgError>;
    /// Show a chat action ("typing", "upload_document", …) while work runs. Telegram clears it after a few
    /// seconds, so callers renew it. Purely cosmetic: a failure is ignored, and test doubles need not implement it.
    async fn send_chat_action(&self, chat_id: i64, action: &str) -> Result<(), TgError> {
        let _ = (chat_id, action);
        Ok(())
    }
    async fn edit_markup(&self, chat_id: i64, message_id: i64, keyboard: Option<&Keyboard>) -> Result<(), TgError>;
    async fn set_commands(&self) -> Result<(), TgError>;
    /// Replace the whole text (and buttons) of a message the bot sent. Used to edit a menu in place.
    async fn edit_message_text(&self, chat_id: i64, message_id: i64, html: &str, keyboard: Option<&Keyboard>) -> Result<(), TgError> {
        let _ = (chat_id, message_id, html, keyboard);
        Ok(())
    }
    /// Remove a message the bot sent.
    async fn delete_message(&self, chat_id: i64, message_id: i64) -> Result<(), TgError> {
        let _ = (chat_id, message_id);
        Ok(())
    }
    /// Upload a file (for example a report export) as a Telegram document.
    async fn send_document(&self, chat_id: i64, bytes: Vec<u8>, filename: &str, caption: &str) -> Result<(), TgError> {
        let _ = (chat_id, bytes, filename, caption);
        Ok(())
    }
    /// Set the command menu shown in one chat only.
    async fn set_chat_commands(&self, chat_id: i64, commands: &[(&str, &str)]) -> Result<(), TgError> {
        let _ = (chat_id, commands);
        Ok(())
    }
    /// Remove the default-scope command menu (the per-chat menus stay).
    async fn clear_default_commands(&self) -> Result<(), TgError> {
        Ok(())
    }
    /// Where to fetch a file. Telegram only accepts files up to 20 MB this way; a larger one answers `BadRequest`.
    async fn get_file(&self, file_id: &str) -> Result<FileInfo, TgError>;
    /// Fetch a file already located with [`TelegramApi::get_file`]. The bytes are exactly what Telegram serves.
    async fn download_file(&self, file: &FileInfo) -> Result<Vec<u8>, TgError>;
}

/// Perform one reply. Errors for purely cosmetic actions (a toast, button clean-up) are ignored by the caller.
pub async fn perform(api: &dyn TelegramApi, reply: &Reply) -> Result<(), TgError> {
    match reply {
        Reply::RelayMedia { .. } | Reply::RelayText { .. } => perform_relay(api, reply).await.map(|_| ()),
        Reply::Send { chat_id, text, keyboard } => {
            api.send_message(*chat_id, &fit_html(text, super::render::MAX_MESSAGE_CHARS), keyboard.as_ref()).await.map(|_| ())
        }
        Reply::RequestContact { chat_id, text, button_text, extra_button } => {
            api.send_contact_request(*chat_id, text, button_text, extra_button.as_deref()).await.map(|_| ())
        }
        Reply::RemoveKeyboard { chat_id, text } => api.send_remove_keyboard(*chat_id, text).await.map(|_| ()),
        Reply::AnswerCallback { id, text } => api.answer_callback(id, text.as_deref()).await,
        Reply::EditMarkup { chat_id, message_id, keyboard } => api.edit_markup(*chat_id, *message_id, keyboard.as_ref()).await,
        Reply::Edit { chat_id, message_id, text, keyboard } => {
            api.edit_message_text(*chat_id, *message_id, &fit_html(text, super::render::MAX_MESSAGE_CHARS), keyboard.as_ref()).await
        }
        Reply::Delete { chat_id, message_id } => api.delete_message(*chat_id, *message_id).await,
        Reply::Document { chat_id, bytes, filename, caption } => api.send_document(*chat_id, bytes.clone(), filename, caption).await,
        Reply::Menu { chat_id, message_id, text, keyboard } => match message_id {
            Some(id) => api.edit_message_text(*chat_id, *id, &fit_html(text, super::render::MAX_MESSAGE_CHARS), Some(keyboard)).await,
            None => api.send_message(*chat_id, &fit_html(text, super::render::MAX_MESSAGE_CHARS), Some(keyboard)).await.map(|_| ()),
        },
        // Photos are resolved by the worker, which has the local store; nothing to do here.
        Reply::SendPhotos { .. } => Ok(()),
        // Receipts are delivered by the worker so it can remember the message id; nothing to do here.
        Reply::Receipt { .. } => Ok(()),
        // Batch summaries are delivered by the worker so it can point every row at the message; nothing to do here.
        Reply::BatchReceipt { .. } => Ok(()),
        // Photo acknowledgments are delivered by the worker so it can record the message id on the photos.
        Reply::PhotoAck { .. } => Ok(()),
        // Job status messages are delivered by the worker so it can record the message id on the job.
        Reply::JobStatus { .. } | Reply::CandidateJobStatus { .. } => Ok(()),
        // Ephemeral messages are delivered by the worker so it can record them for the sweeper.
        Reply::Ephemeral { chat_id, text, .. } => api.send_message(*chat_id, &fit_html(text, super::render::MAX_MESSAGE_CHARS), None).await.map(|_| ()),
    }
}

pub(super) async fn perform_relay(api: &dyn TelegramApi, reply: &Reply) -> Result<i64, TgError> {
    match reply {
        Reply::RelayText { chat_id, text, keyboard, .. } => {
            api.send_message(*chat_id, &fit_html(text, super::render::MAX_MESSAGE_CHARS), Some(keyboard)).await
        }
        Reply::RelayMedia { chat_id, voice, file_id, caption, keyboard, .. } => {
            let caption = fit_html(caption, 1024);
            if *voice { api.send_voice(*chat_id, file_id, &caption, keyboard).await }
            else { api.send_relay_photo(*chat_id, file_id, &caption, keyboard).await }
        }
        _ => unreachable!("expected a relay reply"),
    }
}

pub struct HttpTelegramApi {
    client: reqwest::Client,
    base: String,
    token: String,
}

impl HttpTelegramApi {
    pub fn new(token: &str) -> Self {
        Self::with_base("https://api.telegram.org", token)
    }

    /// `base` is configurable so tests can talk to a local stand-in server.
    pub fn with_base(base: &str, token: &str) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(45)) // longer than the 25s long-poll
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client");
        Self { client, base: base.trim_end_matches('/').to_string(), token: token.to_string() }
    }

    /// Error text must never contain the token: request URLs do.
    fn redact(&self, s: String) -> String {
        s.replace(&self.token, "<token>")
    }

    async fn call(&self, method: &str, body: Value) -> Result<Value, TgError> {
        let url = format!("{}/bot{}/{}", self.base, self.token, method);
        let resp = self.client.post(&url).json(&body).send().await.map_err(|e| TgError::Network(self.redact(e.to_string())))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| TgError::Network(self.redact(e.to_string())))?;
        let json: Value = serde_json::from_str(&text).map_err(|_| TgError::Other(format!("unexpected response (HTTP {status})")))?;
        if json.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            return Ok(json.get("result").cloned().unwrap_or(Value::Null));
        }
        let code = json.get("error_code").and_then(|v| v.as_i64()).unwrap_or(status.as_u16() as i64);
        let desc = json.get("description").and_then(|v| v.as_str()).unwrap_or("unknown error").to_string();
        // Editing a message with identical text is a no-op, not a failure.
        if code == 400 && desc.to_lowercase().contains("message is not modified") {
            return Ok(Value::Null);
        }
        Err(match code {
            401 => TgError::Unauthorized,
            403 => TgError::Forbidden,
            409 => TgError::Conflict,
            429 => TgError::RateLimited {
                retry_after_secs: json.pointer("/parameters/retry_after").and_then(|v| v.as_u64()).unwrap_or(5),
            },
            400 => TgError::BadRequest(self.redact(desc)),
            _ => TgError::Other(self.redact(format!("{code}: {desc}"))),
        })
    }

    async fn call_multipart(&self, method: &str, form: reqwest::multipart::Form) -> Result<Value, TgError> {
        let url = format!("{}/bot{}/{}", self.base, self.token, method);
        let resp = self.client.post(&url).multipart(form).send().await.map_err(|e| TgError::Network(self.redact(e.to_string())))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| TgError::Network(self.redact(e.to_string())))?;
        let json: Value = serde_json::from_str(&text).map_err(|_| TgError::Other(format!("unexpected response (HTTP {status})")))?;
        if json.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            return Ok(json.get("result").cloned().unwrap_or(Value::Null));
        }
        let code = json.get("error_code").and_then(|v| v.as_i64()).unwrap_or(status.as_u16() as i64);
        let desc = json.get("description").and_then(|v| v.as_str()).unwrap_or("unknown error").to_string();
        Err(match code {
            401 => TgError::Unauthorized,
            403 => TgError::Forbidden,
            409 => TgError::Conflict,
            429 => TgError::RateLimited {
                retry_after_secs: json.pointer("/parameters/retry_after").and_then(|v| v.as_u64()).unwrap_or(5),
            },
            400 => TgError::BadRequest(self.redact(desc)),
            _ => TgError::Other(self.redact(format!("{code}: {desc}"))),
        })
    }

    /// Fetch bytes from the file server. The response is not JSON, and a failure can be JSON: Telegram answers a
    /// missing file with its usual error body and a 404. Either way the text must not contain the token.
    async fn download(&self, file_path: &str) -> Result<Vec<u8>, TgError> {
        let url = format!("{}/file/bot{}/{}", self.base, self.token, file_path.trim_start_matches('/'));
        let resp = self.client.get(&url).send().await.map_err(|e| TgError::Network(self.redact(e.to_string())))?;
        let status = resp.status();
        let body = resp.bytes().await.map_err(|e| TgError::Network(self.redact(e.to_string())))?;
        match status.as_u16() {
            200 => Ok(body.to_vec()),
            401 => Err(TgError::Unauthorized),
            403 => Err(TgError::Forbidden),
            404 => Err(TgError::BadRequest(self.redact("the file is no longer on Telegram".into()))),
            429 => Err(TgError::RateLimited { retry_after_secs: 5 }),
            _ => {
                let text = String::from_utf8_lossy(&body).to_string();
                let desc = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v.get("description").and_then(|d| d.as_str()).map(str::to_string))
                    .unwrap_or_else(|| format!("unexpected response (HTTP {status})"));
                Err(TgError::Other(self.redact(desc)))
            }
        }
    }
}

fn markup(keyboard: Option<&Keyboard>) -> Value {
    json!({ "inline_keyboard": keyboard.cloned().unwrap_or_default() })
}

#[async_trait]
impl TelegramApi for HttpTelegramApi {
    async fn get_me(&self) -> Result<BotInfo, TgError> {
        let r = self.call("getMe", json!({})).await?;
        Ok(BotInfo {
            id: r.get("id").and_then(|v| v.as_i64()).unwrap_or(0),
            username: r.get("username").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        })
    }

    async fn get_updates(&self, offset: i64, timeout_secs: u32) -> Result<Vec<Update>, TgError> {
        let r = self
            .call("getUpdates", json!({ "offset": offset, "timeout": timeout_secs, "allowed_updates": ["message", "callback_query"] }))
            .await?;
        // One malformed update must not stop the others: parse individually and skip what we cannot read.
        let items = r.as_array().cloned().unwrap_or_default();
        Ok(items.into_iter().filter_map(|u| serde_json::from_value::<Update>(u).ok()).collect())
    }

    async fn send_message(&self, chat_id: i64, html: &str, keyboard: Option<&Keyboard>) -> Result<i64, TgError> {
        let mut body = json!({ "chat_id": chat_id, "text": html, "parse_mode": "HTML", "disable_web_page_preview": true });
        if let Some(k) = keyboard {
            body["reply_markup"] = markup(Some(k));
        }
        let r = self.call("sendMessage", body).await?;
        Ok(r.get("message_id").and_then(|v| v.as_i64()).unwrap_or(0))
    }

    async fn send_reply(&self, chat_id: i64, html: &str, keyboard: Option<&Keyboard>, reply_to: i64) -> Result<i64, TgError> {
        let mut body = json!({
            "chat_id": chat_id, "text": html, "parse_mode": "HTML", "disable_web_page_preview": true,
            "reply_parameters": { "message_id": reply_to, "allow_sending_without_reply": true }
        });
        if let Some(keyboard) = keyboard {
            body["reply_markup"] = markup(Some(keyboard));
        }
        let result = self.call("sendMessage", body).await?;
        Ok(result.get("message_id").and_then(|value| value.as_i64()).unwrap_or(0))
    }

    async fn send_contact_request(&self, chat_id: i64, html: &str, button_text: &str, extra_button: Option<&str>) -> Result<i64, TgError> {
        let mut keyboard = vec![json!([{ "text": button_text, "request_contact": true }])];
        if let Some(extra) = extra_button {
            keyboard.push(json!([{ "text": extra }]));
        }
        let body = json!({
            "chat_id": chat_id,
            "text": html,
            "parse_mode": "HTML",
            "reply_markup": {
                "keyboard": keyboard,
                "resize_keyboard": true,
                "one_time_keyboard": true
            }
        });
        let r = self.call("sendMessage", body).await?;
        Ok(r.get("message_id").and_then(|v| v.as_i64()).unwrap_or(0))
    }

    async fn send_remove_keyboard(&self, chat_id: i64, html: &str) -> Result<i64, TgError> {
        let body = json!({
            "chat_id": chat_id,
            "text": html,
            "parse_mode": "HTML",
            "reply_markup": { "remove_keyboard": true }
        });
        let r = self.call("sendMessage", body).await?;
        Ok(r.get("message_id").and_then(|v| v.as_i64()).unwrap_or(0))
    }

    async fn send_photo(&self, chat_id: i64, file_id: &str) -> Result<(), TgError> {
        self.call("sendPhoto", json!({ "chat_id": chat_id, "photo": file_id })).await.map(|_| ())
    }

    async fn send_voice(&self, chat_id: i64, file_id: &str, caption: &str, keyboard: &Keyboard) -> Result<i64, TgError> {
        let sent = self.call("sendVoice", json!({ "chat_id": chat_id, "voice": file_id, "caption": caption, "parse_mode": "HTML", "reply_markup": markup(Some(keyboard)) })).await?;
        Ok(sent["message_id"].as_i64().unwrap_or(0))
    }

    async fn send_relay_photo(&self, chat_id: i64, file_id: &str, caption: &str, keyboard: &Keyboard) -> Result<i64, TgError> {
        let sent = self.call("sendPhoto", json!({ "chat_id": chat_id, "photo": file_id, "caption": caption, "parse_mode": "HTML", "reply_markup": markup(Some(keyboard)) })).await?;
        Ok(sent["message_id"].as_i64().unwrap_or(0))
    }

    async fn send_photo_bytes(&self, chat_id: i64, bytes: Vec<u8>, mime: &str) -> Result<(), TgError> {
        let extension = match mime {
            "image/png" => "png",
            "image/webp" => "webp",
            _ => "jpg",
        };
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(format!("photo.{extension}"))
            .mime_str(mime)
            .map_err(|e| TgError::Other(self.redact(e.to_string())))?;
        let form = reqwest::multipart::Form::new().text("chat_id", chat_id.to_string()).part("photo", part);
        self.call_multipart("sendPhoto", form).await.map(|_| ())
    }

    async fn send_media_group(&self, chat_id: i64, file_ids: &[String]) -> Result<(), TgError> {
        let media: Vec<Value> = file_ids.iter().map(|id| json!({ "type": "photo", "media": id })).collect();
        self.call("sendMediaGroup", json!({ "chat_id": chat_id, "media": media })).await.map(|_| ())
    }

    async fn answer_callback(&self, id: &str, text: Option<&str>) -> Result<(), TgError> {
        let mut body = json!({ "callback_query_id": id });
        if let Some(t) = text {
            body["text"] = json!(t);
        }
        self.call("answerCallbackQuery", body).await.map(|_| ())
    }

    async fn send_chat_action(&self, chat_id: i64, action: &str) -> Result<(), TgError> {
        self.call("sendChatAction", json!({ "chat_id": chat_id, "action": action })).await.map(|_| ())
    }

    async fn edit_markup(&self, chat_id: i64, message_id: i64, keyboard: Option<&Keyboard>) -> Result<(), TgError> {
        self.call("editMessageReplyMarkup", json!({ "chat_id": chat_id, "message_id": message_id, "reply_markup": markup(keyboard) }))
            .await
            .map(|_| ())
    }

    async fn set_commands(&self) -> Result<(), TgError> {
        let commands = json!([
            {"command": "menu", "description": "Open the menu"},
            {"command": "template", "description": "Copy the profile template"},
            {"command": "profile", "description": "See your profile"},
            {"command": "edit", "description": "Complete or change your profile"},
            {"command": "preferences", "description": "What you are looking for"},
            {"command": "matches", "description": "Your introductions"},
            {"command": "chats", "description": "Switch conversations"},
            {"command": "questionnaires", "description": "Questionnaires from your matchmaker"},
            {"command": "status", "description": "Where things stand"},
            {"command": "settings", "description": "Notifications and privacy"},
            {"command": "help", "description": "How this works"}
        ]);
        self.call("setMyCommands", json!({ "commands": commands })).await.map(|_| ())
    }

    async fn edit_message_text(&self, chat_id: i64, message_id: i64, html: &str, keyboard: Option<&Keyboard>) -> Result<(), TgError> {
        let mut body = json!({ "chat_id": chat_id, "message_id": message_id, "text": html, "parse_mode": "HTML", "disable_web_page_preview": true });
        if let Some(k) = keyboard {
            body["reply_markup"] = markup(Some(k));
        }
        self.call("editMessageText", body).await.map(|_| ())
    }

    async fn delete_message(&self, chat_id: i64, message_id: i64) -> Result<(), TgError> {
        self.call("deleteMessage", json!({ "chat_id": chat_id, "message_id": message_id })).await.map(|_| ())
    }

    async fn send_document(&self, chat_id: i64, bytes: Vec<u8>, filename: &str, caption: &str) -> Result<(), TgError> {
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str("application/octet-stream")
            .map_err(|e| TgError::Other(self.redact(e.to_string())))?;
        let mut form = reqwest::multipart::Form::new().text("chat_id", chat_id.to_string()).part("document", part);
        if !caption.is_empty() {
            form = form.text("caption", caption.to_string());
        }
        self.call_multipart("sendDocument", form).await.map(|_| ())
    }

    async fn set_chat_commands(&self, chat_id: i64, commands: &[(&str, &str)]) -> Result<(), TgError> {
        let commands: Vec<Value> = commands.iter().map(|(cmd, desc)| json!({ "command": cmd, "description": desc })).collect();
        self.call("setMyCommands", json!({ "commands": commands, "scope": { "type": "chat", "chat_id": chat_id } })).await.map(|_| ())
    }

    async fn clear_default_commands(&self) -> Result<(), TgError> {
        self.call("deleteMyCommands", json!({ "scope": { "type": "default" } })).await.map(|_| ())
    }

    async fn get_file(&self, file_id: &str) -> Result<FileInfo, TgError> {
        let r = self.call("getFile", json!({ "file_id": file_id })).await?;
        let file_path = r.get("file_path").and_then(|v| v.as_str()).ok_or_else(|| TgError::BadRequest("Telegram gave no path for the file".into()))?;
        Ok(FileInfo {
            file_id: r.get("file_id").and_then(|v| v.as_str()).unwrap_or(file_id).to_string(),
            file_path: file_path.to_string(),
            file_size: r.get("file_size").and_then(|v| v.as_i64()),
        })
    }

    async fn download_file(&self, file: &FileInfo) -> Result<Vec<u8>, TgError> {
        self.download(&file.file_path).await
    }
}
