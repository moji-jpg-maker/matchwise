# Matchwise Privacy Notice (DRAFT -- needs review before any real use)

> Persian translation pending: this notice is English only. The in-app cloud AI consent text has a Persian draft (`CLOUD_CONSENT_TEXT_FA`) that needs legal review.

This draft describes how the code currently behaves. It is not legal advice; have it reviewed for your jurisdiction
(for example GDPR if you handle EU residents' data) before collecting real profiles.

- **Storage.** Profile and application data is stored locally on the device running Matchwise.
  The database is encrypted at rest (SQLCipher); its key is kept in the operating system's credential store, or supplied through the `MATCHWISE_DB_KEY` environment variable. Backups and exports are not yet encrypted separately.
- **Telemetry.** Matchwise sends no analytics. The inherited analytics code has been disabled and is scheduled for removal.
- **AI providers.** AI is off by default. A model on this computer (for example Ollama) keeps data on your machine. A provider outside this computer needs an explicit, recorded consent;
  free text is then sent exactly as written, so names, phone numbers, e-mail addresses, @handles, links and dates in it reach the provider. Only the four identity fields that are never shared (full name,
  Telegram username, phone, Telegram phone) are left out; every other stored field — including date of birth, health, finances, religion, children and questionnaire scores — is sent. The exact text sent to a cloud provider is kept in a
  local log for 30 days. A model only suggests: nothing it returns changes a profile or a score until you accept it, and accepted values are marked as AI-suggested.
- **Messaging.** If you enable the Telegram bot, anything sent to or from it passes through Telegram's infrastructure. Candidates must accept a short privacy notice before the bot does anything,
  can stop messages (/stop), unlink (/unlink) or ask for deletion (/forget), and the bot never shows contact information or scores. An introduction shows the other person anonymously (no first name)
  and only the facts you chose to share. Messages sent while an introduction chat is selected go to the other
  candidate in that chat. Choose “Message my matchmaker” to send a message to your matchmaker instead.
  The bot token is kept in the operating system's credential store.
- **Sensitive data.** Profiles can include religion, health, family, and financial information. Collect it only with consent and a clear purpose.
- **Questionnaires.** Scores from personality or other questionnaires are stored, are not shown to the candidate in the bot, and are shared in introductions only when the matchmaker selects them. AI context includes them. They describe self-reported tendencies and are not clinical assessments. A response and the scores it wrote can be deleted.
- **Deletion.** Data deletion, consent management, and audit logging are planned features.
