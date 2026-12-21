# Telegram glossary

| Concept | English | فارسی | Usage |
|---|---|---|---|
| Human matchmaker | matchmaker | مشاور | Replace «مچ‌میکر» and «مچ میکر». |
| Candidate introduction | introduction | معرفی | Use “Introductions” for the list instead of “My matches”. |
| Chat with the other candidate | chat | گفتگو | Name the recipient when the matchmaker is another possible destination. |
| Candidate activity | Activity | فعالیت‌ها | Use for the activity screen and its menu entry. |
| Data deletion request | Request data deletion | درخواست حذف داده‌ها | The candidate requests deletion; staff performs it later. |
| Disconnect candidate chat | Disconnect this chat | قطع اتصال این گفتگو | Refers to disconnecting Telegram from the profile, not ending an introduction chat. |
| Staff match records | Matches | تطبیق‌ها | Staff concept; replace «افراد متناسب» where it means match records. |
| Staff AI assistant | Agent | دستیار هوشمند | Replace «عامل» in staff UI. |

Use sentence case and concrete action labels. Errors should say what happened
and give a next step. Place slash commands at the end of Persian sentences or
on their own line. Keep the consent text as-is pending legal review.

The root [ux-writing.json](../../ux-writing.json) records preferred labels and
unambiguous variants. Review context-sensitive terms in rendered Rust output:
the generic UX writing checker does not extract Telegram's Rust strings.
