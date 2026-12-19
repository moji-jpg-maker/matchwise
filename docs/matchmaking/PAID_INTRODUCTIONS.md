# Paid Telegram introductions

After both candidates accept, the candidate bot opens an anonymous relay for 72 hours by default. Set `[introductions].chat_window_hours` in `matchwise.toml`, `MATCHWISE_CHAT_WINDOW_HOURS` in the environment, or `introductions.chat_window_hours` in runtime overrides to change both the initial length and staff extensions.

Reply to a relayed message to go straight to that conversation. Other messages go to the active conversation. Use `/chats` to switch between matches and your matchmaker. Conversation labels use age and city when those fields are shared on the introduction card.

Staff can open the mutual interest and payment alerts in the staff inbox, review text and captions in a transcript, and confirm payments handled outside Matchwise. The bot queues both candidates' Telegram contacts and outcome buttons after both confirmations.

The bot checks text and captions for contact details. Local ASR to screen voice notes and OCR to screen the contents of photos are future work. The staff transcript shows the type and caption of media messages.

For staff alerts to reach armanadmin (85021561), that account must send `/start` to the staff bot. Telegram currently returns “chat not found” for that chat.

The deploy script stops the service before archiving the entire data directory. The archive includes any remaining SQLite `-wal` and `-shm` files inside that directory.
