# Built-in packages

This directory holds Freya's built-in Lua packages: first-party apps and plugins shipped with the
repository. The built-in `default-loop` plugin lives in `bundles/default-loop/`, the built-in
subagent orchestration plugin lives in `bundles/subagent/`, the built-in Chat reference app lives in
`bundles/chat/`, and the second non-chat reference app, Automation, lives in `bundles/automation/`;
later built-ins land here in their own milestones.

A repository package is one directory with the documented `manifest/v1` layout:

```text
<package-name>/
  |-- app.toml
  `-- host/
        |-- init.lua       # entry source declared by `entry = "host/init.lua"`
        `-- lib/...        # optional package-local Lua modules under `host/`
```

The package-local `require` root is the canonical package root, so a module under `host/lib/` is
loaded as `require("host.lib.<module>")` (for example the default-loop plugin loads
`require("host.lib.loop")`). Package roles are closed by the manifest: an `app` is launchable and
owns instances, a `plugin` contributes services, tools, events or UI, and a `skill` contributes
skill definitions. Only app packages may declare the `main` UI slot and an explicit execution
instance policy. The manifest is the closed `manifest/v1` `app.toml` subset parsed by
`freya_runtime::manifest`; capability entries are requests only and never grants.

The package directory must contain `app.toml` as a regular file at its root and resolve its entry
under the package root. Package ids must be unique across `bundles/`, `plugins/` and `skills/` (see
the repository conformance test). The runtime discovers configured repository package roots through
`freya_runtime::package::discover_packages` (and scans the existing `bundles/`, `plugins/` and
`skills/` roots by default during desktop composition), binds each manifest into a runtime
`LuaPackage` and assembles launchable app bundles with private plugins without executing package
code on discovery. Host-owned package installation through `PackageStore` and the explicit-runner
`LuaRocksAdapter` is implemented in `freya-runtime::package`; remote registry/network fetch drivers
and package store signing/verification are not implemented yet. Desktop executable packaging,
platform artifact signing and release automation live in `scripts/package_desktop.py`,
`scripts/test_package_desktop.py` and `.github/workflows/release.yml` (see
[docs/architecture.md](../docs/architecture.md)), and do not sign Lua package payloads. Host-invoked
runtime package hot reload is implemented in `freya-runtime` through the `RuntimeHandle`
`reload_app`/`reload_plugin`/ `reload_discovered_package`/`reload_package_from_root` APIs for app
and private plugin packages, including package roots installed by `PackageStore`.

## Built-in default-loop plugin

`bundles/default-loop/` is the package `freya.default-loop` (`kind = "plugin"`, version `0.1.0`). It
declares and registers one service, `freya.default_loop`, implemented in `host/init.lua` and
`host/lib/loop.lua`. The service table is documented in `docs/lua-host.md` (and
`docs/CN/lua-host.md`): operations `run`, `start`, `status`, `take` and `cancel`; bounded loop
requests with explicit policy limits and explicit `never`/`always`/`tool_names` approval policy;
deterministic prompt-section assembly through `freya.prompt.collect`; backend hook names
`freya.default_loop.before_model` (transform), `freya.default_loop.after_model` (observe),
`freya.default_loop.before_tool` (transform and intercept) and `freya.default_loop.after_tool`
(observe); guarded tool calls through `freya.tools.invoke`; cooperative steer consumption through
`freya.run.take_input`; and awaitable approval through `freya.approval.request` in the async `start`
operation. App bundles mount it as a private plugin by declaring an `inject` dependency on
`freya.default_loop`. The package contains all agent-loop, prompt and approval policy; the runtime
provides only generic capabilities. Host capability checks inside the loop evaluate the original
caller principal that invoked `freya.default_loop`; the provider's own grants never widen that
caller. A package calling the loop must declare and be host-approved for the capabilities its loop
work uses, including `CapabilityRequest::ToolCall` on the calling activation for guarded
`freya.tools.invoke` calls.

## Built-in subagent orchestration plugin

`bundles/subagent/` is the package `freya.subagent` (`kind = "plugin"`, version `0.1.0`, entry
`host/init.lua`, package-local modules `host/lib/subagent.lua` and `host/lib/spec.lua`, metadata
title `Freya subagent`). Its closed manifest provides `freya.subagent`, declares the
`freya.subagent` service and injects `freya.default_loop`; app bundles that inject `freya.subagent`
mount `bundles/default-loop` before `bundles/subagent`, and the plugin alone registers no app
bundle. All subagent orchestration, tracking, validation and error-mapping policy lives in this Lua
package; the runtime and Lua host contain no subagent concept. The documented service contract is in
`docs/lua-host.md` (and `docs/CN/lua-host.md`).

The service takes one closed operation table
`{ op = "submit" | "fan_out" | "status" | "result" | "list" | "cancel" | "clear", ... }` and returns
bounded `{ ok = true, ... }` or `{ ok = false, error = { code, message } }` tables. Operations:

- `submit` takes `{ op = "submit", spec = <spec> }` and returns
  `{ ok = true, subagent_id, job_id, state = "queued", label }`. The subagent id is the generic host
  job id (`job:<n>`); it is never reused while live and is checked against the local activation's
  tracked records. At most 16 records are tracked per plugin activation. When a new accepted
  submission needs room, the oldest terminal record is evicted deterministically; when all 16 are
  active the submission fails with `SUBAGENT_HISTORY_FULL` before reaching the host job primitive.
  Rejected submissions preserve every prior record and submit no host job.
- `fan_out` takes `{ op = "fan_out", specs = { <spec>, ... } }` with 1 to 8 specs, validates and
  reserves capacity for all of them before submitting any job, cancels already-submitted batch jobs
  best-effort if a later host submission fails, and returns
  `{ ok = true, count, subagents = { { subagent_id, job_id, state = "queued", label }, ... } }` in
  submission order.
- `status` takes `{ op = "status", subagent_id }` and reconciles from the authoritative
  `freya.jobs.status` record, returning
  `{ ok = true, found = true, subagent_id, job_id, label, state, result?, error?, job_error? }`.
  `result` takes `{ op = "result", subagent_id }` and returns the succeeded result shape,
  `SUBAGENT_NOT_FINISHED` for an active job, `ok = false` with normalized `error` and `job_error`
  for a failed job, and `SUBAGENT_CANCELLED` for a cancelled job.
- `list` takes `{ op = "list" }`, reconciles all records, drops entries the host no longer retains
  and returns `{ ok = true, entries, count, active, finished }` in creation order with bounded
  `{ subagent_id, job_id, label, state, error? }` entries.
- `cancel` takes `{ op = "cancel", subagent_id }`, maps to `freya.jobs.cancel(subagent_id)`, is
  idempotent for terminal jobs and returns `{ ok = true, subagent_id, job_id, cancelled, state }`.
  `clear` takes `{ op = "clear" }`, requests best-effort cancellation of active tracked jobs, drops
  all tracked records and returns `{ ok = true, cleared, cancelled }`.

A subagent spec is a closed table: `input` is the required non-whitespace task prompt (1 to 16384
bytes), `model` is the required explicit model reference (1 to 256 bytes; no provider-specific
default is hardcoded), optional `system` is at most 16384 bytes, optional `prompt_context` is a
JSON-encodable value bounded to 65536 encoded bytes, optional `policy` is the closed default-loop
policy table with the same fields and ranges as `bundles/default-loop`, and `approval` may be
omitted or explicit `"never"` because subagent jobs execute the synchronous default-loop `run`
operation; any other approval policy fails with `SUBAGENT_APPROVAL_UNSUPPORTED`. Closed validation
failures return stable `SUBAGENT_INVALID_REQUEST`, `SUBAGENT_EMPTY_INPUT`,
`SUBAGENT_INPUT_TOO_LARGE`, `SUBAGENT_MODEL_TOO_LARGE`, `SUBAGENT_SYSTEM_TOO_LARGE`,
`SUBAGENT_PROMPT_CONTEXT_TOO_LARGE`, `SUBAGENT_APPROVAL_UNSUPPORTED` or `SUBAGENT_HISTORY_FULL`;
unknown, foreign, cross-instance, cleared, evicted or stale ids fail closed with `SUBAGENT_UNKNOWN`
(malformed ids with `SUBAGENT_INVALID_REQUEST`); active result reads return `SUBAGENT_NOT_FINISHED`;
host job rejections preserve their structured codes (`JOB_FULL`, `JOB_REJECTED`, `HOST_UNAVAILABLE`,
...). Job capacity, concurrency and terminal retention are the generic `job/v1` bounds.

Execution uses one generic `freya.jobs.submit({ label, input = <loop request>, run })` job per
subagent. The one-shot Lua callback calls
`freya.services.call("freya.default_loop", { op = "run", request = <validated loop request> })` and
maps a completed loop result into a bounded closed job result
`{ ok = true, stop_reason = "completed", text, model, turns, tool_calls, hook_failures, messages }`
(text at most 16384 bytes, model 256 bytes, at most 32 messages with 4096-byte text/tool content and
16 bounded tool-call summaries per assistant message). Loop failures raise structured callback
markers `[SUBAGENT_LOOP_FAILED]`, `[SUBAGENT_LOOP_REJECTED]`, `[SUBAGENT_CANCELLED]`,
`[SUBAGENT_EXECUTION_FAILED]` or `[SUBAGENT_INVALID_RESULT]`, which the host job primitive records
as a bounded `CALLBACK_FAILED` failure whose message preserves the marker and loop code; status and
result normalize the marker into `error = { code = "SUBAGENT_*", message }` and expose the raw
bounded host `job_error`. Failures isolate to one job. Tool calls execute through the default loop's
guarded `freya.tools.invoke` with the requesting caller principal propagated through the subagent
service call and the generic job work context: the executing activation is the default-loop
provider, but capability checks evaluate the original caller's subject, so the host grants
`CapabilityRequest::ToolCall` to the caller activation that invoked `freya.subagent` (for example
the app package), not to `freya.default-loop`; a provider grant never widens the caller. Ungranted
or failing tool calls remain model-facing transcript errors and the loop still completes. Every job
records its ordered `workflow_transition` facts automatically on the durable `job:<n>` event stream.

Records are in-memory per plugin activation and always reconcile from authoritative host job records
on status, result, list and cancel, so a cancelled or late job never reports a false result. Unload,
reload generation change, app stop and runtime drop cancel jobs and discard records through the
existing plugin and job lifecycle; a fresh activation rejects stale ids as `SUBAGENT_UNKNOWN`. The
Lua `freya.services.call` seam is synchronous on the realm owner thread, so a job callback running
the default loop occupies the subagent plugin realm until the loop completes or its host job
cancellation token fires; queued subagents cancel promptly via the service `cancel` operation, while
cancelling a gated running default loop uses the host job cancellation path
(`RuntimeHandle::cancel_job`, which signals the shared cancellation token so the default loop
unwinds promptly) or waits for a free realm. Tests in
`crates/freya-runtime/tests/subagent_plugin.rs` plus the package conformance and bundle tests cover
discovery and transitive provider-before-dependent assembly, bounded loop/tool/prompt-context
behavior, validation without state loss, fan-out concurrency ordering, queued and gated-model
cancellation, failure isolation, deterministic 16-record eviction, host `JOB_FULL`, durable
`job:<id>` facts across stop and file reopen, two-instance isolation and stop cleanup.

Remaining gaps around subagents: there is no subagent UI, no durable subagent projection/history
folded from `job:<n>` facts, no generic approval policy for subagents (the async default-loop
`start` path is not used yet), no cold resume and no per-module hot replacement; a subagent plugin
reload uses the runtime package reload flow with a fresh realm, and subagent orchestration remains a
replaceable Lua plugin rather than a runtime capability.

## Built-in Chat reference app

`bundles/chat/` is the built-in reference app package `freya.chat` (`kind = "app"`, version `0.1.0`,
entry `host/init.lua`, modules `host/lib/chat.lua` and `host/lib/transcript.lua`). Its closed
manifest declares `ui = "ui/v1"`, `ui_slots = ["main"]`, `inject = ["freya.default_loop"]`,
`instances = "single"`, `background = false`, metadata title `Freya Chat`, commands `chat`, `clear`
and `history`, and `model = true` plus `tool_call = true` capability requests (declaration requests
only; they grant nothing). App bundle assembly resolves the `freya.default_loop` provider and mounts
`bundles/default-loop` as the app's private plugin. Chat is app data and policy only: the runtime
and the default loop contain no chat or persona semantics. For guarded tool calls the host approves
`CapabilityGrant::ToolCall` for the Chat app activation, because the delegated service context
evaluates the original Chat caller subject rather than the default-loop provider's grants.

The app registers one `ui/v1` view, `chat.main` in the `main` slot titled `Chat`. It renders a
bounded, labeled `scroll` transcript (`Conversation transcript`) with one labeled `panel` and `text`
per entry under deterministic `entry-<seq>` keys; entries are `You: ...`, `Assistant: ...` and
`Tool: <name>: <result>`. The transcript is capped at 32 entries, 32 KiB total and 4096 bytes per
entry, trimming oldest entries first; the empty transcript shows a fixed muted empty-state text.
Below it are a bounded `Status: ...` line with status tone (`Ready`, `Waiting for model`,
`Completed`, `Cancelled` or `Error: <code>: <message>`), a visible `Pending: ...` indicator, and a
labeled `Message composer` panel containing a controlled `text_input` (`composer-input`, label
`Message`, action `compose`), a primary `Send` button (`send-button`, action `send`) and a secondary
`Clear chat` button (`clear-button`, action `clear`). Every node uses only closed `ui/v1` node
types, fields and style tokens; no URLs, remote assets, file paths or host objects enter the tree.

UI actions: `compose` accepts `{ value = <string> }` (the controlled input payload), rejects
oversized values without replacing the previous draft, and updates the pending composed draft;
`send` accepts an empty button payload or an optional bounded `message`/`value` string, validates a
non-empty message of at most 4096 bytes, calls
`freya.services.call("freya.default_loop", { op = "run", request = { ..., approval = "never" } })`
synchronously, clears the draft on an accepted turn and updates transcript/status, and rejects
empty/oversized/malformed input with bounded status and no transcript or draft loss; `clear` resets
transcript, draft, pending state and status. UI actions re-render through the runtime's authorized
action path; old action tokens become stale.

App commands: `chat` accepts `null` (consumes the pending composed draft from the UI `compose`
action) or a closed table
`{ message | input, model?, system?, policy?, prompt_context?, approval? }`. `model` defaults to
`scripted/freya.local` so the desktop scripted provider works without extra configuration; `system`
defaults to the bounded app prompt `"You are Freya Chat, a concise and helpful assistant."`;
`policy` and `prompt_context` pass through to the default loop (with the default loop validating its
closed ranges and request shape). `approval` accepts only `"never"`; any other value fails closed
with `CHAT_APPROVAL_UNSUPPORTED` because the synchronous loop `run` operation cannot await approval.
Validation failures return `{ ok = false, error = { code, message } }` with stable
`CHAT_INVALID_REQUEST`, `CHAT_EMPTY_MESSAGE`, `CHAT_MESSAGE_TOO_LARGE`, `CHAT_MODEL_TOO_LARGE`,
`CHAT_SYSTEM_TOO_LARGE` or `CHAT_APPROVAL_UNSUPPORTED`; a default-loop validation rejection keeps
its own structured code (for example `LOOP_INVALID_REQUEST`). Rejections keep the previous
transcript and draft and show the bounded error status. `clear` accepts `null` or an empty table and
resets state; `history` accepts `null` or an empty table and returns the bounded transcript entries,
count, trimmed count, status and draft. Commands update state and invalidate `chat.main` before
returning.

Run, loop, steer and cancel behavior: `chat` executes the default loop inside the active app run, so
the service-call seam preserves the run id; model streaming emits transient `RunEvent` stream chunks
on that run (never durable log facts) and the Rune run strip renders them. When the model calls a
mounted, granted tool, the default loop executes it through guarded `freya.tools.invoke` and Chat
maps the loop's tool messages into bounded `Tool:` transcript entries while tool errors remain
model-facing JSON results. Cooperative steer input queued on the run is drained by the default loop
at the next model-turn boundary and appended as `You:` transcript entries. Cancelling the run makes
the synchronous service call finish as cancelled; Chat appends only the accepted user messages, sets
status `Cancelled`, never appends a false assistant or tool answer for the cancelled turn, and still
publishes the updated view (the view is scheduled dirty before the turn starts because the trailing
invalidation on a cancelled run context is rejected). Model, loop or service failures become bounded
error status and keep the transcript consistent without inventing assistant text.

Multi-turn context policy is app-owned: the default loop still receives one current `input`. Chat
prepends a bounded history block (`Conversation so far:` with recent `user:`/`assistant:` lines,
4096-byte budget and 512 bytes per line, skipping tool/status entries) to the request `system`
prompt; the base system prompt is capped at 8192 bytes and the combined system text at 16384 bytes
(the default loop limit). The transcript stays the UI/display record.

Desktop usage: a `profile/v1` document can select `default_app = "freya.chat"` and the scripted
provider model `scripted/freya.local` (`provider = "scripted"`, `model = "freya.local"`). Desktop
composition then lists the launcher entry titled `Freya Chat` with the private `freya.default-loop`
plugin, starts the app as the default app, renders the Chat view in the main slot and accepts
controlled UI input, synchronous `Send`, and host run strip commands (`chat` with null input
consumes the composed draft), steer/cancel and bounded stream/event display. Package conformance,
discovery, bundle, runtime Chat (`crates/freya-runtime/tests/chat_app.rs`) and headless Rune
desktop/shell (`projects/freya-rune/tests/chat_app.rs`) tests cover these contracts.

Remaining gaps around Chat: the transcript is in-memory per app instance and is not a durable
projection yet; an app-specific durable Chat transcript projection (folding `eventlog/v1` message,
steer and run facts), live projection transport and Rune reconnect UI remain later milestones, as
does a generic guarded tool approval UI policy outside the explicit default-loop input (Chat rejects
non-`never` approval). The generic Rune host run controls (start, steer, cancel and bounded
transient run event display) are implemented in `projects/freya-rune`.

## Built-in Automation reference app

`bundles/automation/` is the second built-in non-chat reference app package `freya.automation`
(`kind = "app"`, version `0.1.0`, entry `host/init.lua`, modules `host/lib/automation.lua` and
`host/lib/operations.lua`). Its closed manifest declares `ui = "ui/v1"`, `ui_slots = ["main"]`,
`instances = "single"`, `background = false`, metadata title `Freya Automation`, description and app
commands `submit`, `cancel`, `refresh`, `list` and `clear`. It declares no `inject` dependency, no
provided service, no capability request and no config schema: bundle assembly produces an
independent `freya.automation` bundle with zero private plugins, and the app uses only generic host
primitives (`freya.ui`, `freya.jobs`, `freya.async` and `freya.app`) with no model, chat, persona or
agent-transcript concept. That independence is the evidence that the host and shared semantic UI are
not chat-specific.

The app registers one `ui/v1` view, `automation.main` in the `main` slot titled `Automation`. Its
bounded tree uses only closed node types, fields and style tokens. The `Automation job request`
panel holds a controlled `text_input` (`task-input`, label `Task input`, placeholder
`Enter text for the automation job`, action `compose`), a row with a `select` (`operation-select`,
label `Operation`, options `checksum`/`Checksum`, `words`/`Word count` and
`pairs`/`Parse key=value pairs`, action `select_operation`) and a `checkbox` (`hide-finished`, label
`Hide finished jobs`, action `toggle_filter`), and a row of buttons: primary `Submit job`
(`submit-button`, action `submit`), secondary `Cancel selected` (`cancel-button`, action `cancel`),
secondary `Refresh jobs` (`refresh-button`, action `refresh`) and ghost `Clear jobs`
(`clear-button`, action `clear`). Below the form are bounded status, summary and filter text lines:
`Status: ...` (`automation-status`), `Jobs: N tracked, M active, K finished` (`automation-summary`)
and `Showing all jobs` or `Showing active jobs only` (`automation-filter`). The
`Automation job history` panel holds a controlled `select` (`job-select`, label `Selected job`,
options derived from tracked jobs, action `select_job`) and a labeled `scroll` (`job-scroll`, label
`Automation job list`) listing newest-first labeled `panel`s with deterministic `job-<n>` keys
derived from the host job id. Each job panel shows `<job_id> | <operation> | <state>`,
`Input: <bounded preview>` and a bounded detail line (`Result: ...`, `Error: ...` or `State: ...`);
missing jobs and active-only filtering show fixed muted empty-state text. Nodes carry no URLs,
remote assets, file paths or host objects.

App bounds: task input 2048 UTF-8 bytes, input preview 64 bytes, status 512 bytes, job detail 512
bytes, host job label at most 128 bytes, at most 16 tracked job entries and deterministic `job-<n>`
node keys; the rendered tree stays far below default `UiLimits`. The app keeps only in-memory form
and job-history state per app instance; it is not a durable projection. Job work is a pure
deterministic Lua callback over the bounded input with no model, network, file or host call:
`checksum` computes an FNV-1a 32-bit hex digest and byte count, `words` reports word, line and byte
counts, and `pairs` strictly parses `key=value;key=value` pairs (non-empty keys and values, unique
keys, no empty segments) into a count and ordered comma-joined key list. Malformed `pairs` input
raises `AUTOMATION_INVALID_PAIRS: ...`, which the host job primitive records as a bounded `failed`
record with `CALLBACK_FAILED`.

UI actions accept closed payloads and update app state only on success: `compose` accepts
`{ value = <string> }` and rejects values over 2048 bytes without replacing the previous draft;
`select_operation` accepts `{ selected = <string> }` restricted to the three operations;
`toggle_filter` accepts `{ checked = <boolean> }`; `select_job` accepts `{ selected = <string> }`
for a tracked job id; `submit` accepts `null` or an empty table and submits the composed draft and
operation, clearing the draft and selecting the new job only on an accepted submission; `cancel`
accepts `null` or an empty table and cancels the selected job; `refresh` accepts `null` or an empty
table and reconciles every tracked job through `freya.jobs.status`; `clear` accepts `null` or an
empty table, requests best-effort cancellation of active tracked jobs and resets input, operation,
filter, selection, history and status. Runtime dispatch re-renders after every action and rotates
action tokens, so earlier tokens are stale.

App commands: `submit` accepts `null` (consumes the composed draft) or a closed table
`{ input | text, operation? }` (exactly one of `input` or `text` is required; `operation` defaults
to the current selected operation and a supplied input does not consume the composed draft);
`cancel` accepts `null` (the selected job) or `{ job_id = <string> }`; `refresh` accepts `null` or
an empty table and reconciles jobs; `list` accepts `null` or an empty table and returns the bounded
entries, count, active and finished counts, selection, form state and status; `clear` accepts `null`
or an empty table and resets state. Validation failures return
`{ ok = false, error = { code, message } }` with stable `AUTOMATION_INVALID_REQUEST`,
`AUTOMATION_EMPTY_INPUT`, `AUTOMATION_INPUT_TOO_LARGE`, `AUTOMATION_UNKNOWN_OPERATION`,
`AUTOMATION_HISTORY_FULL`, `AUTOMATION_NO_JOB_SELECTED` and `AUTOMATION_UNKNOWN_JOB`; host job
rejections preserve their structured code (`JOB_FULL`, `JOB_REJECTED`, `HOST_UNAVAILABLE`, ...) in
the bounded error status. Rejections preserve the previous form, selection and tracked entries;
commands mark `automation.main` dirty before returning with a guarded trailing invalidation.

Job and asynchronous state contract: an accepted `submit` calls
`freya.jobs.submit({ label, input = { operation, text }, run = <callback> })` and immediately
returns the bounded receipt without blocking the realm owner thread. Each tracked entry is added in
memory (up to 16) and the oldest terminal entry is evicted first when a new accepted submission
needs room; when all 16 tracked entries are active the submission is rejected with
`AUTOMATION_HISTORY_FULL` before reaching the host job primitive. Each accepted entry spawns one
tracked `freya.async.spawn` task that suspends on `freya.jobs.wait(job_id)`, reconciles the entry
from the authoritative terminal record or `freya.jobs.status` outcome (succeeded result summary,
bounded failure code/message or cancelled) and then calls `freya.ui.invalidate("automation.main")`.
The callback itself never mutates app state, so a cancelled or late job can never display a false
result: the runtime settles the terminal record first and ignores late callback results. UI
completion is therefore observed through the tracked wait invalidation when available and always
through explicit `refresh`, `clear` or `list` reconciliation; there is no automatic timer and no
app-specific host refresh hook. A cancelled queued job settles promptly as `cancelled`; a running
Lua callback is not preempted (the runtime's bounded instruction rules apply), but its record
settles `cancelled` and the waiter maps that authoritative state. `clear` cancels active tracked
jobs best-effort and drops their entries so later waiter wakes are ignored without invalidating the
view; `refresh` drops entries the host no longer retains; stopping the instance cancels and removes
every job and tears down the waiter tasks, so a relaunched instance starts clean. Job lifecycle
facts remain on the host durable `job:<n>` streams, and `Runtime::with_job_limits`
capacity/concurrency/retention and `JOB_FULL` rejections are exercised by the app tests.

Desktop usage: a `profile/v1` document can select `default_app = "freya.automation"` with no model
selection; desktop composition uses the provider-less runtime, lists the `Freya Automation` launcher
entry with no private plugin beside `Freya Chat`, launches the app by default and renders the
Automation view in the `main` slot. Headless shell tests cover controlled text input, select,
checkbox and button interaction, job results and failures in the presented snapshot, refresh, clear,
UI-thread responsiveness without runtime or Lua calls, and stop/relaunch cleanup. Package
conformance, bundle, runtime (`crates/freya-runtime/tests/automation_app.rs`) and Rune desktop
(`projects/freya-rune/tests/automation_app.rs`) tests cover these contracts.

Remaining gaps around the built-in reference apps: both Chat and Automation keep their app state in
memory per app instance and are not durable projections yet; app-specific durable projections
(including the Chat transcript projection and optional Automation history projection folding the
host `job:<n>` facts), live projection transport and Rune reconnect UI remain later milestones, as
do a generic guarded tool approval UI policy outside the explicit default-loop input (Chat rejects
non-`never` approval), Lua start-run/RunEvent SDKs, the Lua model streaming SDK, tool streaming
integration, a desktop package installer UI or local package store wiring, remote package
registry/network fetch drivers, package store signing/verification, a Rune full app reload UI,
per-module hot replacement, durable app state migration across reloads and a skill runtime. The
generic Rune host run controls (start, steer, cancel and bounded transient run event display) are
implemented in `projects/freya-rune`.
