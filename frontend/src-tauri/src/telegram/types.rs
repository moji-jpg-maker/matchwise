//! The small part of the Telegram Bot API this app uses.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
pub struct Update {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<Message>,
    /// A post in a channel the bot is an admin of. Intake reads these from an allowlisted channel.
    #[serde(default)]
    pub channel_post: Option<Message>,
    #[serde(default)]
    pub callback_query: Option<CallbackQuery>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Message {
    pub message_id: i64,
    pub reply_to_message: Option<MessageRef>,
    /// When the message was posted, in unix seconds. The intake windows are measured by it.
    #[serde(default)]
    pub date: i64,
    #[serde(default)]
    pub from: Option<User>,
    pub chat: Chat,
    #[serde(default)]
    pub text: Option<String>,
    /// The sizes Telegram offers for one photo, smallest first. The bot asks for the largest.
    #[serde(default)]
    pub photo: Option<Vec<PhotoSize>>,
    #[serde(default)]
    pub voice: Option<Voice>,
    #[serde(default)]
    pub entities: Vec<MessageEntity>,
    #[serde(default)]
    pub caption_entities: Vec<MessageEntity>,
    #[serde(default)]
    pub document: Option<Document>,
    /// Text that came with a photo or document. Photos are stored as they are, so captions are not read.
    #[serde(default)]
    pub caption: Option<String>,
    /// Photos sent together (an album) share this id and arrive as one update each.
    #[serde(default)]
    pub media_group_id: Option<String>,
    /// A phone number the person shared with the bot through a contact button.
    #[serde(default)]
    pub contact: Option<Contact>,
    /// Where a forwarded message came from, when Telegram tells us.
    #[serde(default)]
    pub forward_origin: Option<ForwardOrigin>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MessageRef {
    pub message_id: i64,
}

/// The origin of a forwarded message, as Telegram's `forward_origin` object.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ForwardOrigin {
    /// `channel`, `user` or `hidden_user`.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub chat: Option<Chat>,
    #[serde(default)]
    pub message_id: Option<i64>,
    #[serde(default)]
    pub date: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Voice {
    pub file_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MessageEntity {
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Contact {}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PhotoSize {
    pub file_id: String,
    #[serde(default)]
    pub width: i64,
    #[serde(default)]
    pub height: i64,
    #[serde(default)]
    pub file_size: Option<i64>,
}

/// A file sent as a document. An image sent this way is still a photo; anything else is refused.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Document {
    pub file_id: String,
    /// A stable id for the file's contents, shared by every upload of the same file. Telegram may omit it; callers
    /// fall back to `file_id`.
    #[serde(default)]
    pub file_unique_id: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub file_size: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct User {
    pub id: i64,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub first_name: Option<String>,
    #[serde(default)]
    pub language_code: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CallbackQuery {
    pub id: String,
    pub from: User,
    #[serde(default)]
    pub message: Option<Message>,
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ButtonStyle {
    Primary,
    Success,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineButton {
    pub text: String,
    pub callback_data: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<ButtonStyle>,
}

pub type Keyboard = Vec<Vec<InlineButton>>;

pub fn button(text: impl Into<String>, data: impl Into<String>) -> InlineButton {
    let callback_data = data.into();
    assert!((1..=64).contains(&callback_data.len()), "invalid Telegram callback byte length");
    InlineButton { text: text.into(), callback_data, style: None }
}

pub fn primary(text: impl Into<String>, data: impl Into<String>) -> InlineButton {
    InlineButton { style: Some(ButtonStyle::Primary), ..button(text, data) }
}

pub fn success(text: impl Into<String>, data: impl Into<String>) -> InlineButton {
    InlineButton { style: Some(ButtonStyle::Success), ..button(text, data) }
}

pub fn danger(text: impl Into<String>, data: impl Into<String>) -> InlineButton {
    InlineButton { style: Some(ButtonStyle::Danger), ..button(text, data) }
}

/// What the bot wants to do in response to an update. The caller performs these against the real API (or a test double).
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    ReplyKeyboard { chat_id: i64, text: String, markup: ReplyKeyboardMarkup },
    RelayMedia { chat_id: i64, sender: super::repo::Link, match_id: String, voice: bool, file_id: String, caption: String, keyboard: Keyboard },
    RelayText { chat_id: i64, sender: super::repo::Link, match_id: String, text: String, keyboard: Keyboard },
    Send { chat_id: i64, text: String, keyboard: Option<Keyboard> },
    /// A message that also removes an earlier reply keyboard (for example the phone-sharing button).
    RemoveKeyboard { chat_id: i64, text: String },
    /// Stop the spinner on a tapped button, optionally with a short toast.
    AnswerCallback { id: String, text: Option<String> },
    /// Replace (Some) or remove (None) the buttons of an earlier message.
    EditMarkup { chat_id: i64, message_id: i64, keyboard: Option<Keyboard> },
    /// Replace the whole text (and buttons) of a message the bot sent earlier.
    Edit { chat_id: i64, message_id: i64, text: String, keyboard: Option<Keyboard> },
    /// Remove a message the bot sent earlier.
    Delete { chat_id: i64, message_id: i64 },
    /// Upload a file as a Telegram document (for example a report export).
    Document { chat_id: i64, bytes: Vec<u8>, filename: String, caption: String },
    /// The staff home or ops menu. Edited in place when an earlier menu is known (`Some`), otherwise sent and its
    /// id remembered so the next one edits in place.
    Menu { chat_id: i64, message_id: Option<i64>, text: String, keyboard: Keyboard },
    /// Send a profile's photos before an introduction card or preview. The worker resolves the ids against the
    /// photo table and the local store.
    SendPhotos { chat_id: i64, profile_id: String, photo_ids: Vec<String> },
    /// An intake receipt: sent once and remembered (`queue_id`), then edited in place as the bundle advances.
    /// `final_` marks a terminal state (created, failed, orphan), which the status pump always delivers.
    Receipt { chat_id: i64, queue_id: i64, message_id: Option<i64>, text: String, keyboard: Option<Keyboard>, final_: bool },
    /// The one summary message for a document batch. Sent by the worker, which then points every row in the batch
    /// (`key_prefix`) at that message so later rows edit it in place.
    BatchReceipt { chat_id: i64, key_prefix: String, text: String, keyboard: Option<Keyboard>, final_: bool },
    /// The one acknowledgment for a photo or album. The worker sends it, then records its id on the photos so the
    /// downloader can edit it to "saved" or "please resend" once the bytes are in.
    PhotoAck { chat_id: i64, media_group_id: Option<String>, photo_ids: Vec<String>, text: String },
    /// The one status message for a durable staff job. Sent once and its id stored on the job (`job_id`), then edited
    /// in place as the job advances. A repeat press re-shows this same message instead of starting a second job.
    JobStatus { chat_id: i64, job_id: i64, text: String, keyboard: Option<Keyboard> },
    CandidateJobStatus { chat_id: i64, job_id: i64, text: String },
    /// A short-lived message (a revealed value) the worker records and a sweeper deletes after the delay.
    Ephemeral { chat_id: i64, text: String, delete_after_secs: i64 },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReplyButton {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon_custom_emoji_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReplyKeyboardMarkup {
    pub keyboard: Vec<Vec<ReplyButton>>,
    pub is_persistent: bool,
    pub resize_keyboard: bool,
    pub one_time_keyboard: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_field_placeholder: Option<String>,
}

impl Reply {
    pub fn text(chat_id: i64, text: impl Into<String>) -> Reply {
        Reply::Send { chat_id, text: text.into(), keyboard: None }
    }
    pub fn with_keyboard(chat_id: i64, text: impl Into<String>, keyboard: Keyboard) -> Reply {
        Reply::Send { chat_id, text: text.into(), keyboard: Some(keyboard) }
    }
    pub fn remove_keyboard(chat_id: i64, text: impl Into<String>) -> Reply {
        Reply::RemoveKeyboard { chat_id, text: text.into() }
    }
    pub fn photos(chat_id: i64, profile_id: impl Into<String>, photo_ids: Vec<String>) -> Reply {
        Reply::SendPhotos { chat_id, profile_id: profile_id.into(), photo_ids }
    }
    pub fn edit(chat_id: i64, message_id: i64, text: impl Into<String>, keyboard: Option<Keyboard>) -> Reply {
        Reply::Edit { chat_id, message_id, text: text.into(), keyboard }
    }
    pub fn delete(chat_id: i64, message_id: i64) -> Reply {
        Reply::Delete { chat_id, message_id }
    }
    pub fn document(chat_id: i64, bytes: Vec<u8>, filename: impl Into<String>, caption: impl Into<String>) -> Reply {
        Reply::Document { chat_id, bytes, filename: filename.into(), caption: caption.into() }
    }
    pub fn menu(chat_id: i64, message_id: Option<i64>, text: impl Into<String>, keyboard: Keyboard) -> Reply {
        Reply::Menu { chat_id, message_id, text: text.into(), keyboard }
    }
}
