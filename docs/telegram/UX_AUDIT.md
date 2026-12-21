# Telegram UX audit · Phase 0

Baseline: Matchwise Rust handlers, a direct HTTP Bot API client behind
`TelegramApi`, HTML messages and inline keyboards. This is a source and offline
test audit of private chats. Staff also receives intake from configured sources;
the operator fallback is private and restricted to the configured admin.
Candidate and staff support Persian and English unevenly; operator output is
English. No live Bot API version, client rendering or assistive technology was verified.

The tables follow the Telegram bot UX review template. The last column records
the current recovery gap and, where applicable, a scenario for accepting a later fix.

## Candidate bot

| View / state | User goal | Message / fields | Action + role | Authorized transition | Failure / recovery |
|---|---|---|---|---|---|
| Unlinked chat | Connect to a profile | Invitation guidance | Candidate opens invite or starts onboarding | Redeem valid single-use invite or begin identity flow | Tap an old linked menu after disconnecting: currently a popup; expect connection guidance. |
| Human check | Begin onboarding | Challenge and button | Candidate answers own challenge | Current challenge only | Wrong or expired challenge needs a clear restart. |
| Consent | Decide whether to share data | Notice and accept/decline | Candidate chooses | Consent version controls access; decline stops intake | Check both languages and keep legal copy pending review. |
| Phone | Prove account ownership | Phone entry and skip | Candidate submits their number or continues | Verified ownership or a review path | Persian-only prompts; check English hint and explicit continue-without-phone action. |
| Ownership questions | Verify an existing profile | Private questions | Candidate answers | Advance without revealing whether a stored answer matched | Check question position and Cancel without revealing stored values. |
| Identity review | Know what happens next | Waiting notice | Staff reviews; candidate waits | Only staff can resolve identity review | Waiting copy needs a next step and an explanation of what staff will do. |
| Registration unavailable | Learn whether sign-up is open | Closed or limited notice | Unlinked candidate starts | No draft outside registration policy | Give a route to help. |
| Registration question | Complete or resume intake | Field prompt, options and revision | Candidate answers, skips, moves back or exits | Current wizard revision only | Check section and step position, and resume after pause. |
| Edit section | Change profile answers | Section list and question controls | Linked candidate edits own profile | Updates own editable fields | Expired question controls can tell the person to type /edit; expect an action. |
| Invalid field | Correct an answer | Validation and another prompt | Candidate retries | Invalid data does not advance | Give a usable example and keep previous answers. |
| Template processing | Know whether reading is still underway | Job status; a fixed “(40%)” popup | Candidate submits a template | Apply allowed fields to own draft/profile | Acknowledge a slow job with progress supported by job state. |
| Template result | Continue after reading | Summary or remaining questions | Candidate resumes wizard | Saved data retains provenance rules | Test failed reading and resume without resubmitting a completed job. |
| Review | Check missing or completed answers | Review and edit controls | Candidate confirms or edits sections | Finish only when required fields are valid | Check that incomplete answers stay editable and the final button names the save. |
| Registration complete | Know intake is saved | Completion message | Candidate returns to menu | Draft becomes active after completion | Name what was saved. |
| Cancel | Leave the current flow | Confirmation or next prompt | Candidate cancels own flow | Clears or pauses the active flow as applicable | /cancel reply is Persian-only; check both locales. |
| Home | Find the next task | Nine single-column rows | Linked candidate opens own tools | Open chosen screen | Test action hierarchy: everyday tasks first, data deletion under Settings. |
| Command menu and help | Discover available actions | English command registration and help | Candidate uses a command or alias | Dispatch through the same authorization rules | Check Persian default, English menu and command/menu navigation parity. |
| Profile | See or edit shared answers | Profile summary | Linked candidate opens own profile | Read privacy-filtered fields | Check return to menu and keep sensitive values out. |
| Preferences list | Review current preferences | Unpaged list, remove controls | Candidate manages own preferences | Ownership checked on changes | Exercise 100 rows, Back, paging and the “Nothing set yet” empty state. |
| Preference entry | Set a rule | Field, choices and number prompts | Candidate enters a value | Valid values only | Numeric Skip relies on typed input; check Skip, Cancel and useful limit recovery. |
| Preference removal | Remove an unwanted rule | Remove button | Candidate selects own record | Remove persisted preference | Test repeat tap and an Undo window in a later phase. |
| Photos | See or remove photos | One keyboard with remove controls | Candidate removes own photo | Refuses another profile's photo | Check pagination, empty state, stale ownership and Undo. |
| Photo upload pending | Know if an upload arrived | Acknowledgment updated after download | Consenting candidate uploads | Store accepted files for that profile | Test timeout, retry and failed download without describing a pending photo as saved. |
| Photo save failed | Recover from failure | Persian-only save error | Candidate retries upload | Save only on success | Check the same recovery guidance in English. |
| Introductions list | Find an introduction | Unpaged list; “My matches” in English | Participant opens own introduction | Read permitted match details | Check pagination, the empty explanation, and glossary labels. |
| Introduction card | Decide whether to continue | Card and interest buttons | Participant records their own interest | Lifecycle gates responses by current status | Decline applies on one tap; test confirmation against an intervening state change. |
| Outcomes | Report what happened | Met, conversation, not interested, conclusion | Participant reports for own match | Lifecycle permits only legal transitions | “Not interested” and “We reached a conclusion” apply immediately; check confirmation and double tap. |
| Chats list | Find an open conversation | Unpaged conversation controls | Participant chooses an open chat | Current participant and open relay window | Check empty, expired and large lists. |
| Text with no recipient | Send to the intended person | Picker when needed | Candidate writes free text | A single open introduction currently triggers automatic relay | With one open chat, verify later that recipient choice precedes all relay. |
| Recipient selected | Know who will get the next message | Persian-only picker and routing text | Candidate switches target | Match must still permit relay | Test both languages and explicit Switch chat and Message my matchmaker controls. |
| Introduction chat | Exchange messages safely | Relayed text or media, blocked contact or chat ending notice | Current participant sends | Recheck relay access before delivery | Test translation, closed chat and delivery failure; undelivered relays currently only log. |
| Matchmaker message | Contact staff | Input and acknowledgment | Linked candidate sends to matchmaker | Write to own thread | Name the recipient in acknowledgment; check switch back to chat. |
| Questionnaire list | Find assigned work | Unpaged assignments | Candidate starts or resumes own assignment | Response ownership checked | Check empty, long and expired assignments. |
| Questionnaire question | Answer a scale item | Legend and number buttons | Candidate chooses current answer | Current response/item only | Check stale answers, a pause control and short scale labels. |
| Questionnaire complete | Know answers were recorded | Completion reply | Candidate finishes own response | Complete after the final answer | Check a route back to menu. |
| Activity | See pending or recent activity | May show only the heading | Candidate opens own activity | Read-only | Open an empty account and verify a useful empty state. |
| Settings | Change language or notifications | Overlaps with home using different labels | Candidate changes own settings | Persist the selected preference | Check one shared submenu and localized command registration. |
| Disconnect confirmation | Disconnect this chat | Confirmation controls | Candidate confirms own unlink | Unlink active chat | Check a consequence-specific label and a way to keep the connection. |
| Deletion request | Ask staff to delete data | “Delete my data” and confirmation | Candidate requests deletion | Creates request; does not erase profile | Verify the label and receipt say “request” and distinguish request from completion. |
| Stale or unauthorized callback | Recover from an old or foreign control | Popup only, seven variants noted in plan | Candidate taps expired, malformed or foreign control | Refusal must preserve current state | Exercise button, wizard, introduction, questionnaire, chat and invalid ownership; expect one appropriate recovery action. |
| Unsupported input | Understand what to send | Some non-text inputs receive no guidance | Candidate sends sticker or voice outside chat | Do not persist as valid wizard input | Explain accepted input and how to send it. |
| Handler failure | Know whether to retry or check | Generic apology on unclassified errors; some save errors have specific copy | Candidate waits for result | Failure can occur before or after write | Force each case; expect a reference, safe recovery, and a state check when the write may have landed. Fast handler errors can leave no callback acknowledgment. |

## Staff bot

| View / state | User goal | Message / fields | Action + role | Authorized transition | Failure / recovery |
|---|---|---|---|---|---|
| Home | Find staff tools | Role-dependent areas and placeholder entries | Allowlisted staff opens permitted area | Area access checked by role | Verify every visible area works; “coming soon” entries dead-end. |
| Permission denied | Understand required access | Refusal or silent acknowledgment | Nonmember or insufficient role | No protected read or write | Test role change between render and press; eligible staff need role guidance and Back. |
| Profiles search/list | Find a profile | Search, empty results and page controls | Authorized staff searches | Read permitted results | Verify empty search, expired token and return to search. |
| Profile card | Review, link or invite | Profile summary, invite/link controls | Authorized staff opens record | Validate profile and action permission | Check missing record and separate expiring reveal of protected data. |
| Profile editor | Change fields and preferences | Edit prompts and options | Authorized staff edits existing profile | Validate field and target | Check invalid input and stale controls after switching profiles. |
| Staff photos | Add or remove profile photos | Photo controls and upload prompt | Authorized staff manages target profile | Validate target and photo | Test stale remove and returning after upload failure. |
| Profile deletion | Confirm permanent deletion | Delete and Cancel | Authorized staff confirms profile target | Delete authorized profile | Check target still exists and cancellation preserves data. |
| Find matches | Review ranked candidates | Rules, results pages, score and create actions | Authorized staff chooses rules and candidate | Validate cache token and candidate | Check expired results; distinguish candidate search results from stored Matches. |
| Match queue | Find a match record | Filters, empty state and pages | Authorized staff chooses a record | Read permitted match | Use «تطبیق‌ها» for stored matches; test stale and out-of-range pages. |
| Match card | Advance or annotate a record | Lifecycle actions, notes, hold, outcomes, preview | Authorized staff acts on target match | Lifecycle and role authorize transition | Check repeat tap and a conflicting status change; expired actions need recovery. |
| Match AI and oversight | Inspect agent work | Prompt, analysis, event and undo controls | Permitted staff inspect or undo | Role, event and state restrict changes | «عامل» conflicts with glossary; check obsolete undo and empty/inaccessible data. |
| Agent area | Inspect or steer automation | Agent state and controls | Authorized staff chooses action | Role and gate constrain changes | Check bilingual glossary and status after a failed action. |
| Inbox | Triage incoming work | Messages, requests, invites and duplicates | Authorized staff opens queue item | Item type and role restrict actions | Check empty lists and stale items already resolved elsewhere. |
| Inbox thread | Read, reply or request information | Thread and compose controls | Authorized staff interacts with candidate | Target is the selected profile | Check Cancel, delivery failure and stale thread. |
| Identity review | Link or route a candidate | Proposed targets and review controls | Authorized staff resolves pending account | Review must still be pending | Check a repeat decision after another staff member resolves it. |
| Data request | Resolve or erase | Request detail and deletion confirmation | Authorized staff acts on request | Role and request target checked | Check canceled deletion and stale request. |
| Intake | Track uploads and duplicate reviews | Receipts, batch summaries, retry and review controls | Authorized staff submits or resolves | Bound to intake row or batch and chat | Verify failed and orphan receipts, and repeated retry. |
| Questionnaire management | Assign or inspect responses | Instrument list and score controls | Authorized staff acts on candidate record | Validate profile and assignment | Check duplicate assignment, empty list and permissions for scores. |
| Settings and advanced | Manage configuration and imports | Setting screens, upload prompts and confirmation | Authorized staff selects or confirms changes | Role and staged token checked | Verify input failure, stale staged changes and denied actions. |
| Export warning | Choose whether to export | Warning and confirmation | Authorized staff requests export | Role checked before generating data | Final action should say “Export data”; Cancel creates no export. |
| Durable job | Follow background work | Single status message edited in place | Authorized staff starts or revisits work | Repeat press can reuse existing job | After a timeout, check status rather than enqueueing another job. |
| Ops menu | Read status or control runtime | Ops actions and status messages | Authorized staff selects a control | Operation permissions checked | Test role refusal, stale controls and return to menu. |
| Stale callback or handler failure | Recover safely | Toasts or generic worker error | Staff retries or returns | Deny expired or invalid targets | Test malformed, revoked and expired controls; give actionable recovery and reference IDs. |

## Operator chat

| View / state | User goal | Message / fields | Action + role | Authorized transition | Failure / recovery |
|---|---|---|---|---|---|
| Welcome/help | Learn available controls | English command list | Configured admin sends /start or /help | Read-only | Check both languages and point to staff bot /ops. |
| Unknown /ops command | Learn correct syntax | Reuses welcome text | Admin sends missing or unknown subcommand | No operation | Verify a short command list with descriptions and preferred interface. |
| Status | Inspect runtime | Level, gate, queue and registration data | Admin runs /ops status | Read-only | Check concise counts and timestamp order in both languages. |
| Pause | Stop new model calls | Pause receipt | Admin runs /ops pause | Persist pause | Check repeated pause and receipt against stored state. |
| Resume | Allow model calls again | Resume receipt | Admin runs /ops resume | Clear pause | Check repeated resume and receipt against stored state. |
| Spend | Inspect budget usage | Calls, limits and spend | Admin runs /ops spend | Read-only | Check readable counts and interval labels. |
| Digest | Review recent activity | Runtime digest | Admin runs /ops digest | Read-only | Check empty digest and counts before timestamp. |
| Veto | Cancel a run's scheduled steps | Count and run ID | Admin runs /ops veto with run ID | Cancels applicable scheduled steps | Check invalid ID and repeated veto with no steps left. |
| Failed operation | Know which command failed | “Failed: …” plus escaped implementation error | Admin sees failure after running command | May need to verify operation before retrying | Force an error and check a localized command-specific reference with separate detail. |
| Operational alerts | Notice daemon problems | Alerts in configured chat | Admin reads alert | No command transition | Verify status and delivery in both languages during release testing. |

## Verification and priorities

Start with destination privacy, disputed write outcomes and acknowledgment
coverage. Then address stale recovery, navigation, copy and menu hierarchy.
Review `telegram/{engine,home,registration,match_chat,render,worker,admin}.rs`
and `staff/` when implementing the scenarios above.

The worker claims update IDs before handling and can acknowledge slow callbacks
early. A second deliberate press is a separate update. Fast handler failures
can bypass the normal callback answer; the Phase 0 acknowledgment checks cover
successful dispatch, stale/unknown controls and authorization refusals, not
failure injection or Telegram delivery failures. Text checks allow protocol
replies with no text, including a silent acknowledgment. Callback size checks
apply to emitted fixture keyboards, including UUID-backed controls.

Live acceptance remains open: compare Persian and English in Android, iOS,
Desktop and Web; check right-to-left command placement, long labels, TalkBack
and VoiceOver, and whether labels still make sense without color. No client
accessibility or rendering results are claimed here.
