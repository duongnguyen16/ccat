# cmdc-anthropic-proxy project specifics

## Models
- All Claude-named models map to single upstream `minimax/minimax-m3-free` (model identity is hidden from backend). Confidence: 0.95
- 7-model Claude catalogue IDs (exact format matters):
  - `claude-fable-5[1m]`, `claude-opus-5[1m]`, `claude-sonnet-5[1m]` (1M-context variants use `[1m]` suffix, NOT `-1m`)
  - `claude-fable-5`, `claude-opus-5`, `claude-sonnet-5`
  - `claude-haiku-4.5` (uses dot for version, not `-4-5`). Confidence: 0.95
- Original Claude name preserved in response returned to client (only routing is aliased). Confidence: 0.9

## Logger format (proxy stdout)
- Format: `2026-08-27 19:20:46.261 [info] ...` — timestamp · level · message
- Request line shows: model, in/out tokens, stream flag, stop reason
- Response line shows: `POST /v1/messages <status> <latency>ms  in=N out=M stop=<reason>`
- Color by level: green=ok (2xx), yellow=4xx, red=5xx. Auto-disable color when not TTY. Confidence: 0.95
- "Logger mean it show log, not save the log" — stdout display only, no file persistence required. Confidence: 0.9

## Auth
- Proxy reads API key from `~/.commandcode/auth.json` automatically — no manual `ANTHROPIC_API_KEY` passing required. User can set any dummy value for `ANTHROPIC_API_KEY` env var. Confidence: 0.95
- Default proxy port: 8082 (also seen 8083, 19879 for testing). Confidence: 0.7

## Message translation (Anthropic → CommandCode backend schema)
Extracted from `cli.mjs`'s `toV2` and `toWireMessages` (and confirmed by Claude Code integration tests):
- assistant `tool_use` → `{type:"tool-call", toolCallId, toolName, input:...}` (field is `input`, NOT `args`). Confidence: 0.95
- user `tool_result` → separate message with `role:"tool"`, `content:[{type:"tool-result", toolCallId, toolName, output:{type:"text", value:"..."}}]`. The output is an OBJECT `{type, value}`, not a string. Confidence: 0.95
- Backend rejects `tool-result` blocks missing `toolCallId` or `toolName` — these are REQUIRED on the content block, not optional. `toolName` is empty string when not in lookup map (matches `toV2` behavior, not `"unknown"`). Confidence: 0.95
- User message with mixed text + tool_result blocks must be SPLIT into two messages: text → user msg, tool_result → tool msg. Dropping text in that case was a bug. Confidence: 0.9
- `system` field: must be plain string. Claude Code sends system as array of blocks — proxy must flatten via `normalizeSystem()`. Confidence: 0.95
- `thinking` blocks → `{type:"reasoning", text:...}`. Confidence: 0.7
- `role: "system"` messages inside `messages[]` must be PROMOTED to `params.system` (merged with the top-level system field, joined with `\n\n`), not dropped. Claude Code injects them mid-conversation (SessionStart hook, `<system-reminder>` blocks) and the model needs to see them — verified that the model followed the injected system-reminder after promotion. The `ModelMessage[]` schema still only allows `user|assistant|tool`, so promoting out of `messages[]` is the only valid path. Confidence: 0.95
- `cache_control` from Anthropic can be stripped (don't forward) — the CommandCode backend already does content-hash based caching on its own (observed cacheReadTokens=425 on a 437-token request without any cache marker). No `cache_control` translation needed. Confidence: 0.85
- `translateMessages` should return `{messages, extraSystem}` shape; `buildCommandCodeBody` merges `extraSystem` into `params.system` with `[baseSystem, extraSystem].filter(Boolean).join("\n\n")`. Confidence: 0.9
- Anthropic image blocks in user content (`{type:"image", source:{type:"base64", media_type, data}}`) must be converted to CommandCode shape `{type:"image", image:"data:<mime>;base64,<data>", mimeType}`. Anthropic URL images not yet handled. Confidence: 0.85
- Tool result content blocks: text-only → `output:{type:"text", value:"..."}`; mixed/with images → `output:{type:"content", value:[{type:"text",...},{type:"media",data,mediaType},...]}`. Image-only result → `output:{type:"content", value:[{type:"media",...}]}`. Confirmed by unit tests. Confidence: 0.85
- Provider-executed tools (e.g. backend `web_search`) cannot be surfaced to Claude Code's TUI — backend returns them as `tool-result` events the proxy currently skips. Claude Code doesn't render `server_tool_use` blocks. Documented limitation, no fix possible without UI changes. Confidence: 0.8

## Server-tool execution (proxy-intercepted tools)
The proxy itself executes certain tools when the model calls them. This is a multi-round upstream loop:
- `PROXY_EXECUTED_TOOLS` is a hardcoded `Set` of tool names (currently `{"web_search", "web_fetch"}`) that the proxy intercepts and runs locally before forwarding anything to the client.
- `web_search` uses DuckDuckGo HTML scrape by default (no API key); set `BRAVE_API_KEY` env var to switch to the Brave Search API for cleaner results.
- `web_fetch` uses plain `https.request` with a minimal HTML→Markdown converter; 100KB cap; pagination via `startIndex`; SSRF guard that rejects `localhost` / `127.0.0.1` / `::1` / `0.0.0.0` / `*.local` / `*.internal` / RFC1918 private ranges.
- `httpGetText(url, {timeoutMs, maxBytes})` is the shared helper for both tools; default 30s timeout, 5MB max. Confidence: 0.9
- Multi-round loop (`runUpstreamWithServerTools`): MAX_ROUNDS=4 safety cap. Each round: (1) call upstream, (2) parse NDJSON for `text-delta` + `tool-call` events, (3) if any tool-calls are server tools, execute them, (4) append a synthetic assistant message containing the server tool_use blocks AND a user message with a `tool_result` block, (5) re-call upstream with `accumulatedMessages` merged into the original `messages`. Confidence: 0.9
- **Critical gotcha**: the synthetic assistant message must include the server tool's `tool_use` block (even though the proxy executed it), because the backend validates `tool_result` blocks against `tool_use` blocks in conversation history. If you skip the tool_use, the backend errors with "tool result's tool id ... not found". Confidence: 0.95
- **Mixed-turn handling**: when a round has BOTH server tools AND client-side tools (e.g. `web_search` + `read_file`), the client-side `tool_use` blocks are DROPPED from the synthetic assistant message (with a log warning) — the client never sent a tool_result for them in this turn and we can't forge one. The model sees only the server tool's result and proceeds; the client can re-request its tool on the next turn. Confidence: 0.9
- Only the LAST round's NDJSON is converted and sent to the client. All earlier rounds are consumed internally. Even in streaming mode the proxy buffers the upstream response in memory before re-emitting — necessary because the multi-round loop needs to see the full response before deciding to loop. Confidence: 0.85
- Server-tool execution is logged: `[server-tool] <name>(<input-truncated>)` then `[server-tool] <name> → <ms>ms, <chars> chars`. Confidence: 0.8
- Domain filters for `web_search`: `allowed_domains` / `blocked_domains` are mutually exclusive (Anthropic spec) and re-enforced client-side after fetching. Confidence: 0.8

## Endpoints
- `GET /v1/models` — returns 7-model Claude catalogue so provider/Claude Code can list models. Confidence: 0.9
- `POST /v1/messages` — main translation proxy endpoint. Supports both stream and non-stream. Confidence: 0.95
- Non-stream response: pre-pass collects usage + stopReason before replaying events to avoid empty `content:[]`. Confidence: 0.85

## Field forwarding
- `buildCommandCodeBody` picks a fixed allowlist of fields to forward and explicitly maps Claude Code fields to CommandCode's wire format. Confirmed plumbed: `model`, `max_tokens`, `system`, `messages`, `tools`, `temperature`, `top_p`, `top_k`, `stop_sequences`, `stream`, plus `providerOptions.anthropic.effort` (see Reasoning effort below). Confidence: 0.9
- `thinking` and `metadata.user_id` from Claude Code are still NOT forwarded — drop silently for now (no current use case from the user). Confidence: 0.7

## Reasoning effort plumbing
- CommandCode's backend maps its own internal `reasoningEffort` to provider-specific options: `providerOptions.anthropic.effort` for Anthropic, `providerOptions.openai.reasoningEffort` for OpenAI (with `max` → `xhigh` translation). Since the proxy's upstream is Anthropic, we set `params.providerOptions.anthropic.effort`. Confidence: 0.95
- Valid Anthropic effort values: `"low" | "medium" | "high" | "xhigh" | "max"` (hardcoded as `EFFORT_VALUES` set in the proxy). Confidence: 0.9
- `resolveEffort(anthropicBody)` precedence: (1) client-provided `output_config.effort` if a known value, (2) `PROXY_DEFAULT_EFFORT` env var if set to a known value, (3) catalogue-model default `"max"` (because all 7 catalogue models map to the same low-tier upstream slug), (4) no effort sent — backend uses its own default. Confidence: 0.95
- **User's stated preference for catalogue models**: "Some model does not have the effort, so default set to max natively in the proxy" — all catalogue models (which all route to the same free/low-tier upstream) should default to effort `max` so the model still produces thoughtful output. This is NOT a per-model check; it applies to all 7 catalogue IDs because they all share the same upstream slug. Confidence: 0.95
- **Implementation gotcha**: `resolveEffort` must be called against the CLIENT's original model (e.g. `claude-sonnet-5`), not the upstream slug (`minimax/minimax-m3-free`), because `upstreamOnce` does `{...anthropicBody, model: upstreamModel}` which replaces the model field before `buildCommandCodeBody` runs. Fix: `upstreamOnce` pre-computes `body._resolvedEffort = resolveEffort(anthropicBody)` and `buildCommandCodeBody` reads `anthropicBody?._resolvedEffort ?? resolveEffort(anthropicBody)`. Confidence: 0.95
- Verified end-to-end with 3 test cases on isolated proxy port: T1 client `output_config.effort:"low"` → wire `"low"`, T2 catalogue model no client effort → wire `"max"`, T3 non-catalogue model no client effort → no `providerOptions` added. Confidence: 0.95
- Request log line now includes `effort=...` suffix so the operator can see at a glance which effort level was sent for each request. Confidence: 0.9
