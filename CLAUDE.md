# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

**Matchwise** is a privacy-first, AI-assisted matchmaking desktop platform for human matchmakers. It is a fork of the
MIT-licensed Meetily meeting assistant (see `LICENSE.md`); the Tauri desktop shell, Rust core, SQLite persistence and LLM
provider layer are inherited, and meeting-specific features (audio capture, transcription) are being phased out or repurposed.
Planning docs: `docs/matchmaking/PLAN.md` (roadmap) and `docs/matchmaking/M0_AUDIT.md` (fork audit and cleanup status).

1. **Frontend**: Tauri desktop app, Next.js + TypeScript in `frontend/src/`
2. **Rust app core**: `frontend/src-tauri/` (Tauri commands/events, sqlx + SQLite, LLM orchestration)
3. **`matchmaking-core/`**: pure-Rust domain engine (field registry, profiles with provenance, three-valued rule engine).
   It must not depend on Tauri, SQLite, Telegram, or any LLM provider. Build/test it with `cargo test -p matchmaking-core`.
   The engine half of the intended flow is written: `mm_find_matches` scores one profile against every active profile
   and returns a ranked list. Intake exists too: `app/intake` posts a corpus to `ai_intake_batch`, which splits it into
   entries, creates one profile per entry, keeps the raw text beside each profile and runs the extraction pipeline on
   every one of them (rules always, the model one entry at a time when the gate is open).
4. **`frontend/src-tauri/src/mm/`**: persistence (`repository.rs`, runtime sqlx queries) and `mm_*` Tauri commands wrapping the core; UI in `frontend/src/app/profiles`, `profile` and `components/matchmaking`. Partner preferences compile to rules (`matchmaking-core/src/preferences.rs`); do not add a second matching code path. Rule sets live in `mm_rule_sets`/`mm_rule_set_versions` (immutable versions) and are edited in `app/rule-set`; the TypeScript `Expr` types must stay serde-compatible with `matchmaking-core/src/expr.rs` (a contract test covers this). Scoring lives in `matchmaking-core/src/scoring.rs` (rule `group` = dimension); the UI types in `types/matchmaking.ts` must match its JSON. Match records use the state machine in `matchmaking-core/src/lifecycle.rs`: add transitions there, never in the UI. Free-text reasons and notes stay in `mm_match_events`/`mm_match_notes`; `mm_audit_log` must never contain them. Telegram code lives in `frontend/src-tauri/src/telegram/` behind the `TelegramApi` trait: the engine returns `Reply` values and never touches the network; anything shown to a candidate must go through `render.rs` (HTML-escaped) and may never contain sensitive stored values, scores, rules or contact details. Add bot behaviour with a conversation test in `telegram/tests.rs`. AI: `matchmaking-core/src/ai.rs` decides what a model may see and how its answers are validated; `src-tauri/src/ai/` calls models only through `LlmBackend` after `settings::check_gate`. A model output may only ever become a stored *suggestion* or a stored *analysis*, unless it is applied through a policy-checked agent tool (`matchmaking-core/src/autonomy.rs`, `decide()`), which records the change with actor `agent`, keeps `Provenance` rank 0 and never overwrites a person's value; never apply it to a profile, score or status any other way, never send identifiers or `NEVER_SHARED` fields, and add a test in `ai/tests.rs` for any new prompt. Reading free text is two tiers, and both produce suggestions only. The rule tier (`matchmaking-core/src/extract_rules.rs`) is pure, local and deterministic: it normalises Persian/Arabic-Indic digits, ي/ك to ی/ک and ZWNJ variants, keeps a map back to the original text so every `evidence` is an exact substring of what the matchmaker typed, never touches `NEVER_SHARED` or `Records` fields, skips matches inside a partner-preference clause ("looking for", "دنبال", "همسری" …), and turns two different values for one field into `ambiguous` instead of picking one. Do not add a matcher that cannot meet those rules; add a fixture under `matchmaking-core/tests/fixtures/extraction/`. Labels go through `clean_label` and the built-in `LABEL_ALIASES` table, never a new ad-hoc spelling list: cleaning strips emoji, bullets and numbering, drops bracketed text and a trailing «خودم»/«شما»/«من», and folds ZWNJ and ي/ك, after which a label must still match exactly — an alias may name more than one field, because «استان و شهر محل سکونت» fills both. Line ownership runs after matching: the label spans and the value spans of labelled lines are recorded, and a pattern or keyword hit that falls inside another field's value or inside a label span is dropped, so «بازنشسته» on the father's line never becomes the person's own employment. Confidence is by matcher type (0.95 labelled line, 0.85 pattern, 0.75 keyword); keep it tied to the matcher, not to a guess. `Provenance::RuleExtracted` ranks like `AiInferred` (0) and can never overwrite a person's value. The LLM tier only ever receives the fields the rules left empty (`llm_targets`), is constrained by `output_constraint` (GBNF for the built-in model, a JSON schema for the others), and its failure keeps the rule suggestions. Questionnaires: instruments are immutable versions (`mm_instruments`), their evidence record is mandatory, scores are sensitive fields with `Provenance::Questionnaire`, and a custom instrument must never be labelled validated. Never reproduce a psychometric instrument whose wording and licence you cannot verify; say so in its evidence record.

### Matchwise conventions
- Missing information is `Unknown`, never silently treated as pass or fail.
- AI-inferred values must carry `Provenance::AiInferred`; values read by the local rules carry
  `Provenance::RuleExtracted`, which ranks the same. Neither may overwrite user/matchmaker data.
- Profile data is sensitive: no telemetry, no hard-coded endpoints, the database is SQLCipher-encrypted with a key held in the OS credential store (`database/encryption.rs`; `MATCHWISE_DB_KEY` override), cloud-LLM calls need explicit consent.
- Inherited Meetily code is being removed in stages; do not build new features on `analytics/`, the updater, or license code.
- Phases 2-5 (learned ranking, web/mobile/API ecosystem) are deferred and out of scope. Do not build toward them.
  The agentic assistant is M12 (`docs/matchmaking/M12_STATUS.md`); build it only phase by phase, and every agent action
  goes through `autonomy::decide` and records its actor.

### Telegram UI writing

Use the [Telegram glossary](docs/telegram/GLOSSARY.md) and `ux-writing.json`.
Use sentence case, name the action on buttons, and give errors a next step.
Verify Rust-rendered copy in conversation tests.

### Download progress events
- Built-in model downloads emit `builtin-ai-download-progress` with `{model, progress 0-100, downloaded_mb, total_mb, speed_mbps, status, error?}`; `status` is `downloading`, `completed`, `error` or `cancelled`.
- `completed` is emitted only after validation finishes, so the UI must not treat `progress >= 100` as done. Filter events by `model`.
- Use `lib/download-progress.ts` for the state transitions and `components/ui/progress.tsx` for the bar (it clamps and exposes `role="progressbar"`).

### Key Technology Stack
- **Desktop App**: Tauri 2.x (Rust) + Next.js 14 + React 18
- **Audio Processing**: Rust (cpal, whisper-rs, professional audio mixing)
- **Transcription**: Whisper.cpp / whisper-rs and Parakeet paths in the Tauri app
- **App API Surface**: Tauri commands and events, not a separate FastAPI service
- **LLM Integration**: Ollama (local), Claude, Groq, OpenRouter

## Essential Development Commands

### Frontend Development (Tauri Desktop App)

**Location**: `/frontend`

```bash
# macOS Development
./clean_run.sh              # Clean build and run with info logging
./clean_run.sh debug        # Run with debug logging
./clean_build.sh            # Production build

# Windows Development
clean_run_windows.bat       # Clean build and run
clean_build_windows.bat     # Production build

# Manual Commands
pnpm install                # Install dependencies
pnpm run dev                # Next.js dev server (port 3118)
pnpm run tauri:dev          # Full Tauri development mode
pnpm run tauri:build        # Production build

# GPU-Specific Builds (for testing acceleration)
pnpm run tauri:dev:metal    # macOS Metal GPU
pnpm run tauri:dev:cuda     # NVIDIA CUDA
pnpm run tauri:dev:vulkan   # AMD/Intel Vulkan
pnpm run tauri:dev:cpu      # CPU-only (no GPU)
```

### Legacy Backend Archive

**Location**: `/backend`

The Python/FastAPI backend, Docker setup, and standalone whisper-server scripts are archived for historical reference and migration context only. Do not use them for current development, new installs, production deployments, or issue triage for the supported app.

The archived FastAPI service had unauthenticated, development-oriented CORS behavior. Treat that behavior as obsolete legacy context, not as a supported production API.

### Service Endpoints
- **Frontend Dev**: http://localhost:3118

## High-Level Architecture

### Tauri Desktop Architecture

```
┌─────────────────────────────────────────────────────────────────┐
│                    Frontend (Tauri Desktop App)                  │
│  ┌──────────────────┐  ┌─────────────────┐  ┌────────────────┐ │
│  │   Next.js UI     │  │  Rust Backend   │  │ Whisper Engine │ │
│  │  (React/TS)      │←→│  (Audio + IPC)  │←→│  (Local STT)   │ │
│  └──────────────────┘  └─────────────────┘  └────────────────┘ │
│         ↑ Tauri Events           ↑ Audio Pipeline               │
└─────────────────────────────────────────────────────────────────┘
```

The current app does not require a separate FastAPI tier. Meeting persistence, local transcription, and summary orchestration are handled through the Rust/Tauri core.

### Audio Processing Pipeline (Critical Understanding)

The audio system has **two parallel paths** with different purposes:

```
Raw Audio (Mic + System)
         ↓
┌────────────────────────────────────────────────────────────┐
│              Audio Pipeline Manager                         │
│  (frontend/src-tauri/src/audio/pipeline.rs)                │
└─────────────┬──────────────────────────┬───────────────────┘
              ↓                          ↓
    ┌─────────────────┐        ┌─────────────────────┐
    │ Recording Path  │        │ Transcription Path  │
    │ (Pre-mixed)     │        │ (VAD-filtered)      │
    └─────────────────┘        └─────────────────────┘
              ↓                          ↓
    RecordingSaver.save()      WhisperEngine.transcribe()
```

**Key Insight**: The pipeline performs **professional audio mixing** (RMS-based ducking, clipping prevention) for recording, while simultaneously applying **Voice Activity Detection (VAD)** to send only speech segments to Whisper for transcription.

### Audio Device Modularization (Recently Completed)

**Context**: The audio system was refactored from a monolithic 1028-line `core.rs` file into focused modules. See [AUDIO_MODULARIZATION_PLAN.md](AUDIO_MODULARIZATION_PLAN.md) for details.

```
audio/
├── devices/                    # Device discovery and configuration
│   ├── discovery.rs           # list_audio_devices, trigger_audio_permission
│   ├── microphone.rs          # default_input_device
│   ├── speakers.rs            # default_output_device
│   ├── configuration.rs       # AudioDevice types, parsing
│   └── platform/              # Platform-specific implementations
│       ├── windows.rs         # WASAPI logic (~200 lines)
│       ├── macos.rs           # ScreenCaptureKit logic
│       └── linux.rs           # ALSA/PulseAudio logic
├── capture/                   # Audio stream capture
│   ├── microphone.rs          # Microphone capture stream
│   ├── system.rs              # System audio capture stream
│   └── core_audio.rs          # macOS ScreenCaptureKit integration
├── pipeline.rs                # Audio mixing and VAD processing
├── recording_manager.rs       # High-level recording coordination
├── recording_commands.rs      # Tauri command interface
└── recording_saver.rs         # Audio file writing
```

**When working on audio features**:
- Device detection issues → `devices/discovery.rs` or `devices/platform/{windows,macos,linux}.rs`
- Microphone/speaker problems → `devices/microphone.rs` or `devices/speakers.rs`
- Audio capture issues → `capture/microphone.rs` or `capture/system.rs`
- Mixing/processing problems → `pipeline.rs`
- Recording workflow → `recording_manager.rs`

### Rust ↔ Frontend Communication (Tauri Architecture)

**Command Pattern** (Frontend → Rust):
```typescript
// Frontend: src/app/page.tsx
await invoke('start_recording', {
  mic_device_name: "Built-in Microphone",
  system_device_name: "BlackHole 2ch",
  meeting_name: "Team Standup"
});
```

```rust
// Rust: src/lib.rs
#[tauri::command]
async fn start_recording<R: Runtime>(
    app: AppHandle<R>,
    mic_device_name: Option<String>,
    system_device_name: Option<String>,
    meeting_name: Option<String>
) -> Result<(), String> {
    // Implementation delegates to audio::recording_commands
}
```

**Event Pattern** (Rust → Frontend):
```rust
// Rust: Emit transcript updates
app.emit("transcript-update", TranscriptUpdate {
    text: "Hello world".to_string(),
    timestamp: chrono::Utc::now(),
    // ...
})?;
```

```typescript
// Frontend: Listen for events
await listen<TranscriptUpdate>('transcript-update', (event) => {
  setTranscripts(prev => [...prev, event.payload]);
});
```

### Whisper Model Management

**Model Storage Locations**:
- **Development**: `frontend/models/`
- **Production (macOS)**: `~/Library/Application Support/Meetily/models/`
- **Production (Windows)**: `%APPDATA%\Meetily\models\`

**Model Loading** (frontend/src-tauri/src/whisper_engine/whisper_engine.rs):
```rust
pub async fn load_model(&self, model_name: &str) -> Result<()> {
    // Automatically detects GPU capabilities (Metal/CUDA/Vulkan)
    // Falls back to CPU if GPU unavailable
}
```

**GPU Acceleration**:
- **macOS**: Metal + CoreML (automatically enabled)
- **Windows/Linux**: CUDA (NVIDIA), Vulkan (AMD/Intel), or CPU
- Configure via Cargo features: `--features cuda`, `--features vulkan`

## Critical Development Patterns

### 1. Audio Buffer Management

**Ring Buffer Mixing** (pipeline.rs):
- Mic and system audio arrive asynchronously at different rates
- Ring buffer accumulates samples until both streams have aligned windows (50ms)
- Professional mixing applies RMS-based ducking to prevent system audio from drowning out microphone
- Uses `VecDeque` for efficient windowed processing

### 2. Thread Safety and Async Boundaries

**Recording State** (recording_state.rs):
```rust
pub struct RecordingState {
    is_recording: Arc<AtomicBool>,
    audio_sender: Arc<RwLock<Option<mpsc::UnboundedSender<AudioChunk>>>>,
    // ...
}
```

**Key Pattern**: Use `Arc<RwLock<T>>` for shared state across async tasks, `Arc<AtomicBool>` for simple flags.

### 3. Error Handling and Logging

**Performance-Aware Logging** (lib.rs):
```rust
#[cfg(debug_assertions)]
macro_rules! perf_debug {
    ($($arg:tt)*) => { log::debug!($($arg)*) };
}

#[cfg(not(debug_assertions))]
macro_rules! perf_debug {
    ($($arg:tt)*) => {};  // Zero overhead in release builds
}
```

**Usage**: Use `perf_debug!()` and `perf_trace!()` for hot-path logging that should be eliminated in production.

### 4. Frontend State Management

**Sidebar Context** (components/Sidebar/SidebarProvider.tsx):
- Global state for meetings list, current meeting, recording status
- Communicates with the Rust/Tauri core through Tauri commands and events
- Keeps React state synchronized with native recording, meeting, transcript, and summary state

**Pattern**: Tauri commands update Rust state → Emit events → Frontend listeners update React state → Context propagates to components

## Common Development Tasks

### Adding a New Audio Device Platform

1. Create platform file: `audio/devices/platform/{platform_name}.rs`
2. Implement device enumeration for the platform
3. Add platform-specific configuration in `audio/devices/configuration.rs`
4. Update `audio/devices/platform/mod.rs` to export new platform functions
5. Test with `cargo check` and platform-specific device tests

### Adding a New Tauri Command

1. Define command in `src/lib.rs`:
   ```rust
   #[tauri::command]
   async fn my_command(arg: String) -> Result<String, String> { /* ... */ }
   ```
2. Register in `tauri::Builder`:
   ```rust
   .invoke_handler(tauri::generate_handler![
       start_recording,
       my_command,  // Add here
   ])
   ```
3. Call from frontend:
   ```typescript
   const result = await invoke<string>('my_command', { arg: 'value' });
   ```

### Modifying Audio Pipeline Behavior

**Location**: `frontend/src-tauri/src/audio/pipeline.rs`

Key components:
- `AudioMixerRingBuffer`: Manages mic + system audio synchronization
- `ProfessionalAudioMixer`: RMS-based ducking and mixing
- `AudioPipelineManager`: Orchestrates VAD, mixing, and distribution

**Testing Audio Changes**:
```bash
# Enable verbose audio logging
RUST_LOG=app_lib::audio=debug ./clean_run.sh

# Monitor audio metrics in real-time
# Check Developer Console in the app (Cmd+Shift+I on macOS)
```

### Tauri Backend Development

Current app behavior should be implemented in the Rust/Tauri core, not in the archived Python backend. Add new frontend-facing behavior through Tauri commands/events and existing Rust services under `frontend/src-tauri/src`.

Do not add new endpoints to `backend/app/main.py`; that FastAPI code is legacy archive material only.

## Testing and Debugging

### Frontend Debugging

**Enable Rust Logging**:
```bash
# macOS
RUST_LOG=debug ./clean_run.sh

# Windows (PowerShell)
$env:RUST_LOG="debug"; ./clean_run_windows.bat
```

**Developer Tools**:
- Open DevTools: `Cmd+Shift+I` (macOS) or `Ctrl+Shift+I` (Windows)
- Console Toggle: Built into app UI (console icon)
- View Rust logs: Check terminal output

### Audio Pipeline Debugging

**Key Metrics** (emitted by pipeline):
- Buffer sizes (mic/system)
- Mixing window count
- VAD detection rate
- Dropped chunk warnings

**Monitor via Developer Console**: The app includes real-time metrics display when recording.

## Platform-Specific Notes

### macOS
- **Audio Capture**: Uses ScreenCaptureKit for system audio (macOS 13+)
- **GPU**: Metal + CoreML automatically enabled
- **Permissions**: Requires microphone + screen recording permissions
- **System Audio**: Requires virtual audio device (BlackHole) for system capture

### Windows
- **Audio Capture**: Uses WASAPI (Windows Audio Session API)
- **GPU**: CUDA (NVIDIA) or Vulkan (AMD/Intel) via Cargo features
- **Build Tools**: Requires Visual Studio Build Tools with C++ workload
- **System Audio**: Uses WASAPI loopback for system capture

### Linux
- **Audio Capture**: ALSA/PulseAudio
- **GPU**: CUDA (NVIDIA) or Vulkan via Cargo features
- **Dependencies**: Requires cmake, llvm, libomp

## Performance Optimization Guidelines

### Audio Processing
- Use `perf_debug!()` / `perf_trace!()` for hot-path logging (zero cost in release)
- Batch audio metrics using `AudioMetricsBatcher` (pipeline.rs)
- Pre-allocate buffers with `AudioBufferPool` (buffer_pool.rs)
- VAD filtering reduces Whisper load by ~70% (only processes speech)

### Whisper Transcription
- **Model Selection**: Balance accuracy vs speed
  - Development: `base` or `small` (fast iteration)
  - Production: `medium` or `large-v3` (best quality)
- **GPU Acceleration**: 5-10x faster than CPU
- **Parallel Processing**: Available in `whisper_engine/parallel_processor.rs` for batch workloads

### Frontend Performance
- React state updates batched via Sidebar context
- Transcript rendering virtualized for large meetings
- Audio level monitoring throttled to 60fps

## Important Constraints and Gotchas

1. **Audio Chunk Size**: Pipeline expects consistent 48kHz sample rate. Resampling happens at capture time.

2. **Platform Audio Quirks**:
   - macOS: ScreenCaptureKit requires macOS 13+, needs screen recording permission
   - Windows: WASAPI exclusive mode can conflict with other apps
   - System audio requires virtual device (BlackHole on macOS, WASAPI loopback on Windows)

3. **Whisper Model Loading**: Models are loaded once and cached. Changing models requires app restart or manual unload/reload.

4. **No Separate Backend Dependency**: Meeting persistence, transcription, and LLM features are handled by the Tauri app. Do not reintroduce the archived FastAPI backend as a supported requirement.

5. **Legacy FastAPI Security Context**: The archived FastAPI/CORS behavior is unsupported legacy code and must not be treated as a supported production API.

6. **File Paths**: Use Tauri's path APIs (`downloadDir`, etc.) for cross-platform compatibility. Never hardcode paths.

7. **Audio Permissions**: Request permissions early. macOS requires both microphone AND screen recording for system audio.

## Repository-Specific Conventions

- **Logging Format**: Rust logs should include enough module context to diagnose app behavior
- **Error Handling**: Rust uses `anyhow::Result`, frontend uses try-catch with user-friendly messages
- **Naming**: Audio devices use "microphone" and "system" consistently (not "input"/"output")
- **Git Branches**:
  - `main`: Stable releases
  - `fix/*`: Bug fixes
  - `enhance/*`: Feature enhancements
  - Current: `fix/audio-mixing` (working on audio pipeline improvements)

## Internationalization (en / fa)

- **Frontend**: `useI18n()` returns `{locale, dir, setLocale, t, fmt}`. Catalogs are `frontend/src/i18n/en.ts` and `fa.ts` (keys must match, values on one line, same `{params}`). Check with `npm run check:i18n` (add `--strict` to fail on suspected hardcoded JSX strings). Outside React use `currentLocale()` and `translate()`.
- **Markup**: `<bdi>` around names and user text, `dir="ltr"` on numbers and ids, `dir="auto"` on free text and Rust-sourced text. Use `tRef` in effects with empty dependencies.
- **Rust core** (`matchmaking-core`): `foo_for(.., locale)` holds the logic and `foo(..)` is an English wrapper. Persian is inline via `locale.pick(en, fa)` or `match locale`, with «guillemets». Tauri commands take `locale: Option<String>` and parse it with `Locale::parse_or_default`.
- **Tray and notifications** read the UI locale from `ui_locale.rs`, which the frontend sets through `set_ui_locale`.
- **Stays English**: stored values, error text the frontend matches on (for example "No recording in progress"), AI system rules, summary template prompts, logs. Text a matchmaker typed is never translated.
- **Handoff and status**: `docs/i18n/HANDOFF-fa.md`.

## Key Files Reference

**Core Coordination**:
- [frontend/src-tauri/src/lib.rs](frontend/src-tauri/src/lib.rs) - Main Tauri entry point, command registration
- [frontend/src-tauri/src/audio/mod.rs](frontend/src-tauri/src/audio/mod.rs) - Audio module exports
- [frontend/src-tauri/src/database/mod.rs](frontend/src-tauri/src/database/mod.rs) - Local database module

**Audio System**:
- [frontend/src-tauri/src/audio/recording_manager.rs](frontend/src-tauri/src/audio/recording_manager.rs) - Recording orchestration
- [frontend/src-tauri/src/audio/pipeline.rs](frontend/src-tauri/src/audio/pipeline.rs) - Audio mixing and VAD
- [frontend/src-tauri/src/audio/recording_saver.rs](frontend/src-tauri/src/audio/recording_saver.rs) - Audio file writing

**UI Components**:
- [frontend/src/app/page.tsx](frontend/src/app/page.tsx) - Main recording interface
- [frontend/src/components/Sidebar/SidebarProvider.tsx](frontend/src/components/Sidebar/SidebarProvider.tsx) - Global state management

**Whisper Integration**:
- [frontend/src-tauri/src/whisper_engine/whisper_engine.rs](frontend/src-tauri/src/whisper_engine/whisper_engine.rs) - Whisper model management and transcription
- Require a woman–man pair in candidate search, pair scoring, match creation, forward transitions, interest replies, agent introductions and match outbox delivery; never via rule set or prompt.
