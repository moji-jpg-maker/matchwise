# Telegram bottom menu

The bottom menu opens a fresh message for each destination. Inline buttons remain on the message for actions, paging, and deeper navigation. Send `/menu` to open the overview and restore the bottom menu. Staff see the sections allowed by their current role.

Telegram sends the same plain text for a keyboard button as for typing the label. All bottom menu labels in English and Persian, including retired labels registered in the bot's menu spec, are reserved text for that bot. A full match after digit and whitespace normalization opens the destination instead of answering a prompt or sending a chat message. Candidate menu labels also return the active introduction chat to the matchmaker.

The desktop Telegram panel accepts a custom emoji ID for each destination and bot. Empty fields keep text-only buttons. Telegram allows custom emoji on buttons sent to private chats if the bot owner has Telegram Premium or the bot has an additional username purchased on Fragment. If Telegram rejects an icon, Matchwise retries the menu with text only and displays the result in the panel. After fixing the IDs or eligibility, save the icon settings again to retry.

Before release, run the following on a test bot:

| Client | Checks |
| --- | --- |
| Android | English and Persian order, two columns on a narrow screen, keyboard visibility, TalkBack labels |
| iOS | English and Persian order, two columns on a narrow screen, keyboard visibility, VoiceOver labels |
| Desktop and Web | English and Persian layout, fresh destination messages, inline edits, language changes |
| Older client | Menu can be reopened using Telegram's keyboard toggle or `/menu` if the client ignores persistence |

On each client, check text-only buttons and buttons with configured icons. On the test bots, also check a menu label during a prompt, a candidate disconnect, and the staff menu and permissions after a role change.

After release, watch `matchwise_telegram_bottom_menu_taps_total`, `matchwise_telegram_menu_relay_blocks_total`, and `matchwise_telegram_menu_icon_fallbacks_total` alongside existing Telegram response metrics.
