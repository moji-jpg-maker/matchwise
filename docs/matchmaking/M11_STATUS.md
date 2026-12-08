# M11 status: fast, deterministic profile extraction

"Read with AI" used to be one large model call: every field plus preferences, contradictions, missing
fields and questions in a single request, `max_tokens` 3072, a 600 s timeout, and a whole run that failed
if the JSON came back broken twice. M11 puts a local rule tier in front of it. The rules always run, always
finish, and always return something; the model is optional and is only asked about what the rules left empty.

## Principles
- **The rules never fail.** They are pure Rust in `matchmaking-core`: no I/O, no clock, no randomness. The
  same text gives the same suggestions, and a model that is missing, slow or wrong cannot remove them.
- **Every suggestion quotes the text.** Each rule suggestion's `evidence` is an exact substring of what the
  matchmaker typed. No rewriting, no paraphrasing, no invented span.
- **One reader per field.** A field the rules filled is never sent to the model, so the two tiers cannot
  disagree and nothing is paid for twice.
- **Advisory only.** Every result is still a pending suggestion that a person accepts or rejects. A rule
  entry lands as `Provenance::RuleExtracted`, whose `rank()` is 0, the same as `AiInferred`: it can never
  overwrite an entry a person made.
- **The gate is unchanged.** The rules run on the local text because nothing leaves the computer. The model
  tier keeps the `SYSTEM_RULES` block and the sensitive-field gate exactly as they were;
  `check_gate`/`prepare_for` still guards every model call.

## Pieces
- `matchmaking-core/src/extract_rules.rs` (new):
  - Normalisation folds Persian and Arabic-Indic digits to ASCII, `ي`/`ك` to `ی`/`ک`, unifies ZWNJ variants,
    collapses whitespace and lower-cases, keeping one character per character so an index maps back to the
    original and evidence stays an exact substring.
  - Three matchers, each with a fixed confidence: labelled lines (`0.95`), patterns (`0.85`), keywords
    (`0.75`). Labelled lines work for *any* registry field, including custom ones, by field kind.
  - Default-field patterns in English and Persian: age 16-100, height 120-230 cm (also metres), weight
    35-250 kg, gender, marital status, children and children count (number words one-ten and یک-ده),
    education with longest-match-wins, employment, smoking, religiosity, dates of birth (Gregorian as typed,
    Jalali converted to ISO Gregorian), and city/province/birthplace.
  - Jalali dates of birth are converted by a built-in converter (`matchmaking-core/src/jalaali.rs`, no new
    dependency). `/`, `.` and `-` separate the parts, a two-digit year means `13YY`, the part over 31 is the
    year, and its position decides the order (`1368/1/1` is y/m/d, `1/1/1368` is d/m/y). A date whose parts
    are all 31 or less is skipped; month and day are checked against the month length, including a 30-day leap
    Esfand. A four-digit year of 1900 or later is Gregorian and keeps its `YYYY-MM-DD` value.
  - A partner-clause guard (looking for, seeking, wants a, دنبال, مایل به, همسری, می‌خواهد, ...) drops matches
    that describe the desired partner, so "looking for a woman" never sets the person's own gender. The
    clause starts after the nearest conjunction, so "41 years old and looking for a woman" keeps the age.
  - Two different values for one field make it ambiguous: no suggestion, field reported for the model tier.
  - Skips the four `NEVER_SHARED` identity fields, `Records`, Big Five and runtime score fields. It reads every other field, including ones flagged sensitive, because it runs locally.
  - `extract_with_rules(registry, text, targets, profile)` returns `RuleExtraction { suggestions, ambiguous }`;
    `FieldSuggestion` gained `source: SuggestionSource { Ai, Rule }`, defaulting to `Ai` on deserialisation.
- `matchmaking-core/src/ai.rs`:
  - `slim_extraction_prompt_for` lists only the target fields and asks for
    `{"fields":{KEY:{"value":V,"evidence":"exact words"}}}`; preferences, contradictions, missing fields and
    questions appear only with `with_preferences`.
  - `parse_slim_extraction` reuses the validation of `parse_extraction` and additionally drops any key that
    was not requested.
  - `extract_json_object` tries every opening brace and keeps the largest object that parses, so prose or a
    code fence that itself contains braces no longer hides the reply. A plain parse failing falls back to
    `repair_json`, which escapes raw newlines/tabs inside strings and drops trailing commas. Failures now say
    whether the reply was prose, was cut off, or held an unreadable object.
  - `output_constraint` builds a GBNF grammar and a JSON schema from one spec: choice fields limited to their
    option strings, numbers to a JSON number, booleans to `true`/`false`, keys limited to the targets, and
    evidence capped at 200 characters.
- `frontend/src-tauri/src/ai/backend.rs`: `complete_structured(task, system, user, constraint)`, defaulting to
  `complete_for`. The built-in sidecar gets the grammar, Ollama `format`, OpenAI-compatible
  `response_format: json_schema` with the existing fallback to `json_object` and then plain text, Anthropic
  the prompt only. For DeepSeek-style reasoning models the OpenAI-compatible body also sets
  `reasoning_effort: "none"`, falling back to `chat_template_kwargs: {"thinking": false}` when a server
  rejects the parameter; other model names are sent unchanged. Measured against
  `gapgpt-deepseek-v4.1-flash`: hidden reasoning was 3,877 characters at 1024 tokens and 7,771 at 2048,
  with no visible content; with the switch both strict-schema and plain replies finish with zero reasoning
  characters, and the two intake profiles from the UI parsed in 21-36 s.
- `llama-helper/src/main.rs`: `Request::Generate` accepts `grammar: Option<String>` and, when set, starts the
  sampler chain with `LlamaSampler::grammar`. A grammar that fails to load returns an error response.
- `frontend/src-tauri/src/ai/models.rs`: `TaskProfile::SlimExtraction { fields, with_preferences }` uses
  `min(2048, 128 * fields + 256)` tokens (3072 with preferences) and a 1600 s timeout. On the live model the
  old 1024 cap and the new 2048 cap both ended at `finish_reason=length` with zero visible content, so the
  raise alone does not fix a reasoning model; the thinking switch in `backend.rs` does.
- `frontend/src-tauri/src/ai/service.rs`: `extract_profile` resolves targets (explicit, else the default
  preset, else every eligible field), runs the rules, stores them with `source='rule'`, then — only if a
  session exists and fields remain — calls the model and stores those with `source='ai'`. It reports
  `llm_status` (`ok`, `skipped_nothing_left`, `unavailable`, `failed`), `llm_error`, `rule_count`, `ai_count`
  and `timings { rules_ms, llm_ms }`. A failed gate or a failed call keeps the rule results. An answer the
  parser rejects is retried once even when the backend enforces a structured format, because a reply can still
  be cut off or wrapped in prose.
- `frontend/src-tauri/src/ai/commands.rs`, `intake_commands.rs`: `fields` and `with_preferences` on
  `ai_extract_profile` and `ai_preview_extraction` (the preview shows the slim prompt that would really be
  sent, or says nothing will be); `preset_id` on the intake run. Bulk intake now runs the rules for every
  entry even when the gate is closed.
- Migration `20261110000000_add_extraction_presets.sql`: `mm_ai_suggestions.source TEXT NOT NULL DEFAULT 'ai'`
  (existing rows keep reading as AI suggestions) and `mm_extraction_presets`. Saving a preset as default
  clears the flag on the others; unknown keys are filtered on read. Three commands, audited by name and field
  count only.
- UI: preset dropdown, per-run field checklist, the preferences checkbox seeded from the preset, a `rules` or
  `AI` badge per suggestion, a status line ("9 found by rules in 4 ms · AI read 3 fields in 8 s", or
  "AI unavailable: ..."). The button stays enabled with AI off and reads "Read"/"خواندن". A presets editor
  lives in the shared AI settings. English and Persian strings for all of it.

## Verified here
- `cargo test -p matchmaking-core`: 140 passed across all suites, including the 18 in
  `tests/extract_rules.rs`.
- `cargo test -p matchmaking-core --release --test extract_rules`: 18 passed. The 20k-character timing test
  is in this suite; measured on this machine it reads a 20 020-character entry in about 5 ms, and a dense
  Persian entry of the same length in about 10 ms, against the 20 ms budget.
- Golden corpus: 30 fixtures in `matchmaking-core/tests/fixtures/extraction`, precision 1.000, recall 0.864.
  The test fails below 0.98 precision.
- `cargo test -p llama-helper`: 4 passed, including the structural check of the embedded grammar (single
  `root` first, unique names, every referenced symbol defined, evidence capped at 200, an untargeted field
  absent).
- `cargo test --lib ai::` outside the sandbox: **51 passed**. In the sandbox 48 pass and the 3 loopback HTTP
  tests fail with `PermissionDenied`, as before this work.
- `cargo check --lib --tests` in `frontend/src-tauri`: clean.
- `pnpm tsc --noEmit` in `frontend/`: clean.
- Covered by tests: each matcher in English and Persian including Persian digits and number words; the
  preference guard; longest-match education; conflict to ambiguous; range rejection; labelled lines for a
  custom field of each kind; evidence is always an exact substring; determinism; the slim prompt listing only
  targets and never a field the rules filled; the parser dropping unrequested keys and fake evidence; a
  provider error leaving rule suggestions in place with `llm_status=failed`; a closed gate meaning rules only,
  no model call; a rule suggestion accepted as `RuleExtracted`; preset CRUD with a single default and unknown
  keys filtered; an intake batch with AI off still producing rule suggestions; a preview with the gate closed
  explaining itself instead of showing a prompt.

## Not verified
- **No real model was run.** Every model-side test uses a scripted stand-in. The manual comparison the plan
  asks for — built-in Qwen 3.5 4B on 10 real notes, old versus new wall time and prompt/output characters from
  `mm_ai_log` — has not been done. So the 96-tokens-per-field budget, the 1600 s timeout and whether a real
  model obeys the grammar are all unmeasured.
- How much a real grammar slows generation in the sidecar.
- The AI panel and the presets editor were type-checked, not opened. The dropdown, the checklist, the badges
  and the status line have not been exercised in a running app.
- The 3 loopback HTTP tests, which need a normal machine (they pass outside this sandbox).
- The rule corpus is 34 anonymised samples. Recall is 0.925 and precision is 1.000: the rules still leave
  free-form occupation or lifestyle text to the model tier, but Jalali dates of birth are now read locally.

## Differences from the plan
- The rule tier was made faster than the first draft without changing behaviour: the searched string is
  joined once per run instead of per scan, the city/province and number-word sweeps are skipped unless their
  trigger literal is present, and the clause walk compares characters instead of allocating a string per step.
  The budget is not weakened; the test still asserts 20 ms in release.
- The grammar is produced in Rust by `output_constraint` and sent to the sidecar per request; nothing is
  hardcoded there. But llama.cpp only parses a grammar once a model is loaded, and `llama-cpp-2 =0.1.146`
  exports no parse entry point, so the sidecar test cannot run a real parse. It instead checks a copy of the
  generated grammar, byte for byte, against the structural invariants a parse would reject.

## Checklist for a person with a real machine
1. Settings, AI: download Qwen 3.5 4B, save, and confirm the badge reads Ready.
2. Open a profile with notes, press Read with AI off. Suggestions should appear in milliseconds with a
   `rules` badge and the status line should name only the rule time.
3. Turn AI on and press Read again. Only the fields the rules missed should reach the model; the status line
   should show both times and both counts.
4. Run the same notes through the old build and the new one and compare `mm_ai_log`: wall time, prompt
   characters, output characters.
5. Turn the preferences checkbox on and confirm the run is slower and preferences appear as suggestions.
6. Save a preset as default, reopen the panel, and confirm it is preselected and its field list is applied.
7. Stop the sidecar mid-run and confirm the rule suggestions are still returned and the status line says the
   model failed.
8. Run `cargo test --lib ai::` outside the sandbox; expect no failures.

## Tests
`matchmaking-core/tests/extract_rules.rs`, `matchmaking-core/tests/fixtures/extraction/` (52 samples),
`frontend/src-tauri/src/ai/tests.rs`, `llama-helper/src/main.rs` (grammar invariants).

## M11.1
The M11.1 work is split into twelve vertical phases on `feat/m11-two-tier-extraction`: seven on the rule
tier, then five on profile photos. Phases 1–10 are committed; this section covers the photo track so far —
storage and its commands, the profile and intake UI, and the Telegram intake that fills the queue the
downloader will drain.

### What changed in the rule tier (phases 1–6)
- Number reading takes the first run of digits only, so «۲ خواهر و ۱ برادر» is one sibling line and sums to
  3 instead of concatenating to 21; a siblings label sums the «N خواهر» and «M برادر» numbers.
- Labels go through `clean_label`: emoji, variation selectors, ZWJ, bullets, `*`, `-` and leading numbering
  are stripped, bracketed text and a trailing «خودم»/«شما»/«من» are dropped, ZWNJ folds to a space, ي/ك fold
  and spaces collapse — after which the label must still match exactly. `LABEL_ALIASES` maps the English and
  Persian spellings a form actually uses, and one alias may name several fields
  («استان و شهر محل سکونت» fills both province and city).
- `full_name` is read by the rules; `phone` and `telegram_username` are still skipped.
- A labelled line with nothing after the colon takes the following lines up to the next labelled line,
  capped at `MAX_VALUE_CHARS`. Bracketed asides, photo markers and partner blocks are ignored.
- Line ownership records the label spans and the value each field owns; a pattern or keyword hit inside
  another field's value or inside a label span is dropped, so «بازنشسته» on the father's line never becomes
  the person's employment and «مذهبی» inside a label never becomes a value.
- Labelled values become field values at confidence 0.95: exact option or synonym first, then the longest
  synonym inside the value; education takes the highest level (also for keyword hits, so it is no longer
  ambiguous); children count also suggests `has_children`; ranges apply to labelled ages, heights and
  weights; a city that is also a province fills both, and «X، Y» is read as province then city.
- Persian dates of birth are converted by the built-in `jalaali.rs` (no new dependency): `/`, `.` and `-`
  separate the parts, a two-digit year means `13YY`, the part over 31 is the year and its position decides
  the order, and month and day are checked against the month length including the leap Esfand. Persian
  digits are folded before parsing, so `۱/۱/۶۸`, `۱۳۶۸/۱/۱` and `1368/1/1` all give `1989-03-21` at 0.95.
  Gregorian dates keep their `YYYY-MM-DD` value.
- `PARTNER_MARKERS` gained «همسرم» and «تمایل دارم», so «مشخصاتی که تمایل دارم همسرم داشته باشد» starts a
  partner block rather than filling the person's own fields.

### Phase 7: the full sample
- `matchmaking-core/tests/fixtures/extraction/fa-form-full.json` is the anonymised 32-line intake form: an
  emoji-decorated Persian questionnaire with a bracketed aside, a partner block and a photo marker.
- It expects 23 values: `full_name`, `age` 37, `date_of_birth` `1989-03-21` from «۱/۱/۶۸», `education`
  master (from a two-degree line), `occupation`, `height_cm` 165, `weight_kg` 64, `religiosity` moderate,
  `marital_status` never_married from «ندارم», `children_count` 0 and `has_children` false,
  `siblings_count` 2 from «۲ خواهر», father and mother occupation, `birthplace`, `family_origin`,
  `health_notes`, `smoking` never from «خیر», `financial_situation`, `city` and `province` both Tehran from
  the combined label, `about` from the multiline psychological section, and `partner_preferences` from the
  partner block.
- It expects nothing else: no `gender` (left to the AI tier) and no `employment_status` (the form does not
  state one). The partner block is read only into `partner_preferences`: its heading maps to that field, so
  it is ignored for every other field and captured through a dedicated path that bypasses the partner-clause
  guard. The test also asserts the field set is exactly the expected one and that every piece of evidence is
  an exact substring.
- `NEVER_SHARED` is now exactly the four identity fields (`full_name`, `telegram_username`, `phone`,
  `telegram_phone`);
  `date_of_birth` is no longer hard-blocked, so it is card/AI eligible (it stays out of the default card
  fields). `llm_eligible`/`llm_targets` still exclude the four identity fields, records, Big Five and
  runtime score fields; `ai/tests.rs` pins that a model is never asked for the identity fields even when the
  matchmaker selects them.
- `CLAUDE.md` records the label-cleaner/alias convention and the line-ownership rule next to the rest of the
  rule-tier constraints.

### Phase 8: photo storage and commands
- Migration `20261111000000_add_profile_photos.sql` adds `mm_profile_photos`: a row describes one photo and
  says who owns it, while the bytes stay on disk under `app_data_dir/mm_photos/<profile_id>/`. The table
  cascades on profile delete and carries two uniqueness rules: `(profile_id, sha256)` keeps the same picture
  once per person, and `(profile_id, position)` stops two photos sharing a slot, so display order does not
  depend on `created_at`.
- `photo_repo.rs` holds the storage rules: `infer` decides the format from the leading bytes, so a `.jpg`
  that is not a JPEG is refused; only JPEG, PNG and WebP are accepted; the limits are 10 MB per file and ten
  photos per profile, pending rows included. A file is written to a temporary name and renamed into place,
  so an interrupted write cannot leave a truncated photo. Rejections are short codes (`unreadable`,
  `too_large`, `not_image`, `duplicate`, `limit`) rather than messages, so the UI can translate them.
- The three commands are `mm_profile_photos`, `mm_add_profile_photos` (several paths at once) and
  `mm_delete_profile_photo`. Each checks that the profile exists first. The audit log records counts only —
  `"2 photos"`, not a file name, path or hash, because a photo's name can be identifying.
- `mm_delete_profile` now also removes the profile's photo folder. FK enforcement is off at runtime, as it is
  for `mm_ai_log` and `mm_intake_notes`, so the photo rows are deleted explicitly rather than left to the
  cascade.
- Photos are stored exactly as received: no resizing, no re-encoding, no EXIF removal. Nothing here turns a
  photo into a profile field.
- `photo_tests.rs` covers format detection, a byte-for-byte copy, duplicates under another name or format,
  non-images, empty and missing files, the 10 MB ceiling (and a file exactly at it), the ten-photo limit with
  ordering and slot reuse after a delete, folder removal on profile delete, and a name that tries to escape
  the photo folder.

### Phase 9: photos in the UI
- `PhotosPanel` sits on the profile page. Thumbnails go through `convertFileSrc`, which the existing asset
  protocol scope (`$APPDATA/**`) already covers, so the panel is read-only over the files the backend owns.
  The header shows `n of 10`, and "Add photos" is disabled at the limit.
- A thumbnail that is still `pending` or `failed` shows a placeholder with the state (and "failed" once the
  downloader gives up) rather than a broken image. A photo that arrived through Telegram carries a
  `Telegram` badge, so an upload and an arrival are not silently mixed.
- "Add photos" opens the system picker through the already-initialised dialog plugin
  (`mm_pick_photo_files`, filtered to `jpg`/`jpeg`/`png`/`webp`) and allows several files at once. The
  picker returns paths; the bytes never cross into the web view.
- Rejections come back as codes from phase 8 and are translated on the client in one place
  (`lib/photo-rejections.ts`): not an image, over 10 MB, already on the profile, the profile already has ten.
  Partial success is normal: the files that were stored are added and the rest are named in a warning.
- Deleting takes a second press on the same thumbnail, which shows an inline "Delete this photo?" with
  Delete and Cancel. The dialog plugin keeps the confirmation in the page rather than a system modal.
- Each parsed report row on the intake page gets an "Add photos" button beside "Open", so a photo can be
  attached to the profile that row created without leaving the batch.
- English and Persian strings live in `photosPanel.*` in both catalogs; the i18n parity check covers them.

### Phase 10: Telegram intake
- `Message` now carries `photo`, `document`, `caption` and `media_group_id`. A photo arrives as a list of
  sizes; the bot keeps the largest, by file size and then by pixel count. Telegram recompresses anything it
  delivers as a photo into a JPEG, so those rows are recorded as `image/jpeg` without asking.
- An image sent as a document (a file, not a photo) is accepted when its declared type is exactly
  `image/jpeg`, `image/png` or `image/webp`. Any other document gets "I can only take photos". The file name
  is dropped in both cases: it can identify the sender, and the format is re-checked from the bytes when the
  file is downloaded, not from what the sender claimed.
- A photo is only stored for someone who is linked and has agreed to the notice. Unlinked senders get the
  usual invitation and unconsented ones get the consent prompt, so an unlinked two-photo album gets one
  invitation rather than two.
- The row is written `pending` with the Telegram file id and `source = "telegram"`, and nothing else: no
  bytes, no name, no hash, no caption. The downloader in phase 11 fills in the rest. Captions are ignored —
  a photo is stored as it arrives, so a caption would be a second, unchecked way into the profile.
- An album reaches the bot as one update per photo. The first photo spends the album's single reply and the
  first photo that is actually kept leaves the album's single `📷` line in the inbox, so two photos give one
  "thank you" and one inbox line. The two are tracked separately, so a refused first photo does not consume
  the inbox line the rest of the album should still leave. The record lives in memory, capped at 500 albums:
  losing it on a restart can only mean a second reply, never a lost photo.
- A resend of a file id already on the profile is skipped before the count is checked, so resending at the
  limit is not told the profile is full. The limits themselves are the phase 8 ones: 10 MB per file and ten
  photos per profile, pending rows included. Over-size files get their own message.
- `CONSENT_VERSION` goes from 1 to 2, because photos are now kept and nobody agreed to that under version 1.
  A link still on version 1 is asked again and stores nothing until it agrees. The consent notice and
  `/help` both gained a photo line, in English and Persian.
- The audit row is `telegram_photo` with `"1 photo"` — a count, never a file id, name, path or hash.
- `telegram::tests` covers a consented photo waiting for download with exactly one audit row and no stored
  caption, a photo before consent storing nothing, a version-1 consent being asked again, an album answered
  and noted once (including from an unlinked chat and when its first photo is a resend), non-image and
  oversize files refused without a row, and the tenth photo as the limit.

### Phase 11: Telegram download worker
- `TelegramApi` gains `get_file` (Telegram's `getFile`, returning a `FileInfo` with the server path and size) and
  `download_file` (a GET on the file server). Every error path in both, including the connection error whose
  text carries the request URL and a JSON error body, goes through the same token redaction as the other calls.
- After each batch of updates the poll loop calls `download_pending_photos`, which takes up to ten `pending`
  rows. Each file is checked for size (10 MB), then from its bytes with `infer` (JPEG, PNG or WebP only), then
  against the hashes the profile already has. A repeat deletes the pending row so it holds no slot; anything
  else is saved through `PhotoStore` and the row becomes `ready` with its name, size, hash and detected type.
- A failure counts as an attempt in the new `download_attempts` column (migration
  `20261111010000_add_photo_download_attempts.sql`); the third one marks the row `failed`, which the photos
  panel already shows. A rate limit or a 401 stops the round and costs no attempt, so throttling cannot fail a
  photo. Nothing logs a file id, name, hash or Telegram path.
- `TelegramRuntime::start` takes the photos folder; `tg_start` passes `app_data_dir/mm_photos`.
- Tests (8 new in `telegram::tests`): JPEG, PNG and WebP downloaded through the fake API and stored; non-image
  bytes ending `failed` after exactly three rounds with nothing on disk; a transient error retried and then
  succeeding; a rate limit using no attempt; a duplicate not taking a slot; an oversize file refused; the
  token absent from `get_file` and `download_file` errors; and the request URLs and error bodies against the
  stand-in server.

### Verified here
- `cargo test -p matchmaking-core`: 167 passed across all suites, 24 of them in `tests/extract_rules.rs`.
- `cargo test -p matchmaking-core --release --test extract_rules`: 24 passed. The 20 020-character entry
  costs about 15 ms for a first call in a fresh process and about 5.5 ms once warm, against the 20 ms budget.
  The check is flaky on a cold process with this machine under load: the first call occasionally lands at
  20–25 ms, and HEAD does the same (25–63 ms observed), so this is measurement noise rather than a
  regression; 20 consecutive warm runs passed.
- Golden corpus: 52 fixtures, precision 1.000, recall 0.939 (108 of 115 expected values). The new fixture
  adds no false positive, and the earlier aliases fixture still resolves.
- `cargo test --manifest-path frontend/src-tauri/Cargo.toml --lib`: 394 passed, 9 of them in
  `mm::photo_tests`. The 17 failures are the loopback/network tests that cannot bind a socket in this sandbox
  (`PermissionDenied`), the same set as before this work. The `telegram::` module holds 36 tests: 8 are new
  in phase 10 and 35 pass, the 36th being the socket test counted among the 17.
- Phase 9: `npx tsc --noEmit` is clean, `check-i18n` reports both catalogs in sync (1765 keys), and
  `check-invoke-handlers` finds `mm_pick_photo_files` registered.
- Phase 10 touched no frontend TypeScript, so the typecheck was not re-run for it.

### Still open
- Phase 12 is not started: the privacy check (photos absent from prompts, field exports and intro cards) and
  the manual album test.
- The manual checks in the plan — sending a two-photo album from Telegram and seeing it on the profile page
  and in the inbox — need a real Telegram bot and a running app.

### Phase 11 verification
- `cargo test --manifest-path frontend/src-tauri/Cargo.toml --lib` in the sandbox: 401 passed, 18 failed. The
  failures are the socket tests that cannot bind here (`PermissionDenied`), the 17 known ones plus the new
  stand-in server test. Run outside the sandbox, `telegram::` passes in full (45 tests).
- `matchmaking-core` is untouched, and so is the frontend, so neither was re-run.
