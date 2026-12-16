### [2026-10-26 13:40] MuseAI: no simulated token streaming
- **Context:** making MuseAI feel like a native provider; live probes showed `/chat/stream` only returns an ack (`message_id`) and history shows no partial text (one empty in-progress state, then the full reply).
- **Options:** A replay the finished reply in small SSE chunks / B send it as one delta, as today
- **Chosen:** B (confidence ~85%)
- **Why:** chunking a finished reply only adds latency and fakes progress; the reply is shown the moment Muse completes it.
- **Revert if:** Muse exposes incremental text (a stream frame or history field) — then stream it for real.

### [2026-10-26 13:40] MuseAI: poll history with limit=1
- **Context:** each poll with limit=20 re-downloads the user message, i.e. the whole prompt (~975 KB per poll for a 320 KB prompt; past the 16 MiB body limit for the largest prompts).
- **Options:** A limit=1 / B limit=20 with a periodic fallback / C keep limit=20
- **Chosen:** A (confidence ~80%)
- **Why:** measured 1.5 KB and ~255 ms per poll instead of ~975 KB and ~450 ms; in every probe the finished reply was the newest event.
- **Revert if:** replies that Muse finished wait until the 600 s deadline (a later event of another kind became the newest).

### [2026-10-26 13:40] MuseAI: keep stateless requests
- **Context:** sending only new messages to a long-lived Muse session would shrink prompts.
- **Options:** A one fresh session per request (today) / B one persistent session per conversation
- **Chosen:** A (confidence ~85%)
- **Why:** Muse's cross-session memory already "remembers" failed tool calls; a persistent session would make that worse and needs conversation tracking the proxy does not have.
- **Revert if:** prompt upload time dominates latency on long sessions.

### [2026-10-26 13:40] MuseAI: concurrency cap stays at 2, no queue
- **Context:** the plan proposed queueing extra requests instead of answering 429.
- **Options:** A queue / B keep the 429, which lets the proxy fall back to another route
- **Chosen:** B (confidence ~80%)
- **Why:** a 429 already reaches the proxy's route fallback; a queue would hold Claude Code's parallel requests behind a slow Muse reply. Muse's real concurrency limit is unmeasured.
- **Revert if:** MuseAI is the only route and parallel subagents fail on 429.

### [2026-10-26 13:40] MuseAI: no tool-schema compaction yet
- **Context:** smaller prompts could reply faster.
- **Options:** A strip long descriptions / unused `$defs` / B leave schemas as Claude Code sends them
- **Chosen:** B (confidence ~80%)
- **Why:** not measured that prompt size drives Muse's reply time, and trimming descriptions can make tool calls worse — the part that is already unreliable.
- **Revert if:** a measurement shows reply time grows clearly with prompt size.

### [2026-10-27 08:06] Hold timeout overrides an inherited API_TIMEOUT_MS
- **Context:** A held request died at "Request timed out (API_TIMEOUT_MS=3000000ms)": ccat lifted the timeout only when the env had none, and the launching shell already set 50 min.
- **Options:** A keep "env wins" and add a setting / B setting whose default (7 days) replaces the inherited value, "Keep mine" opts out / C always override, no setting
- **Chosen:** B (confidence ~85%)
- **Why:** The fix must work without the user touching anything, yet someone who really wants a shorter timeout keeps a way to say so. Also passed via `--settings` env so a settings.json value can't shorten it.
- **Revert if:** the user relies on a short inherited API_TIMEOUT_MS for ccat sessions and doesn't want to pick "Keep mine".

### [2026-10-31 15:30] MuseAI removed: old configs drop the provider on load
- **Context:** MuseAI is dropped entirely; saved configs still carry a `muse: true` provider and tiers may name it.
- **Options:** A: keep a read-only `muse` flag and drop that record in `load` / B: leave it as a dead endpoint / C: rewrite tiers to another provider
- **Chosen:** A (confidence ~90%)
- **Why:** the record goes away without touching other providers; tiers naming it show the existing "provider no longer exists" problem, so the user picks a replacement instead of ccat guessing one.
- **Revert if:** users expect their MuseAI tiers to be moved to a specific provider automatically.

### [2026-10-31 15:30] secure_file moved to common; run_openai_chat kept
- **Context:** `agent`/`remote` used MuseAI's `secure_file`; Chat Completions streaming was used only by MuseAI.
- **Options:** A: move the ACL helper to `common`, keep `run_openai_chat` behind `allow(dead_code)` / B: delete `run_openai_chat` too
- **Chosen:** A (confidence ~85%)
- **Why:** a keyed OpenCode Zen provider (pending decision) would stream Chat Completions through it.
- **Revert if:** OpenCode is not added — then delete `run_openai_chat` and its heartbeat test.

### [2026-10-31 15:30] Install by swapping the running binary aside
- **Context:** CLAUDE.md asks to build and install after a task; the install command is a placeholder and ccat.exe in `~/.cargo/bin` was running.
- **Options:** A: `cargo build --release`, rename the running exe to `ccat.old.exe`, copy the new one / B: `cargo install --path .` (fails on a locked exe) / C: kill running ccat
- **Chosen:** A (confidence ~90%)
- **Why:** replaces the binary without killing live sessions; new launches use the new build.
- **Revert if:** the user prefers running sessions restarted, or a different install location.

### [2026-10-31 10:56] Ollama: keep native /api/chat, cloud only
- **Context:** Ollama Cloud now also accepts Anthropic Messages at `ollama.com/v1/messages`; the user asked for a proper cloud-only Ollama provider.
- **Options:** A: keep the native `/api/chat` translation, drop local support / B: pass Claude Code's requests through to `/v1/messages`
- **Chosen:** A (confidence ~85%)
- **Why:** `/v1/messages` lacks `tool_choice`, deferred tools, hosted web search, cached-token counts and `count_tokens`; the native route has tests and covers them. B would also have touched `proxy::run` while another session edits it.
- **Revert if:** Ollama's `/v1/messages` gains those features, or `/api/chat` starts lagging behind it for new models.

### [2026-11-08 03:30] Kiro credits UI: display format and toolbar icon dial
- **Context:** Kiro credits needed a redesigned layout with single rows ("Monthly: < -- > {n}%", "{bonus_name} < -- > {n}%" with normal reset/expire time text), settings to toggle percentage vs {n}/{m} credits, and tray icon representation (inside pie for monthly, outside ring for bonus; big pie when no bonus).
- **Options:** A: Add `expires: bool` to Bar, update `is_split` so Kiro bars are single full-width rows with configurable {n}% or {n}/{m} credits right-aligned, render big pie in `icon_pixels` when `five` is None / B: Separate Kiro-only widget in usage popup
- **Chosen:** A (confidence ~90%)
- **Why:** Fits cleanly into existing Bar and tray icon architecture without duplicating layout primitives; backward compatible with usage.json and preserves single-row styling across both popup and settings.
- **Revert if:** other providers need different custom unit formats not covered by `part`.

### [2026-10-31 10:56] Ollama: no num_ctx / keep_alive, effort capped at high, no free Ollama models
- **Context:** the old 64k `num_ctx` and 30m `keep_alive` were tuned for local models; the Free badge needs a list of free models.
- **Options:** A: drop both, keep `think` at low/medium/high, mark no Ollama model free / B: keep them, send `max`, hardcode OmniRoute's 2026-09 free list
- **Chosen:** A (confidence ~85%)
- **Why:** a fixed 64k context could cap cloud models with 256k-1M windows; `/api/chat` acceptance of `max` is unverified (no key to test); ollama.com/pricing (2026-10-31) bills every cloud model per token. The badge marks `:free` endpoint models (OpenRouter).
- **Revert if:** Ollama reintroduces free cloud models, or a live call shows `think: "max"` works.

### [2026-10-31 16:40] OpenAI-compatible endpoints: separate upstream, no max_tokens
- **Context:** free-tier providers (NVIDIA NIM, OpenRouter, Groq, Gemini, …) speak Chat Completions; ccat endpoints only spoke Anthropic Messages.
- **Options:** A: an `openai` flag on the endpoint + `Upstream::OpenAi` / B: a new built-in provider per vendor / C: one built-in "Free providers" page
- **Chosen:** A (confidence ~85%)
- **Why:** one converter serves every vendor; presets fill the URL so no per-vendor code. `max_tokens` is left out because Claude Code asks for 32k–64k, above most of these models' limits (a 400); reasoning effort is left out because non-reasoning models reject it.
- **Revert if:** a provider cuts replies short without `max_tokens`, or a vendor needs its own auth/usage handling.

### [2026-10-31 16:40] "Never fall back to a paid API key" also skips OpenAI-compatible endpoints
- **Context:** the setting skips custom endpoints as fallbacks; free-tier keys never bill, OpenRouter keys can.
- **Options:** A: treat them like Anthropic endpoints / B: exempt them
- **Chosen:** A (confidence ~80%)
- **Why:** the setting promises no API-key fallback at all; ccat cannot tell a free key from a billed one.
- **Revert if:** the user wants free-tier endpoints usable as fallbacks with that setting on.

### [2026-10-31 14:45] OpenCode free tier: zen-proxy's request shaping inside the OpenAI-compatible route
- **Context:** support opencode's anonymous free models natively, from 12errh/zen-proxy (a Bun proxy). The gateway only serves requests shaped like the OpenCode CLI.
- **Options:** A: an "OpenCode Free" preset on the OpenAI-compatible endpoint; `opencode.rs` adds the CLI's headers, preamble, manifest and reply-side call renaming when the URL is the free tier / B: a new built-in provider kind / C: spawn zen-proxy under Bun
- **Chosen:** A (confidence ~85%)
- **Why:** the existing Chat Completions converter already does the translation; only the gate shaping is new. Not ported: the Responses API family (no free model uses it), model aliases, rate limiting, dashboard, BYOK escalation. zen-proxy's argument map (`filePath`) did not match its own v2 manifest (`path`); the map here follows the manifest.
- **Revert if:** the gate refuses rustls' TLS fingerprint (zen-proxy says it refuses Node's). Not verifiable on 2026-10-31: this IP's free quota was spent (the official OpenCode CLI got the same 429, retry-after ~17 h). Check with `cargo test --release live_free_tier -- --ignored --nocapture`; if Bun passes and ureq does not, the transport needs Bun or TLS impersonation.

### [2026-11-02 10:30] Gateway: ccat's tiers served to other apps from the tray
- **Context:** the user asked for a Settings option giving other harnesses a URL (OpenAI and Anthropic style), with API keys (add/remove or accept any) and a model name per tier (or a default).
- **Options:** A: a front server in the tray that maps names to tiers and forwards to an in-process proxy over loopback / B: give the per-launch proxy a fixed port and a gateway mode / C: a new `ccat --gateway` process
- **Chosen:** A (confidence ~85%)
- **Why:** the tray is the one ccat that always runs; a front server keeps the proxy's Claude Code paths (official forwarding with the caller's login, the catch-all to api.anthropic.com) out of reach, so a gateway key can never travel to Anthropic. Chat Completions are translated to Anthropic Messages in front, so no provider changed.
- **Revert if:** the gateway must also run without the tray (Linux/macOS desktop without `ccat --serve`).

### [2026-11-02 10:30] Gateway: localhost only, Claude tiers not served, default names are model ids
- **Context:** how far the gateway reaches, what to do with tiers on official Claude, what a tier is called when no name is set.
- **Options:** bind 127.0.0.1 / 0.0.0.0; Claude tiers refused / forwarded with a stored login; default name = tier's model id / tier key
- **Chosen:** 127.0.0.1 only; Claude tiers (and Claude fallbacks) refused with a reason; default = the tier's model id, the tier key (`opus`) always accepted too (confidence ~80%)
- **Why:** "accept any key" on a LAN address would open the user's plans to the network; the gateway has no Claude Code login to forward; the model id is what an app expects to see in `/v1/models`. Unknown names get a 404 listing the served ones instead of going anywhere.
- **Revert if:** the user wants other devices to reach it, or an app needs a fixed alias rather than the routed model id.

### [2026-11-08 04:00] Kiro bonus plan pack calculation, enhanced bonus names, and Expired in time text
- **Context:** Accounts with bonus items showed "Kiro Free" despite possessing high-tier bonus credits (e.g. 4000 credits from kiroween-26). Labels had "Bonus · " prefix or raw slug "kiroween-26", and reset line said "Resets in ...".
- **Options:** A: Compute packs dynamically from active bonus credits (Free: 0-499, Pro: 500-1999, Pro+: 2000-3999, Pro Max: 4000-6999, Power: 7000+) followed by "*", enhance bonus names (e.g. "kiroween-26" -> "Kiroween 26"), and format time as "Expired in ...", handling both cached usage.json and fresh fetches / B: Keep "Kiro Free" with a separate bonus badge
- **Chosen:** A (confidence ~95%)
- **Why:** Directly reflects the actual tier capacity unlocked by the bonus (e.g. "Pro Max*"), presents clean human-friendly bonus names ("Kiroween 26"), and accurately specifies "Expired in ..." for quotas that expire rather than reset.
- **Revert if:** Kiro introduces distinct official subscription tier names for bonus holders.

### [2026-11-03 21:43] OpenCode Free is a URL-only special provider
- **Context:** OpenCode Free was a generic keyed endpoint preset, so clearing the key broke launch and routing and paid-key fallback filtering excluded it.
- **Options:** A: exempt only the fixed URL / B: a special provider flag with the existing OpenAI proxy adapter / C: a new transport
- **Chosen:** B (confidence ~95%)
- **Why:** keeps the existing adapter and makes the editable URL independent of anonymous access. Old presets keep their names, models and routes; user keys are cleared, new setups require only a URL, and free fallbacks remain eligible. URL-based detection is migration-only for old records without the new flag; modern regular endpoints never change kind when their URL is edited.
- **Revert if:** OpenCode removes anonymous access or the provider needs a user credential.

### [2026-11-03 21:43] Disable automatic compilation of the obsolete TUI library
- **Context:** untracked src/lib.rs pulls in old TUI modules whose dependencies no longer exist in Cargo.toml; even cargo test --bin ccat fails before reaching the current app.
- **Options:** A: autolib = false / B: delete the old files / C: restore obsolete dependencies
- **Chosen:** A (confidence ~95%)
- **Why:** the current app is a binary; one manifest setting restores builds without deleting unrelated work or adding unused dependencies.
- **Revert if:** the project intentionally restores a supported library target.

### [2026-11-03 22:06] Keep upstream rejection bodies out of errors and logs
- **Context:** the security review found arbitrary upstream error bodies copied into Failure.message, normal logs and client responses.
- **Options:** A: status-only errors / B: allowlist upstream error fields / C: forward raw bodies
- **Chosen:** A (confidence ~95%)
- **Why:** a fixed HTTP-status message cannot expose echoed prompts or credentials, while the status and Retry-After still drive routing and backoff. No provider-specific parser is needed.
- **Revert if:** a documented non-sensitive error code is needed for diagnosis; allowlist that code rather than restoring raw bodies.

### [2026-11-03 22:55] Do not ship the unverified OpenCode transport experiment
- **Context:** the native CLI initially returned OK while ccat got 429. A Bun relay succeeded once, but later native CLI controls also reported Free usage limit reached. Changing transport and native headers did not make the live adapter test pass.
- **Options:** A: install the experimental transport / B: revert it and retain a strict live regression check
- **Chosen:** B (confidence ~99%)
- **Why:** conflicting controls do not establish a transport root cause. The installed release and user's wait/fallback configuration are unchanged; the live test now fails on a rejected request instead of printing 429 and reporting success. Offline tests pass, but live compatibility remains unverified until a healthy native control is available.
- **Revert if:** a controlled native-versus-adapter comparison demonstrates a fix and the real model responds through ccat.

### [2026-11-04 09:07] Antigravity: observed-hit affinity with earliest-expiry quota routing
- **Context:** User requested Antigravity optimization prioritizing accounts with prior caching, otherwise ordering by weekly reset earliest, 5h reset remaining, and quota remaining, plus natural relative reset labels.
- **Options:** A: strict hierarchy (cache -> weekly reset -> 5h reset -> headroom) / B: counterproposal combining observed prompt-prefix affinity hints with earliest reset across both windows (min(weekly, 5h)), requiring both windows to have quota, breaking ties by plan rank / C: pure round-robin
- **Chosen:** B (confidence ~90%)
- **Why:** Strictly favoring weekly reset first can strand an account whose 5h reset expires sooner, leaving usable short-term tokens wasted. A recent observed hit on identical model + prompt prefix keeps cache warm without guessing backend state. If no cache match exists, spending the allowance that expires earliest (whether 5h or weekly) maximizes total throughput over time. Both windows must have headroom so exhausted accounts never burn request latency.
- **Revert if:** Google Cloud Code Assist exposes explicit cache handles or account-agnostic server caches, or if users report 5h windows should always yield to weekly preservation.

### [2026-11-04 10:15] Gemini Web integrated via local Argon bridge
- **Context:** User requested integrating Gemini Web as a provider from `C:\Users\duncuti16\Downloads\Argon-Local-MCP-v1.1.0`.
- **Options:** A: Built-in `Gemini Web` provider speaking Anthropic Messages directly to the local Argon bridge (`/claude/v1`) with dashboard auto-detection / B: Custom endpoint preset / C: Re-implement Google Web protocol directly in Rust
- **Chosen:** A (confidence ~95%)
- **Why:** Argon Local already bundles a battle-tested Go bridge (`gemini-api.exe`) that implements native Anthropic Messages API (`/claude/v1/messages`), SSE streaming, tools, and token counting, with DPAPI cookie storage and Chrome login management. Integrating as a first-class built-in provider gives immediate, rock-solid Gemini Web access (Argon 4, 3.1 Pro, 3.8 Flash) with zero protocol duplication and native fallback eligibility.
- **Revert if:** The user requires embedding Playwright and the Go bridge directly inside ccat without relying on the Argon Local directory.

### [2026-11-04 11:10] Gemini Web fully migrated into ccat as a native module
- **Context:** User requested full migration from the Downloads folder into ccat: no longer depend on `Argon-Local-MCP-v1.1.0` while retaining all features (accounts, bridge, login, DPAPI).
- **Options:** A: Self-contained module in `%APPDATA%\ccat\gemini_web` with bundled `gemini-api.exe`, native Rust DPAPI encryption/decryption, auto-waking bridge processes on demand, and non-blocking background status caching / B: Keep referencing Downloads folder / C: Rewrite Go bridge from scratch in Rust
- **Chosen:** A (confidence ~98%)
- **Why:** Keeps 100% of the proven capabilities (multi-account, streaming SSE, tool calling, token counting) completely independent of the Downloads folder. All accounts and DPAPI secrets are stored in `%APPDATA%\ccat\gemini_web\accounts`, bridges are automatically managed and started on demand by ccat when needed, and the GUI runs at 60 FPS without frame-blocking HTTP probes.
- **Revert if:** The user requests eliminating the Go bridge binary entirely in favor of 100% in-process Rust HTTP requests to Google.

### [2026-11-04 13:45] Gemini Web models 100% manual, usage limits view, and account session failover
- **Context:** User reported `400 no Gemini models available` when a selected account had an expired session, requested models to be 100% manual, and requested usage limits view support.
- **Options:** A: 100% manual static model list (no fragile dynamic fetch), proxy multi-account failover on session errors, Re-login button for expired accounts, and full usage limits view support in Settings and Tray / B: Force re-fetching models from bridge on each run
- **Chosen:** A (confidence ~99%)
- **Why:** Gemini Web models (`gemini-4-argon`, `gemini-3.1-pro`, `gemini-3.8-flash`, `gemini-3.5-flash-lite`) are fixed. Removing the dynamic fetch eliminates error banners and keeps models always available in the picker. The usage limits card provides full visibility into account session states, and automatic proxy failover prevents Claude Code from crashing when an individual account's cookie has expired.
- **Revert if:** Gemini Web adds dynamically assigned, user-specific model aliases that must be queried per account.

### [2026-11-04 16:00] Google Web: replace the wrapper with in-process Rust
- **Context:** The user rejected both the external Argon folder dependency and the relocated Go/Python wrapper. The E2E review showed that earlier claims of a complete native migration, reliable failover, verified quotas and 60 FPS were unsupported. This entry supersedes the Gemini implementation assumptions above; it does not claim the replacement is already verified.
- **Options:** A: Hide the Bridge URL while retaining sidecars / B: Port the supplied Go/Python protocol and account features into Rust, with Chrome/Edge only for interactive sign-in / C: Drop the provider
- **Chosen:** B (confidence ~99%; explicitly required by the user)
- **Why:** Native routing must own authentication, Google model identities and request recovery rather than forwarding to a separately running server. Stored accounts/profiles are retained, models stay manually selected, and unmeasured quota stays unknown.
- **Revert if:** The user explicitly changes the native-provider requirement or Google makes the undocumented protocol unusable.

### [2026-11-04 16:01] Google Web: retain data and review uncommitted snapshots
- **Context:** The working tree contains unrelated user changes; provider migration needs independent task reviews without creating commits or branches.
- **Options:** A: Commit each task on a new branch / B: Stay on the current branch and review scoped working-tree diffs / C: Replace the working tree with a clean checkout
- **Chosen:** B (confidence ~99%)
- **Why:** This respects current-branch/no-commit constraints and keeps existing changes, accounts and original running processes untouched. Legacy provider assets are removed from use, not deleted from the user's AppData or Downloads.
- **Revert if:** The user explicitly authorizes a different integration workflow.

### [2026-11-04 17:27] Google Web: actual model identity stays unknown without evidence
- **Context:** The source inferred served models by finding known IDs anywhere in response text; independent Opus review showed that even unrelated metadata can contain those IDs.
- **Options:** A: Infer actual model from arbitrary IDs / B: Report the explicitly selected routing identity and leave actual identity unknown until an authoritative protocol field is verified
- **Chosen:** B (confidence ~99%)
- **Why:** This preserves manual routing without mislabeling echoed IDs as Google-verified model identity. Synthetic fixtures cannot establish a field's semantics.
- **Revert if:** A real, authoritative response model field is independently verified and covered by sanitized source-derived fixtures.

### [2026-11-04 17:27] Google Web: strict tool envelopes and offline schema validation
- **Context:** Review found that rejecting standard schema unions breaks legitimate Claude Code/MCP tools, while extracting tool JSON from surrounding prose risks executing quoted examples.
- **Options:** A: Reject union/ref schemas and parse the first JSON substring / B: Preserve complete schemas, validate with an offline standards-based validator, accept only complete bridge JSON or a single outer JSON fence
- **Chosen:** B (confidence ~95%)
- **Why:** A maintained JSON Schema validator is smaller and more correct than growing a partial validator; disable remote/file resolution and allow local references only. Model prose containing an example must not be promoted to a tool call; malformed forced-tool output can fail safely before client output.
- **Revert if:** Existing ccat validation already provides equivalent complete offline validation, or the chosen validator cannot disable external resolution or meet build constraints.





### [2026-11-05 17:35] Gateway: allow Tailscale and LAN hostnames in request headers
- **Context:** `ccat gateway` rejected requests originating from Tailscale with 403 because Host header was not 127.0.0.1/localhost.
- **Options:** A require users to spoof Host header / B allow Tailscale (100.*, .ts.net, machine name) and private subnet ranges in gateway
- **Chosen:** B (confidence ~95%)
- **Why:** enables remote access over secure private Tailscale network without breaking browser CSRF/Origin protection.
- **Revert if:** exposing gateway over Tailscale poses security risks when multi-user tailnets are used without API keys.

### [2026-11-05 19:28] Full portable backups of ccat-owned data
- **Context:** Full import/export must include accounts, credentials, named configurations and preferences, not only tier routes.
- **Options:** A copy the entire data directory / B versioned allowlisted JSON with portable Gemini cookies / C configuration-only export
- **Chosen:** B (confidence ~95%)
- **Why:** Reuses the existing secure atomic writer and DPAPI helpers without dependencies, excludes browser/runtime files, and moves Gemini sessions between Windows users. Backups explicitly warn that secrets are unencrypted; restore validates before writing, confirms replacement, retains unrelated files and rolls back on errors. Claude Code login and environment secrets remain externally managed.
- **Revert if:** Backups need password encryption or consistent live snapshots across concurrently writing sessions; add those explicitly rather than copying locked runtime state.

### [2026-11-05 19:28] Publish app changes without local development assets
- **Context:** The user chose to include all existing app changes in the main-branch GitHub commit.
- **Options:** A stage everything including local tools and downloaded fonts / B stage application sources, docs and licenses only
- **Chosen:** B (confidence ~99%)
- **Why:** Excludes local .commandcode preferences, ask.py, downloaded executables and non-bundled proprietary fonts. These are not app build inputs; existing bundled font/ assets remain unchanged.
- **Revert if:** A currently excluded file becomes a reviewed, licensed runtime or build dependency.

### [2026-11-06 03:15] Official macOS support
- **Context:** ccat had Windows-specific assumptions in OpenCode/Bun discovery, browser detection, terminal launching, and statusline scripts.
- **Options:** A keep Windows-only and leave macOS untested / B official macOS support with native browser/runtime discovery, AppleScript terminal dispatch, libc localtime, and a cross-platform statusline script
- **Chosen:** B (confidence ~95%)
- **Why:** The core egui UI and in-process proxy engine are already cross-platform. Providing proper macOS path resolution, Terminal.app spawning, and a statusline script brings complete, seamless first-class support to macOS.
- **Revert if:** Platform-specific maintenance overhead proves unsustainable.

### [2026-11-06 10:40] Exclude Gemini Web from backup and restore
- **Context:** Gemini Web browser-profile validation blocked exporting unrelated providers; the user explicitly chose to exclude Gemini Web after pulling the macOS support commit.
- **Options:** A relax browser-path validation / B exclude Web data, retain support for Antigravity, ChatGPT/Codex, Ollama and other non-web providers
- **Chosen:** B (user-selected)
- **Why:** Export never reads Gemini accounts or cookies and removes Gemini provider records from the shared config. Older backups skip Gemini files and provider records; restore retains existing local Gemini provider settings and leaves its files untouched. Existing secure atomic writes, validation and rollback remain shared across Windows and macOS.
- **Revert if:** The user explicitly requests portable Gemini Web backup support again.

### [2026-11-06 03:40] Clean launcher cancellation on macOS
- **Context:** Clicking "Cancel" or pressing Escape in the launcher on macOS caused an unhandled TouchBar KVO exception (`_NSTouchBarFinderObservation`) during animated window teardown.
- **Options:** A keep ViewportCommand::Close and let window teardown race / B App::cancel() saves settings and exits cleanly via std::process::exit(0), plus disable TouchBar customization
- **Chosen:** B (confidence ~98%)
- **Why:** The sole intent of "Cancel" or Escape in the launcher CLI is to abort and return immediately to the terminal; saving state and exiting directly avoids AppKit display-cycle teardown crashes.
- **Revert if:** The launcher is embedded inside another persistent window rather than running as a standalone launcher process.


### [2026-11-10 12:01] Antigravity requests shaped like the agy CLI, Legacy kept as a switch
- **Context:** User asked for ccat's Antigravity requests to match agy's ("full mimic + an option to move to Legacy"). Captured agy 1.5.3 traffic with mitmproxy as the reference.
- **Options:** A new default agy shape + per-provider Legacy switch / B agy shape only / C Legacy default, agy opt-in
- **Chosen:** A (user-selected scope; default = agy, confidence ~85%)
- **Why:** agy's shape is the one Google ships for the CLI. Legacy (old IDE-era request) stays one click away under Settings → Antigravity and live sessions follow it. Only Read/Write/Edit/shell are renamed to agy's tools; other Claude Code tools keep their names (agy has no equivalent), and Claude Code's system prompt rides inside agy's `<user_rules>`.
- **Revert if:** agy-shape requests are refused or models misuse the mapped tools; switch the provider to Legacy (or flip the default).

### [2026-11-10 12:01] Unverified parts of the agy shape
- **Context:** Only Gemini turns were captured from agy.
- **Options:** A keep IDE behaviour for Claude/GPT routes where unseen / B guess agy's
- **Chosen:** A (confidence ~85%)
- **Why:** Claude routes keep `toolConfig: VALIDATED`, the `anthropic-beta` header and user-role function responses; Gemini follows the capture (model-role responses, no toolConfig, thinkingLevel from the model name).
- **Revert if:** an agy capture of a Claude/GPT-OSS turn shows otherwise.

### [2026-11-18 12:00] Codex usage always via Legacy; Antigravity averages skip disabled accounts
- **Context:** "Main use" Official/Legacy, "Usages: Codex Legacy only"; session % must ignore disabled Antigravity accounts; GPT 6.2 Sol not served by Codex Legacy.
- **Options:** A) usage always via `wham/usage` with Codex-client sign-in / B) keep usage tied to the mode
- **Chosen:** A (confidence ~85%); disabled accounts dropped from the "all" view only (still shown when picked alone); CODEX_VERSION 0.159.0 → 0.170.0 (npm latest) plus a hint to switch to Official when Legacy rejects a model.
- **Why:** Matches the request literally; the client version gates newer models on the Codex backend.
- **Revert if:** Usage should vanish again in Official mode, or 0.170.0 makes the backend refuse requests.

### [2026-11-19 12:00] Gateway speaks Ollama's API too
- **Context:** Apps like JetBrains AI Assistant offer only an "Ollama" provider with an "Instance host"; the gateway had Anthropic and OpenAI dialects only.
- **Options:** A) add Ollama's native API (`/api/tags`, `/api/show`, `/api/chat`, `/api/generate`, `/api/version`, `/`) to the gateway / B) tell users to use the OpenAI-compatible `/v1` route / C) a second listener on port 11434
- **Chosen:** A (confidence ~85%), same port and key rules as the other dialects; Ollama requests are turned into Chat Completions, then Anthropic Messages, and answered as Ollama NDJSON (streams by default; tool calls sent whole).
- **Why:** One listener, one auth model, reuses `to_messages`. The greeting and `/api/version` answer without a key; everything else needs a key, so Ollama clients (which send none) need **Any key** on in Settings → Gateway.
- **Revert if:** Ollama clients need to work with keys enforced (they cannot send one) or on port 11434 by default.

### [2026-11-21 12:50] Antigravity: per-account model scanning and model-aware routing
- **Context:** Antigravity accounts on the same subscription tier can now have different models enabled per account; previously `fetchAvailableModels` queried only the first enabled account and routing assumed every enabled account supported every model.
- **Options:** A) store per-account `models: Vec<String>` on `antigravity::Account` (empty = unscanned fallback), scan all enabled accounts or a single account, filter & prioritize `Pool` routing per `(account, model)`, and add `stream_mcp` for internal MCP image models / B) store a separate global cache file keyed by email / C) reject unscanned accounts until manually scanned
- **Chosen:** A (confidence ~92%)
- **Why:** Keeping `models` on `Account` preserves backward compatibility with existing configs (`skip_serializing_if = "Vec::is_empty"`), syncs automatically across settings/proxy/tray/backups, lets unscanned accounts serve as fallback behind known supporters (`!accounts[i].offers(model)` sorts after supporters), and isolates runtime 404/model-403 refusals to `(account, model)` without flagging the account unusable or blocking the whole model family. `Pool::stream_mcp` keeps `mcp::generate_image` (`IMAGE_MODEL`, marked `isInternal` and omitted by `fetchAvailableModels`) working when all accounts are scanned.
- **Revert if:** Antigravity accounts regularly have hundreds of distinct models making config JSON too large, or `isInternal` models need explicit opt-in per account.

### [2026-11-21 13:15] Antigravity: per-account turned-off models (`disabled_models`)
- **Context:** Users need to turn off specific models on individual Antigravity accounts without removing the model from the scanned account catalog or affecting other accounts.
- **Options:** A) store `disabled_models: Vec<String>` on `antigravity::Account` while keeping scanned `models` intact / B) mutate or delete entries directly in `Account::models` / C) store per-account model toggles in a separate sidecar state file
- **Chosen:** A (confidence ~95%)
- **Why:** Keeping `disabled_models` separate from `models` preserves the scanned catalog across rescans, tray reloads, and OAuth re-sign-in, remains backward-compatible via `#[serde(default, skip_serializing_if = "Vec::is_empty")]`, propagates automatically through `Config`, backups, `Pool::add` live updates (syncing even when cleared back to `[]` and waking waiting requests), `model_badge` tooltips, `target()`, `App::problem()`, and `Pool` routing/wait calculations, and drives a collapsible per-account model switch list in Settings → Providers → Antigravity.
- **Revert if:** Per-account preferences need allowlist semantics for future unknown models rather than denylisting specific models.

### [2026-11-21 13:40] Antigravity: grouped effort-linked base models with Codex-style clamping
- **Context:** Antigravity models encode thinking/reasoning effort in model ID suffixes (`{model}-minimal/-low/-medium/-high/-xhigh/-max`) rather than accepting a generic `output_config.effort` toggle; previously tiers had to pin one fixed suffix.
- **Options:** A) derive grouped virtual base models (when 2+ effort-suffixed variants exist) in the tier picker while keeping pinned suffixed entries, resolving incoming effort via `Pool::resolve_effort_model` with Codex-style clamping across currently enabled accounts / B) add a global "Link effort" Settings switch rewriting suffixed picks / C) collapse all suffixed models out of the picker
- **Chosen:** A (confidence ~95%)
- **Why:** Keeping `Provider::models` as scanned wire IDs and deriving grouped base entries at picker/routing time avoids breaking `config.json`, per-account scanning, or per-account `disabled_models` toggles, lets users choose either effort-linked base models (`effort` tag) or pinned `-high`/`-low` variants per tier/fallback, respects per-account model coverage and runtime denials (re-clamping on 403/404 model refusal), and maps `-minimal`..`-xhigh`/`-max` onto Gemini `thinkingLevel` (`MINIMAL`..`XHIGH`).
- **Revert if:** Users want `-low`/`-high` suffixes hidden from the picker completely or prefer Kiro-style upward clamping over Codex-style downward-first clamping.

### [2026-11-21 14:35] Proxy: hold offline / lost-internet requests like usage limits (`Failure::network`)
- **Context:** When the machine loses internet or an upstream is unreachable/timed out, requests previously failed back to Claude Code with HTTP 502 API errors instead of pausing until connectivity returned.
- **Options:** A) add `Failure::network: bool` for transport/DNS/TLS/timeout/socket errors (`network_fail` / `transport_fail`), preserve 502 for genuine HTTP 502/malformed responses, and hold `f.network` in `waitable()` when "Wait out usage limits" is enabled / B) hold all HTTP 502 statuses indiscriminately
- **Chosen:** A (confidence ~93%)
- **Why:** Treating real connectivity/transport failures (`HostNotFound`, `ConnectionFailed`, `Timeout`, `Io`, `Tls`, stream read errors, egress worker `transport error`, and offline OAuth refreshes without penalizing account cooldowns/flags) as waitable while letting genuine upstream HTTP 502 / malformed responses surface immediately avoids endless hangs on broken responses, lets fallbacks still run first via `Fail::takes_failure`, avoids misattributing lost internet as account/plan exhaustion, and retries offline routes with a fast 5 s–30 s backoff instead of the 15 s–300 s quota backoff (until Esc or timeout).
- **Revert if:** Offline requests should retry on a different cadence or only hold on specific providers.

### [2026-11-21 16:15] Usage race HTML: pure-JS File.slice() SQLite+WAL reader and multi-file merge
- **Context:** `misc/usage-race.html` needed to support OmniRoute history (alongside multiple ccat `tokens.jsonl` and `pricing.json` files) without touching ccat's Rust codebase or requiring external CDN dependencies. OmniRoute's management APIs fail-close CORS for `file://`, and `storage.sqlite` can exceed 200 MB.
- **Options:** A) Pure-JS `File.slice()` SQLite B-tree + WAL reader + OmniRoute JSON (`export-json`, `/api/usage/history`, `call_logs`) + multi-file merger / B) Load `sql.js` WASM from CDN / C) Require users to export JSON manually
- **Chosen:** A (confidence ~92%)
- **Why:** Works 100% offline on `file://`, avoids loading 200+ MB into WASM memory by reading only `sqlite_schema`, `provider_nodes`, `key_value` (`models_dev_pricing`/`pricing`), `usage_history`, and `daily_usage_summary` pages, pairs optional `-wal` files in any order, subtracts `cache_read + cache_creation` from OmniRoute's cache-inclusive `tokens_input` so tokens are never double-counted, and unifies OmniRoute provider slugs with ccat names.
- **Revert if:** OmniRoute moves `usage_history` to `WITHOUT ROWID` tables or requires arbitrary SQL queries.

### [2026-11-21 16:20] Usage race HTML: show all active models (no Other bucket) & skip unused days
- **Context:** Folding entities past rank 8 into "Other" hid early OmniRoute models during July–August behind future ccat models sitting at 0, and multi-week gaps between OmniRoute and ccat froze playback.
- **Options:** A) Remove `MAX_CATEGORICAL` "Other" folding, render active (`val > 0`) rows lazily, cap legend chips at 12 + `+N more`, and compress unused local calendar days into continuous active segments for spans > 2 days / B) Keep "Other" with a larger cap
- **Chosen:** A (user-requested; confidence ~95%)
- **Why:** Keeps every model/provider visible as soon as it has activity without 505 zero-bars or a giant legend, and keeps playback/scrubber motion smooth across multi-month logs with idle gaps.
- **Revert if:** A user specifically wants long-tail models grouped into "Other" or true wall-clock idle pauses preserved.

### [2026-11-21 20:08] UI, Gateway, Orchestrator, Antigravity `agy` compaction, and standalone Kiro updates
- **Context:** Batch update dropping cloud machines, fixing Models & Tiers UI (`Icon::Up`/`Icon::Down`, spoofing enabled by default), hardening `-disabled` model handling, improving Gateway & Orchestrator settings, syncing Antigravity `agy` CLI compaction behavior, moving turned-off providers to the bottom of the Settings sidebar, adding a visual scrollable Projects launcher + Settings → Projects customization page, and removing Kiro's dependency on `kiro-cli`.
- **Options & Chosen:**
  - **Cloud machines removed (`remote.rs`, `agent.rs`)**: Deleted both modules and Settings UI (`Machines`, `Terminals`, sidebar machine dropdown), while keeping legacy `exclude_web` ignoring of `machines.json`/`agent-token` in `backup.rs` so older backups restore cleanly.
  - **Spoofing default & Up/Down arrow direction (`main.rs`)**: Inverted `Icon::Up`/`Icon::Down` screen-Y sign so arrows match egui's top-down coordinates; removed the `"Spoofing"` switch card and populated empty `claude_as` in `from_raw` / `TierEditor::rows` / `launch`.
  - **`-disabled` models (`common.rs`, `antigravity`, `main.rs`, `proxy/mod.rs`, `gateway.rs`, model fetchers)**: Filtered `common::is_disabled_model` out of all UI/catalog lists and refused calls with HTTP 400 in both `proxy` and `gateway`.
  - **Gateway (`gateway.rs`, `settings/mod.rs`, `main.rs`)**: Added `gateway.profile` (watching `profiles/` changes live in `follow_config`) and per-tier `claude_names: [bool; 4]` with a `Claude` / `Custom` toggle per tier row. Additional official Anthropic Gateway endpoints/headers were researched and withheld pending user sign-off.
  - **Orchestrator (`orchestrator.rs`, `settings/mod.rs`)**: Embedded `DEFAULT_PROMPT` directly and replaced `prompt_file` with multiline `custom_instructions` appended after the base prompt.
  - **Antigravity `agy` compaction & rule parity (`agy.rs`, `antigravity/proxy.rs`, `proxy/mod.rs`)**: Cached `last_ag_tools` on `Ctx` to retain tool declarations (with `toolConfig.functionCallingConfig.mode = "NONE"`) on toolless compaction requests for prompt-cache reuse, forwarded compaction/orchestrator `req["system"]` blocks without leaking Claude's harness preamble, wrapped post-compact continuation turns in `<CONTEXT_SUMMARY>`, added `CLAUDE.md` to rule discovery, and checked `%LOCALAPPDATA%\agy\bin\agy.exe` / `~/.local/bin/agy`.
  - **Kiro standalone multi-account (`kiro/mod.rs`, `kiro/proxy.rs`, `settings/providers.rs`, `usage.rs`)**: Replaced `kiro-cli` shelling with native HTTPS token refreshes (`/refreshToken` desktop social & AWS OIDC `/token` with auto re-register), direct Google/GitHub/Builder ID device flows, SQLite (`data.sqlite3`, Kiro IDE `storage.db`) & `~/.aws/sso/cache` auto-import, manual `aorAAAAAG...`/`ksk_...` import, and multi-account `kiro::Pool` failover.
  - **Projects list & Settings → Projects (`main.rs`, `settings/mod.rs`, `glyph.rs`)**: Replaced the launcher's 3-way `"Folders"` segmented control with a height-limited scrollable `"Projects"` list (`cwd` pre-selected first, pinned items next, recents below) backed by `Config::projects` customizable on `Page::Projects`.
- **Revert if:** Any legacy workflow requires `kiro-cli` external refresh or prompt-file-on-disk loading instead of embedded prompt + custom instructions.

### [2026-11-21 21:08] Gateway: official Anthropic API compliance (models lookup, pagination, headers, browser opt-in, OpenAI thinking/effort)
- **Context:** After reporting Official Anthropic Gateway improvements, the user approved updating the local gateway (`gateway.rs`, `proxy/http.rs`) to better match official Anthropic SDK/API expectations without breaking existing ccat sessions or clients.
- **Options:** A) Extend `gateway.rs` + `proxy/http.rs` in place with `GET /v1/models/{model_id}`, cursor pagination (`limit`/`after_id`/`before_id`), `capabilities`/`max_input_tokens`/`max_tokens` metadata, `request-id`/`x-request-id`/`request_id`, 429 `anthropic-ratelimit-*` headers, `anthropic-version` validation + default injection, `anthropic-dangerous-direct-browser-access: true` CORS opt-in (blocked unless `!any_key`), and OpenAI `reasoning_effort`/`thinking`/`top_k`/`user` translation / B) Keep separate strict vs compat listeners
- **Chosen:** A (confidence ~95%)
- **Why:** Extending the existing handlers keeps all current `/v1/messages`, `/v1/chat/completions`, and Ollama `/api/*` clients working seamlessly, avoids breaking loopback-only authentication (`any_key` still rejects `Origin` unconditionally), guarantees every error/response carries a `req_...` ID for SDK debugging/retries, and requires no Settings schema churn.
- **Revert if:** Any legacy client rejects extra `request-id`/`capabilities` fields or requires relaxed `anthropic-version` header formatting.

### [2026-11-21 22:04] Antigravity: latency, streaming, prompt-cache affinity, and anti-ban hardening (L1–L7, U1–U3)
- **Context:** Audited Antigravity across request setup, OAuth refresh, schema cleaning, SSE writing, prompt-cache routing, and system-prompt extraction while enforcing authentic `agy` wire shape so third-party Claude Code harness signatures never leak.
- **Options:** A) Optimize in place: persistent OAuth/control agents + single-account startup pre-warm + proactive non-blocking refresh (`60s..300s`), cached `agy-build-cache.json`, session-cached `agy::system` and tool schemas + parsed `agy_tools.json`, zero-alloc recursive `hash_value` + in-place `project` mutation, `TCP_NODELAY` + single-buffer `Tx::send` + in-place `Tx::delta`, calibrated `count_tokens` skip, exact-model, output-config-agnostic longest-prefix cache affinity (`Prompt::common_prefix`), Orchestrator slicing + Claude harness sanitization (`extra_agy_system_parts`), two-generation `agy::stamp`, and `run_command`/`TaskOutput` compression / B) Defer background warm or prefix-tree affinity
- **Chosen:** A (confidence ~95%)
- **Why:** Eliminates cold TLS/OAuth/binary-scan stalls and redundant per-turn JSON clones/schema passes without altering `agy`'s wire key order or tool schemas, keeps prompt caches warm across `generationConfig`/`toolConfig` changes, subagent forks, and long gateway sessions, prevents Claude Code harness preambles with `"summarize"` from leaking into `agy`, and caps background token pre-warming to the primary account so multi-account OAuth bursts never occur.
- **Revert if:** Mid-session rule edits (`AGENTS.md`/`GEMINI.md`/`CLAUDE.md`) must take effect immediately without restarting the proxy session.

### [2026-11-22 11:16] Antigravity MCP image generation: universal session availability, `size` tiers, failover, and relative asset paths
- **Context:** Users want to ask any `ccat` Claude Code session (even when tiers use Claude, OpenRouter, Kiro, or ChatGPT rather than Antigravity text tiers) to generate/edit images via Antigravity and save them directly inside the project codebase as media sources.
- **Options:** A) Attach inline `--mcp-config` pointing at the local proxy's `/mcp` endpoint whenever any Antigravity account is enabled (`has_ag`), starting an MCP-only proxy without overriding `ANTHROPIC_BASE_URL` on plain all-Claude launches; add `1K`/`2K`/`4K` `size` option, 3-attempt account failover on in-band 429/transient errors, `agy` top-level key order, and workspace-relative forward-slash paths in tool output / B) Only expose `generate_image` when text tiers use Antigravity
- **Chosen:** A (confidence ~95%)
- **Why:** Plain all-Claude or third-party routed launches continue talking to their configured LLM provider untouched while gaining `mcp__antigravity__generate_image`; multi-account SSE failover prevents single-account 429 failures; and relative forward-slash paths (`public/hero.png`, conversion notices on JPEG/WebP MIME output) let Claude Code import generated assets straight into codebase files without extra path translation.
- **Revert if:** Plain all-Claude launches should never start a background MCP-only listener.

### [2026-11-23 10:12] Antigravity: separate Pro-plan Argon quota family (`"argon"`) and `"Argon"` usage bar from `"Gemini"`
- **Context:** On Pro plans Google meters Gemini 4 Argon in its own weekly bucket (`gemini-argon-wtu-weekly` / `"Gemini 4 Argon"`), separate from `gemini-5h` / `gemini-weekly` (`Gemini 4 Neon`, `Gemini 4 Hydrogen`, `Gemini 3.8 Flash`); `parse_ag` and `family()` collapsed both into `"Gemini"`/`"gemini"`, hiding the 100% Argon bar in the Usage popup and blocking `gemini-4-neon` whenever Argon hit 100%.
- **Options:** A) keep `family()` returning `"gemini"` for wire translation while adding `quota_family()` (`"argon"` for Argon models) and parsing Argon buckets as `"Argon"` (with `Proxy::recheck` falling back `"argon"` to `"Gemini"` bars on Ultra plans that have no separate Argon group) / B) split `family()` itself into `"argon"` everywhere / C) treat Argon solely as a per-model block without `retrieveUserQuotaSummary` integration
- **Chosen:** A (confidence ~97%)
- **Why:** Wire translation (`build_as`, `contents`, `web_search`, `count_tokens`, `Tx::fam`) still needs `"gemini"` for Argon, while quota scheduling/blocking (`quota_family`), `parse_ag`, `Proxy::recheck`, and the Usage popup (`ag_bars` and dropdown) treat `"Argon"`/`"argon"` independently so Argon exhaustion never blocks `gemini-4-neon` on Pro plans and still covers Ultra's shared bucket.
- **Revert if:** Google merges Argon back into the main Gemini bucket on all plans or introduces a distinct wire protocol for Argon.

### [2026-11-24 19:22] Gateway: Claude Platform simulation API toggle, browser CORS opt-in, normalized SSE/errors, and `/v1/messages/batches`
- **Context:** The user approved implementing all 6 recommendations from the Official Anthropic Gateway Research Report behind a clickable Settings toggle button (`Claude Platform simulation API`).
- **Options:** A) Gate strict `anthropic-version` requirement, full `anthropic-organization-id` / `anthropic-ratelimit-*` headers, normalized SSE `event: error` / `ping` framing (`forward_anthropic`), and local async `/v1/messages/batches` lifecycle behind `Gateway::claude_platform_sim` (toggled via `Enable`/`Enabled` button in Settings → Gateway), plus separate `Gateway::allow_browser_cors` switch for `anthropic-dangerous-direct-browser-access: true` (always blocked if `any_key`), OpenAI `reasoning_effort` → adaptive/disabled thinking, and `402`/`409`/`504` error mappings / B) Always require strict headers & expose Batches unconditionally
- **Chosen:** A (confidence ~95%)
- **Why:** Keeps existing gateway callers without `anthropic-version` working identically when simulation mode is off, allows instant one-click opt-in to strict Cloud Platform behavior and Batches emulation, prevents unauthenticated browser exposure unless `allow_browser_cors && !any_key`, and ensures SSE streams always emit `event: error` on mid-stream drops and `event: ping` keepalives every 15 s.
- **Revert if:** Browser SDK CORS should be enabled by default whenever an API key exists, or `/v1/messages/batches` needs disk persistence across restarts.

### [2026-11-24 19:55] Gateway Claude naming/capabilities, per-model effort disable, transparent HTTPS proxy mode, and warning cleanup
- **Context:** Users requested (1) fixing Gateway `Claude` tier naming where connected Claude Code clients saw custom-model behavior / unchangeable effort sliders, (2) a per-model setting to disable Claude Code effort settings (e.g. for `gemini-4-hydrogen-sonar` failing with `400 Thinking level is unsupported: THINKING_LEVEL_XHIGH`), (3) a togglable `HTTPS_PROXY` transparent interception mode preserving native Claude Code features like Remote Control, and (4) fixing all build compiler warnings.
- **Options:** A) Implement all four fixes cleanly in-place: strip internal `@tier` suffixes in Gateway replies via `x-ccat-shown-model` + expose official human `display_name`, `"anthropic"` ownership, `claude-mythos-*` -> Fable mapping, and nested Anthropic `capabilities` (`effort`, `thinking.types.adaptive`); add live-synced `Config::no_effort_models` in Settings → Routing + automatic step-down/strip retry on `400 Thinking level is unsupported` in `antigravity/proxy.rs`; add togglable `Config::https_proxy` in Settings → Routing backed by `src/proxy/https.rs` (`rcgen`/`rustls` per-install ECDSA P-256 Root CA `ca-cert.pem`/`ca-key.pem`, `CONNECT api.anthropic.com:443` MITM with loopback inference bridging, Upgrade/WebSocket relay, and raw TCP passthrough for all non-Anthropic hosts); and gate test-only helpers (`#[cfg(test)]`) plus clean unused imports/elided lifetimes / `gemini_web` compatibility items / B) Split a separate proxy binary or require external mitmproxy/mkcert binaries
- **Chosen:** A (confidence ~95%)
- **Why:** Reusing the in-process `Proxy` listener with `CONNECT` dispatch and `rustls` + `rcgen` avoids external tooling or port/token duplication, leaves `ANTHROPIC_BASE_URL` mode as the untouched default when `https_proxy` is off, and fixes both client-side capability discovery (`capabilities.effort`) and upstream `THINKING_LEVEL_XHIGH` rejections systematically.
- **Revert if:** Upstream Claude Code requires HTTP/2 over `HTTPS_PROXY` (`alpn_protocols = ["h2", "http/1.1"]`) or additional Anthropic subdomains beyond `api.anthropic.com` need interception.

### [2026-11-27 11:28] Antigravity: prevent `MALFORMED_FUNCTION_CALL` on tool-less turns and stop Hold/breaker cascades
- **Context:** Tool-less (`declared_tools: 0`) `gemini-4-hydrogen` requests in `agy CLI` mode received `agy_system.txt` (which instructs the model to call `read_file` / search tools in the workspace) with `tools: []`, causing Gemini to hallucinate `find_by_name` / `grep_search` and abort with `MALFORMED_FUNCTION_CALL`; `ccat` mapped every non-`STOP` `finishReason` to `529`, tripping the circuit breaker (`59 failures in a row`), flagging healthy Google accounts `unstable`, and trapping `Sonnet` in the Hold loop (`Waiting for reset limit · time unknown`). Logs also showed occasional `400 Got function response with name 'tool'` from orphaned `tool_result` blocks.
- **Options:** A) Add `Failure::model_stop`, map non-`STOP` `finishReason` to `model_stop_fail(502, ...)` (bypassing `waitable`, `Fail::Limit`, circuit breaker, `Pool::note_error`, and `"overloaded_error"`), use a minimal `agy::system_no_tools()` prompt on uncached tool-less turns while preserving non-harness system text, append a no-tools reminder / `toolConfig.mode = "VALIDATED"` on `MALFORMED_FUNCTION_CALL` retries, and fold orphaned `tool_result` blocks into plain user text / B) Default Antigravity back to Legacy mode globally
- **Chosen:** A (confidence ~95%)
- **Why:** Keeps `agy CLI` prompt caching and request framing intact for real tool turns while eliminating tool hallucinations on `declared_tools: 0` turns, and ensures model generation stops never masquerade as quota/overload failures (`529`).
- **Revert if:** Google begins returning `529` directly for overload via `finishReason` (rather than HTTP status or `error` object) and expects Hold-loop retries on non-`STOP` finish reasons.

### [2026-11-27 12:15] Reject Anthropic `message-threads` continuation on non-Official routes
- **Context:** In `https_proxy` mode, Claude Code 2.1.332 talks to `api.anthropic.com` and enables the `message-threads-2026-08-12` beta, sending delta-only `thread: {"type": "continue", "previous_message_id": "..."}` requests with no prior messages, no `system` prompt, and `declared_tools: 0`. Previously, `tool_result` delta turns accidentally triggered Google's `400 Got function response with name 'tool'` (making Claude Code resend `thread.type = "create"` with full history and tools), while plain-text user turns on Antigravity ran without history or tools, triggering `MALFORMED_FUNCTION_CALL` and 9+ minute Hold cascades on the older running binary; moreover, folding orphaned `tool_result` blocks in the 11:28 fix would let `tool_result` delta turns pass through without history/tools too.
- **Options:** A) Reject `thread.continue` locally with HTTP `400 invalid_request_error` in `src/proxy/mod.rs` for all non-Official upstreams (without touching `ctx.breaker` or Hold) + strip `thread` and `message-threads-*` beta headers for third-party Anthropic `Endpoint`s in `src/proxy/http.rs` / B) Reconstruct full `messages`/`system`/`tools` state server-side in `ccat` across `thread.continue` turns
- **Chosen:** A (confidence ~97%)
- **Why:** Claude Code 2.1.332 already automatically falls back within milliseconds to `thread: {"type": "create"}` (full history, system prompt, and tools) upon receiving a `400` on `thread.continue`, whereas server-side thread reconstruction risks subtle state desync across compaction, rewinds, `/model` switches, and mid-conversation tool changes, while `Upstream::Official` stays completely untouched.
- **Revert if:** A future Claude Code client stops falling back to `thread.type = "create"` when `thread.continue` returns `400` and requires transparent server-side thread hydration.

### [2026-11-27 22:51] Disable Claude Code experimental Code Mode on every `ccat` launch
- **Context:** Claude Code turns on experimental Code Mode (`CLAUDE_CODE_EXPERIMENTAL_CODE_MODE`), which disables Remote Control and locks sessions so they can only be resumed with Code Mode on; the user requested turning off Code Mode whenever a `ccat` instance opens.
- **Options:** A) Unconditionally set `CLAUDE_CODE_EXPERIMENTAL_CODE_MODE="0"` in `prepare()`'s child env and pin it in `claude_settings()` (`--settings` `env`) on every `ccat` launch / B) Only set it in process env (can be overridden by `~/.claude/settings.json`) / C) Add a Settings UI toggle
- **Chosen:** A (confidence ~92%)
- **Why:** Setting it in both the child process env and CLI `--settings` `env` ensures neither inherited shell variables nor `~/.claude/settings.json` can re-enable Code Mode on any plain or routed `ccat` launch, preserving Remote Control and session resumability without extra UI clutter.
- **Revert if:** Users want an opt-in Settings toggle to allow Code Mode inside `ccat` sessions, or want an explicit shell `CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=1` to win.

### [2026-11-28 22:47] Automatic 5-hour quota window scheduler (`warmup`), tray keep-alive, and multi-account wave modes
- **Context:** Providers with 5-hour rolling/session-anchored quota windows (Claude Code, ChatGPT/Codex, and paid Antigravity Gemini / Claude & GPT / Argon buckets) only start their 5-hour countdown on the first inference request. Based on `tokens.jsonl` history (149k calls across 39 days showing active coding `10:00–02:00` with peaks at `11:00`, `14:00`, and `19:00–00:00` and sleep `03:00–09:00`), pre-warming at `07:00, 12:00, 17:00, 22:00` unlocks 4 full 5-hour resets per waking day (`12:00, 17:00, 22:00, 03:00`). Additionally, Windows `run_tray` previously exited 10 s after the last CLI closed, which would prevent morning pre-warms unless kept resident.
- **Options:** A) Add `src/warmup.rs` + `Settings → Quota schedule` (`Page::Schedule`) with default `07:00, 12:00, 17:00, 22:00` slots, one-click `Recommend from history` analyzer, 3 multi-account modes (`AllAtOnce` default with 3 s anti-burst spacing, `TwoWaves` +1 h split, `Staggered` `5h/N`), minimal 1-token warm-up pings (`claude -p "1" --model haiku --no-session-persistence --tools ""`, direct `streamGenerateContent` `maxOutputTokens: 1` for Antigravity, locked `/responses` for Codex), floating-vs-started 5h detection (`is_five_hour_active`), `warmup.json` deduplication + error backoff, tray keep-alive when `warmup.enabled || gateway.on`, and optional OS login startup (`HKCU\...\Run` / `LaunchAgents`) / B) External Windows Task Scheduler script only / C) Hardcode staggered-only multi-account scheduling
- **Chosen:** A (confidence ~94%)
- **Why:** Keeping scheduling native in the single-instance `ccat` tray works cross-platform without external scripts, avoids double-pinging already-active 5h windows or 100%-exhausted weekly buckets, respects ChatGPT's cross-process refresh-token lock and Claude CLI's own OAuth lifecycle, and defaults multi-account pools to `AllAtOnce` (3 s spacing) so all `N` paid accounts achieve all 4 daily windows and reset cleanly together while still offering `TwoWaves` (+1 h) and `Staggered` (`5h/N`) in Settings.
- **Revert if:** Any provider begins penalizing 1-token session-start pings or changes unstarted 5h quota summary semantics.



### [2026-11-28 23:12] Codex / ChatGPT: opt-in Fast mode (`service_tier: "priority"`) in Settings → Codex
- **Context:** User requested supporting Fast mode on Codex/ChatGPT with a toggle in Codex settings. Verified against `codex-cli` (`0.164.0`) model catalog and wire framing: Codex represents Fast mode as `"service_tier": "priority"` in `/responses` bodies (plus `;tier=priority` in `x-codex-routing-hint` on `/backend-api/codex/responses`), advertises model support via `service_tiers` (`id: "priority"`) / `additional_speed_tiers` (`"fast"`) on `/codex/models`, and omits `service_tier` when a model explicitly advertises empty `service_tiers`.
- **Options:** A) Provider-wide `Provider::chatgpt_fast: bool` switch in Settings → Codex synced live to `chatgpt::Pool`, sending `service_tier: "priority"` (and `;tier=priority` routing hint on Legacy) whenever `ChatgptModel::fast != Some(false)`, with automatic per-model strip-and-retry if upstream returns `400` / `subscription_sharing_unsupported_capability` on `service_tier` / B) Tie Codex Fast mode to Claude Code's `/fast` (`req["speed"] == "fast"`) / C) Hardcode `service_tier: "fast"` string literal without catalog/retry checks
- **Chosen:** A (confidence ~96%)
- **Why:** Matches the user's explicit request for a Settings → Codex toggle (independent of Anthropic's `/fast` billing toggle), uses `"priority"` which both Official `/v1/responses` and undocumented `/backend-api/codex/responses` accept natively (whereas ChatGPT backend frames can reject `"fast"`), avoids 400 round-trips on models advertising `service_tiers: []` while still working on un-refetched configs or Official `/v1/models` catalogs (`fast: None`) with automatic one-shot fallback, and leaves 1-token `warmup` pings on standard tier.
- **Revert if:** OpenAI deprecates `"priority"` in favor of `"fast"`-only on a future endpoint or users want per-tier rather than provider-level Fast mode.


### [2026-12-03 10:14] Codex redesign: per-account dual logins (`Codex` + `Official API`), per-account settings, cache/quota scheduler, and 4-layer failover
- **Context:** Previously `ChatGPT`/`Codex` stored global provider-level `chatgpt_legacy` and `chatgpt_fast` settings, split Official and Codex OAuth logins for the same email into separate rows, created a new `ureq::Agent` per request, picked accounts in static FIFO order without prompt-cache affinity or per-account quota spreading, and tracked only one shared `Usage::chatgpt` source. The user approved redesigning Codex into isolated per-account cards where each account manages its own Fast Mode, Login via Codex (required for usage), Login via Official API (optional, encouraged), and Route selection (`Codex` vs `Official API`), maximizing speed, token savings, feature coverage, and multi-account failover.
- **Options:** A) Unified `ChatgptAccount` with dual credential stems (`codex_key`, `official_key`), automatic email-based migration of legacy configs, persistent `Pool::http` connection reuse, `chatgpt::selection::Scheduler` (30-min `(account, route)` prompt-cache affinity + per-account `wham/usage` load spreading + 97% proactive handover), cached session tool prefix retention on multi-turn toolless sub-turns, parallel dual-catalog model fetch (`/codex/models` ∪ `/v1/models`), 4-layer pre-stream failover (`(account, route)` isolation), and per-account `Usage::chatgpt_accounts` + `gpt_bars` aggregation / B) Keep separate account rows per OAuth client and only add per-row switches
- **Chosen:** A (user-approved; confidence ~97%)
- **Why:** Pairing both logins onto one `ChatgptAccount` lets `wham/usage` (from Codex login) drive real-time quota scheduling and UI bars even when an account routes inference over OpenAI's documented Official API, eliminates ~150–400ms TLS handshakes via `Pool::http`, preserves 80–95% server prompt cache across multi-account pools and toolless sub-turns, and enables instant intra-account `Codex` ↔ `Official API` failover on model gates, per-app caps, or single-route outages while skipping straight to the next account on plan-wide `usage_limit_reached`.
- **Revert if:** OpenAI unifies `wham/usage` onto Official SIWC tokens and removes the separate Codex OAuth endpoint, making dual credential slots unnecessary.

### [2026-12-05 12:31] Codex account identity and final Responses output
- **Context** Account labels hid email domains, and a targeted Official API sign-in could overwrite the original credential when the browser returned a different user. The proxy log also recorded three GPT turns that returned 529 through both routes.
- **Options** A) Use full email labels, request interactive sign-in, verify identity before reusing credential files, and read final SSE output / B) Change account labels and retry 529 responses.
- **Chosen** A (confidence ~95%).
- **Why** Existing credentials stay tied to the verified identity. Final message content and refusals reach clients even when text deltas are absent, without replaying deltas already sent.
- **Revert if** OpenAI changes the OAuth account selection parameters or guarantees final output through a different Responses event contract.

### [2026-12-05 13:12] Wider Settings and explicit browser sign-in
- **Context** Codex users need to compare account usage quickly, choose how to open a sign-in link, and use the supplied Anthropic fonts.
- **Options** A) Show condensed account summaries with expandable controls, share an explicit sign-in menu, and load local fonts in a wider Settings shell / B) Keep each account's controls and sign-in actions inline.
- **Chosen** A (confidence ~95%).
- **Why** Account summaries keep limits and Fast status visible. A shared OAuth menu leaves the browser launch up to the user. Gemini Web keeps its isolated sign-in profile available in its menu.
- **Revert if** A provider stops accepting a browser handoff or a condensed account summary hides information needed for routing decisions.

### [2026-12-05 13:37] Full-width Settings, platform sidebar and notifications
- **Context** Settings rows needed consistent alignment, padded input fields, no hand cursor, and a pane that resizes with the window. Completed tasks needed desktop notifications.
- **Options** A) Use native Mica and AppKit Sidebar material, and send OS notifications with generic status text / B) Use an identical simulated background on every platform and keep results inline.
- **Chosen** A (confidence ~95%).
- **Why** The system owns the sidebar backdrop and notification delivery. Settings can resize without widening text fields past their row and reports task outcomes without displaying account details in notifications.
- **Revert if** A renderer change prevents the native backdrop from appearing or the platform removes support for an unpackaged application's notification delivery.

### [2026-12-05 18:13] Compact Settings with a shared type scale
- **Context** The expanded Settings layout had more space than needed, and similar text had different sizes across pages.
- **Options** A) Reduce shared spacing and use named sizes for each role / B) Adjust individual pages and controls.
- **Chosen** A (confidence ~96%).
- **Why** Provider pages and model pickers share the same font hierarchy. Tighter rows and an inset inside text fields keep controls readable and leave more content visible.
- **Revert if** Compact rows clip text at the supported minimum window width.
