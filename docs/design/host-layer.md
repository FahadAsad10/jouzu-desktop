# Host layer: state ownership, contract and error model

Status: draft (2026-11-16), for discussion. Baseline: develop `d89f8a2`
(1.1.3-rc.2). Part of a three-layer design: [runtime](runtime-layer.md),
**host** (this document) and [UI](ui-layer.md).

This document covers the host and its HTTP/SSE API. Its readers are the people
writing the host and anyone writing a client (the desktop UI, nsh, scripts). It
describes no screens; what a person sees is in the UI document.

## 1. Responsibilities

- The host is the only owner of session state, configuration operations and
  errors. Models are runtime facts: the host relays each runtime's own answer.
- Runtime events and runtime text reach the host only. The host classifies them,
  removes duplicates and writes the result into its snapshots. Clients render
  snapshots; they never parse runtime text.
- The host never trusts the caller. Every command checks its preconditions and,
  when they fail, refuses with a typed code. The host does not wait or fall back
  on the caller's behalf.
- The host knows nothing about layout. It exposes state and commands, not copy
  or screens.

## 2. State ownership

| State | Single owner | Copies today (to be removed) |
|---|---|---|
| Models: list, a session's model, thinking level | each session's runtime, relayed in `SessionView` | Desktop's control program builds a second list (`available-models`) that `set_model` does not use. Host: `models.rs` cache, filter and retry; the default adopted on `GET /v1/models`. UI: catalog list fetched once, per-session list, stored preference, Settings list |
| Run state, including runs started by Flow | host `Session.run` | Host: `active_turn` and `status = Running` disagree. UI: infers busy on its own |
| Queue of messages sent during a run | host `Session.queue` | UI-local queue |
| Configuration operations | host `ConfigQueue` | One operation at a time with `409`, partly queued in the UI, bypassed by environment save |
| Errors | host error slots (section 6) | UI builds one notice list from about 14 inputs |
| Runtime installation: present, current, being installed ([0029](../decisions/0029-runtime-installation-owned-by-host.md)) | host `Installation`, in `AppView.installation` | Shell: `runtime_report`, `runtime_install`, `jouzu_update`, `git_bash_install`, `terminal_install`, `repair_jouzu`, `image_tool_ensure`, its own `active.json` reader. Host: runtime files looked up again at each start (`runtime-missing`), a second `active.json` reader, `/v1/status` file checks. UI: `runtimePresent` |

## 3. Runs

- A run starts on the runtime's `agent_start` and ends on `agent_settled`,
  whoever started it (the person, or the runtime itself: Flow, an extension).
  `run.origin` records who (`user` / `runtime`). The host keeps exactly one run;
  status (`running`, waiting on an approval or question, `idle`) is derived
  from it, never stored beside it.
- A send claims the run only when none is in progress and no prompt of ours is
  still unanswered; claiming and the queue check happen together, so a message
  never waits behind a run that has just ended. Otherwise it goes to the queue.
- The prompt is written only if its run is still the one in progress. If the
  runtime starts a run of its own first, that run replaces ours and our message
  goes back to the front of the queue (`delivering` while the runtime still has
  the prompt, `queued` otherwise); the runtime's answer to the prompt decides
  what happens to it (refused: steered into the run; `handled`: done or held;
  `started`: it is the run).
- During a run, queued messages are handed over as steers once the run takes
  them: it is streaming and its first reply has started, and it is not retrying,
  compacting or stopping. Until then they stay `queued`.
- Stop is one host command for the run in progress, whoever started it. The
  host decides how: a prompt still parked for the runtime's start is removed
  (`cancelled`); anything else is aborted (`cancelling`, shown as the run's
  phase), and a run that starts only after Stop is aborted when it does.
  Waiting messages are returned to the caller (`returned`), who continues or
  discards them.
- Queue states: `queued` (waiting for the run), `delivering` (the runtime has it
  and has not answered; it can no longer be edited or removed), `held` (an
  extension took it and delivers it itself), `returned` (after Stop).
- A message leaves the queue only after the runtime confirms it used it.
- A saved session's queue is kept in the host home (`waiting-messages.json`,
  keyed by the session file) whenever it changes. A session opened for that file
  again, after a host restart or in place of one that ended, gets its waiting
  messages back as `returned`: the runtime that had any of them is gone, so the
  user continues or discards them. Nothing is sent again on its own (#162).
- The session owns its messages whatever its runtime does. While the runtime is
  starting or being replaced after it exited (`recovering`), a message is
  accepted and waits for it. A stopped session starts a runtime again for the
  next message (the same session, no reopening by the client). A runtime that
  exits while its session waits for nobody (idle, nothing queued, no client
  shows or follows it) is not replaced then: the session stops and starts one
  for its next message or when it is opened, so runtimes that go down together
  are not all restarted against the session the user is in. A runtime that
  exits before it answered is a failed start and is recovered. Only a failed
  session refuses (`session-stopped`) until the user restarts it.
- Open question: confirm that a message sent while a Flow run is streaming is
  delivered as a steer under these rules.

## 4. Models

- Models are runtime facts. When a runtime attaches or restarts, the host reads
  `get_state`, `get_available_models` and `get_available_thinking_levels` and
  puts the answers in `SessionView` as they are, with no filter.
- The host keeps the runtimes' latest answer: the last list any runtime gave and
  the model a blank runtime reported at start. Every runtime reads the same
  configuration, so this is what the next runtime will say. It is shown, never
  decided by: a session whose runtime has not answered yet shows that list and
  `model.expected`; its own answer replaces them. `GET /v1/models` serves it while
  no warm runtime is ready. A configuration change forgets it, and answers from
  runtimes started before the change are not taken.
- A session's model state is `resolving` (the runtime has not answered, or the
  client's pick is on its way), `ready` or `none` (the runtime reports none).
  `resolving` belongs to a runtime: it exists only while one works for the
  session. When that runtime ends (stopped, failed, exited) what it was asked
  ends with it: the session keeps the model its last runtime reported, a pick
  it never applied stays on the session, and the state is `ready` with that
  pick or model. A session without a runtime is never `resolving` while it has
  a model to show. The next runtime gets the pick (or that model).
- Send is refused (`no-model`) only when the state is `none`. While it is
  `resolving` the message is accepted and waits; it reaches the runtime once the
  model is `ready`, or fails with `no-model` at that message. A new session can
  be sent to the moment it exists.
- A new conversation can be created with the client's pick (its last choice).
  The host sends it to the runtime (`set_model`) as soon as the runtime's own
  list offers it; until then the model is `resolving`, so no message goes out on
  the model it replaces. A pick the runtime does not list is dropped. A pick made
  before the runtime answered waits the same way.
- Changing the model later calls RPC `set_model` for that session only. On
  failure the command returns `model-unavailable` with the runtime's text; the
  session keeps its model. The host writes no default.
- The thinking level is the runtime's: the host follows `thinking_level_changed`.
- **Preparing the Jouzu home.** No runtime starts before the host has prepared
  the home: once when the pool starts, and again after the installation
  changed. The host runs `prepare.mjs` through the configuration queue (in turn
  with every other write): it writes the shell and npm values in the runtime's
  `settings.json` only when they change, never a value the person set, and the
  runtime's entry script writes no file. A settings file that cannot be written
  does not stop runtimes; the reason is the result of `prepare` (#268). The
  profile is still applied by the runtime at its first start, under its
  `profile.lock`; until one runtime has answered, only one starts at a time
  (#94). Its lock handling is the runtime's (jouzu#55).
- The warm status names the step the start the screen waits for is at
  (`prepare`, `process`, `loading`, `session`) and the limit after which the
  host gives up on it and says why (`limitMs`). The screen renders both.
- A new session starts its runtime when it is created (a warm one when ready).
  Its file is the runtime's own: the blank session a runtime opens at start in
  its folder. A new session takes over that session as it is (the warm
  runtime's `get_state` names its file and model), so its first message takes
  the same path as every later one, with no `switch_session`. The host writes no
  session file of its own. Without a warm runtime for the folder, the session's
  file is known once its runtime reports it.
- A model change the runtime makes on its own (a slash command) is not reported
  in RPC mode; the host does not work around that (runtime G3). A new runtime for
  the session (recovery) makes the model `resolving` again until it answers; the
  session keeps showing its model meanwhile and hands it to the new runtime.
  Queued and retried turns wait for `ready` like a send.
- After a configuration operation the host recycles the warm runtime and every
  open session's runtime opens its own file again (`switch_session`), which
  makes it read catalogs, credentials and model settings anew: idle sessions at
  once, busy ones when their run ends. A message sent meanwhile waits as at
  start. A new conversation nothing was said in keeps the model it showed.
- **Configuration generation.** Every configuration write goes through the
  queue (section 5), so only the host knows that configuration changed. Each
  change raises `AppView.configGeneration`, forgets the runtimes' earlier
  answers and recycles the warm runtime. `AppView.models` is `updating` from
  that moment until a runtime started under the new generation answered
  `get_available_models`; then it is `ready` with that list and the start model.
  Each answer for the current generation publishes `app.updated`; a late answer
  from an older runtime is not taken. A client renders `AppView.models` and never
  polls, refetches or keeps a list of its own; while `updating` it offers no
  list. `GET /v1/models` still asks a ready warm runtime directly.

### 4.1 Tools and the image report

The image report is for Settings → Tools and the `jouzu-image` extension only.
The provider list, names and sign-in state that Model providers, the model
picker and the Tools card show come from the configuration program
(`AppView.settings.providers` and `credentials`, from `control.mjs`), loaded with
the settings when the host starts.

| Fact | Single owner | Where |
|---|---|---|
| Which providers exist, their names, sign-in and key support, which are added and with what credential type | the runtime, reported by the configuration program | `AppView.settings.providers` (`id`, `name`, `oauth`, `oauthName`, `apiKey`) and `credentials` (`providerId`, `type`: `oauth` / `api_key`) |
| Which added providers can make images, their models and sizes | the extension's image adapters (`shisa.mjs`, `codex.mjs`, the runtime's image models), with the runtime's credentials | `agent/jouzu-desktop/providers.json` `image`, written only by the extension |
| The user's choices (switch, provider, model, size, images per call, reviewed tools) | host | `agent/tools.json`, written only by the host (`PATCH /v1/tools`) and read by the extension at every turn and call |
| The choice in effect | one pure function, `jouzu-image/choice.mjs` `effectiveChoice` | imported by the extension and by the Tools card; not stored |

- **No default provider.** Nothing is chosen for the user. Until a provider is
  saved, `effectiveChoice` gives none and the tool is not offered to the model.
  A saved provider that is no longer in the report is not replaced by another.
- **When.** The host starts every runtime with
  `JOUZU_DESKTOP_CONFIG_GENERATION=<host start>-<generation>`. In
  `session_start` the extension writes the report for that generation, unless
  one is already there (then the services are not asked again), and announces it
  with `ctx.ui.setStatus("jouzu-desktop-providers", "<generation> <time>")`, the
  documented extension-to-client channel. The host reads the report when the
  announcement for the current generation arrives (from a warm runtime or a
  session's); the announcement is never shown as a status line. A runtime of an
  older generation leaves a newer report alone. Nothing is sent as a `prompt`.
- **No report.** A runtime that answered `get_state` and announced no report
  within 60 s has no extension to write one: `AppView.tools` is `unavailable`,
  with the reason. A later announcement replaces that.
- **Check again** (`POST /v1/tools/refresh`) is a new configuration generation,
  the path a sign-in or a saved key takes.
- **Write-back.** A generation refused for a lasting reason (plan, credit,
  sign-in) is written into the report by the extension and announced again; the
  provider is not offered again in that generation.
- **Added** is the runtime's `getProviderAuthStatus(id).configured`. An added
  provider whose credential the runtime will not hand out (`getProviderAuth`
  gives none, as for a key saved for a sign-in-only provider, #289) is listed in
  the image report as `sign-in-refused`.
- **AppView.tools** is `{ settings, report, state, reason }`, `report` being the
  image report. `state` is `checking` until the report for the current
  generation arrived (the last one stays for reference), then `ready`, or
  `unavailable`. `GET /v1/tools` returns the same block.
- **Saving** is `PATCH /v1/tools` with only the fields that changed. The host
  checks types and ranges only: an empty provider or model means "not chosen",
  and turning the switch off is `{ "enabled": false }` whatever else is saved.
  Whether a choice can be used is the report's answer, not the host's. Saving
  restarts nothing.

## 5. Configuration queue

- Every operation that changes configuration (save key, sign in, refresh the
  catalog, save environment variables, language) goes through one host queue and
  runs serially. `409 control-busy` is removed.
- Each operation immediately gets an `operationId` and its queue position.
  `AppView.config` shows what is running, what is queued and the last result of
  each kind of operation.
- Operations in different scopes never block each other: while the queue is
  busy, sending, Stop and model changes in sessions work as usual.
- A request is `POST /v1/config/{kind}`. The body is checked against its kind
  (field names, types, lengths); anything else is refused with `config-invalid`
  and never reaches the control program, which gets only the kind's own fields.
  The answer is `202 {operationId, position}`, never the outcome; an unknown
  kind is `config-unknown-kind`, a full queue `config-queue-full`. A queued or
  running operation is cancelled with `POST /v1/config/operations/{id}/cancel`.
- `AppView.settings` is the control program's answer: read when the host starts
  and returned by every operation. What belongs to one operation (a catalog
  refresh's outcome, a held revision) is in that operation's
  `lastResult[kind].params`, not in the settings. An operation for one
  provider (its key, sign-in, removal, default model or custom connection)
  names it in `lastResult[kind].provider`, so its result is shown at that
  provider only; the others carry `null`. A failure's `text` is the control
  program's sentence and, when the system refused a file, that file and the
  system's code; no other error text is relayed. A sign-in waiting for the person shows its
  page and code on `config.running.device`.
- After an operation that changed configuration the host recycles its warm
  runtime and open sessions re-read the configuration (section 4), so new and
  open sessions both follow the change.

## 6. Error model

### 6.1 Slots by scope

Each error is written to the slot that matches what it interrupted.

| What failed | Slot | Clears |
|---|---|---|
| A tool call | `tool.result` with `ok: false` and reason | Never; history |
| A message not delivered | The send's response code (the client marks that message) | Sent or discarded |
| A message the runtime refused, or that lost its runtime | `failedTurn {clientMessageId, text, error {code, text}}`; messages waiting behind it wait for Continue | The next message (not a slash command), or Retry |
| A slash command the runtime refused | Its answer: `session.command_done` with `success: false` and the runtime's `error` | Next command |
| A reply (run) | The reply's record (`stopReason: error`, the provider's text, and `errorCode`: `auth`, `quota`, `rate-limit`, `model-unavailable`, `image`, `unavailable` or `other`, read from that text in one place, `provider_error.rs`, until the runtime gives codes, G6). While the runtime retries, the step's `retry` carries the same code | Never; history |
| A command in a session (stop, compact, export, model change) | The command's response code. Commands the host sends without a caller waiting keep the runtime's words for their control: Stop's abort as `activeTurn.stopError` (the run goes on), the model list as `modelListError` | Next command of that kind; a list that arrives |
| The session ended | `failure`, `lifecycle = failed`, entered only through `Session::fail` | Recovery succeeds |
| A settings operation | `AppView.config.lastResult[kind]` | Next operation of that kind |
| App startup | `AppView.startup` | Cause gone |
| Extension / MCP status | The feature's own state, deduplicated per session. Until the runtime gives it structure, an extension failure is a runtime notice (`session.notice` with `source: extension`) | Resolved |

A dropped connection between a client and the host is not a host error and is
not recorded; the client handles reconnecting.

### 6.2 Rules

1. **An error changes only what it interrupted.** It escalates only when the
   level above is really broken (for example the runtime exited and recovery
   failed), and escalation is decided in one place.
2. **Cascades are not reported twice.** Lower-level errors caused by an
   escalation are not reported again; the host writes `notice.cascade` with both
   codes to `host.log`, and the cascade is fixed at its source.
3. **Operations in different scopes never block or fail each other.** Work that
   must be serial is queued by the host, not refused.
4. **A session error means one thing: the session was ended by an error.** There
   is at most one at a time, never a list.

### 6.3 Codes

- **Precondition**: the command cannot work in the current state. `no-model`,
  `model-unavailable`, `session-stopped`, `session-busy`, image
  count and size limits. A client should not offer these paths; when one arrives
  without a race, the host logs `ui.illegal_path`.
- **Runtime**: a real failure. Tool failure, provider stopped / timed out / out
  of quota, runtime exit, network, invalid key, model removed from the catalog at
  the moment of sending.
- Every error carries a `code`, parameters for the client to localize, and the
  original text (never translated). The same is written to `host.log`.

### 6.4 Retry

Retry is decided per API and per error, not by a blanket flag. When a retry can
succeed, the response says so. Examples:

| API | Retry can succeed | Retry cannot succeed |
|---|---|---|
| Send message | Provider timeout, network | Precondition codes |
| Change model | Runtime temporarily busy | `model-unavailable` |
| Save key | Network | Invalid key |
| Recover session | Runtime failed to start (limited attempts) | Refused image in history (remove it first) |

## 7. Contract

### 7.1 SessionView (per session)

| Field | Content |
|---|---|
| `lifecycle` | `pending` / `starting` / `ready` / `recovering` / `stopped` / `failed` |
| `run` (sent as `activeTurn`) | `id`, `origin` (`user` / `runtime`), `phase` (`starting` / `running` / `cancelling`), `startedAt`, `step`, `clientMessageId?` |
| `queue[]` | Message, state (`queued` / `held` / `delivering` / `returned`), `error?` |
| `model` | `provider`, `id`, `name`, `state` (`resolving` / `ready` / `none`) |
| `models[]` | The runtime's `get_available_models`, unchanged |
| `thinkingLevel`, `thinkingLevels[]` | The runtime's current value and allowed values |
| `failedTurn` | The last message that got no reply, with the runtime's reason when it refused it |
| `lastRun` | How the last run ended: `outcome` (`completed` / `failed` / `stopped`) and `endedAt`; null before one has. A conversation reopened from its file takes it from its last message: a reply's own outcome, or `stopped` when the file ends after a tool call or a tool result (the turn was cut off); a file that ends waiting for a reply has none |
| `lastAction` | Result of the last in-session command |
| `failure` | Why the session ended: `code`, the runtime's original `text`, and the recovery (`restart`). `remove-images` and `clear-flow` wait for the runtime to report those states (runtime G6, jouzu#54) |
| `flow`, `textguard` | Their own state |

The session list entry carries what the host holds for a session even while it
is idle (`queued` count, `hasFailedTurn`), so a client opens such a session
through the host, never from its saved file, which has none of it.

Every list entry also carries what the session list shows about it (#212): a
live session's `status`, `activeTurn` and pending approval/question counts, and
for any session, live or saved, `unseenRun` (`outcome` `done` / `failed`,
`endedAt`): a run that ended while no client showed the session. A run someone
stopped leaves no mark (the list shows it at rest).
The host keeps that mark in its home (`session-runs.json`) so it outlives the
session's place in the table and a restart, and drops it when any client shows
the session (holding it live, or `POST /v1/sessions/seen` for one shown from its
file). It is one mark for all clients, not one per client.

The same run outcome is the session view's `lastRun` (#214): the status line
says a turn was stopped from `outcome: "stopped"`, whether or not its reply was
written. The two differ in lifetime and in what they keep: the mark exists until
a client shows the session and is never left for a stopped run, while `lastRun`
stays with the session and records every outcome, `stopped` included.

### 7.2 AppView (global)

| Field | Content |
|---|---|
| `revision` | Raised on every change; a client keeps the newest |
| `settings` | Current settings |
| `config` | `running`, `queued[]`, `lastResult[kind]` |
| `startup` | State and cause |
| `configGeneration` | Raised by every configuration change (section 4) |
| `models` | `generation`, `state` (`updating` / `ready`), `list`, `startModel` |
| `tools` | `settings` (`tools.json`), `report` (the image report), `state` (`checking` / `ready` / `unavailable`), `reason` |
| `installation` | `state` (`absent` / `installing` / `update-required` / `ready` / `failed`); `action`, `step` (`node` / `packages` / `verify` / `tools`) and `downloaded`/`total` bytes while installing; `version`, `nodeVersion`, `expectedVersion` when ready; on `ready`, `operation` while a tool is installed without replacing the runtime, and `error` when that failed; `error` (`code`, `params.message`) when failed; `tools` (Windows: the Git Bash and Windows Terminal reports) |

### 7.3 Events and commands

- SSE events: `session.updated` (full snapshot) and `app.updated` (the whole
  `AppView`, settings included, `GET /v1/app`). Snapshots carry a sequence
  number; a client catches up by sequence after reconnecting.
- Commands are HTTP. Each returns acceptance or a typed refusal synchronously;
  the resulting state is read from snapshots.
- `POST /v1/runtime/install` (also `update` and `repair`) starts the installation
  operation; asking while one runs changes nothing. `install` and `update` bring
  the installation to what this build pins; `repair` also installs the packages
  again. The host starts it on its own at start-up when the installation is
  `absent` or `update-required`. An operation that replaces runtime files stops
  every runtime first (state `installing`); one on a `ready` installation that
  only adds a missing tool keeps it `ready` and its sessions running
  (`operation`). Files a terminal Jouzu holds are not replaced while it runs.
  A session start while the installation is not `ready` is refused with
  `runtime-not-ready` and the current `installation`.

## 8. Host code to remove

- `adopt_listed_default`: the default model adopted only on `GET /v1/models`.
- `models.rs` (cache, filter, retry, default) and the control program's
  `available-models`.
- Steer decided from `active_turn`.
- The single-operation `409` in control and its retry loop in `models.rs`.
- Operation failures and runtime information mixed into `session.notice`.

## 9. Host steps

The overall order alternates host and UI steps; each state class is done in the
host, then the UI, then verified on the packaged build before the next.

| Step | Change | Acceptance |
|---|---|---|
| 2 | Runs driven by `agent_start` / `agent_settled`; steer decision; `held` / `returned` queue states | A send during a Flow run becomes a steer; after Stop, unused messages are back in the queue |
| 4 | Models relayed from each runtime | Every model offered is accepted by `set_model`; a new session shows a model and takes a message the moment it exists; the first message goes out on the client's pick when the runtime lists it; with no model, a send fails with `no-model`; after a settings change an open session's list follows it; after a model change the level shown is the runtime's |
| 6 | ConfigQueue | Saving a key while the catalog refreshes: both complete, no `409` |
| 8 | Error slots, escalation, codes, `host.log` | One of two parallel tool calls fails: only its `tool.result` changes; a session ends: exactly one `failure`, cascades in the log; with no model, a direct API send gets `no-model`; every error has code, parameters and original text |

## 10. Known gaps in the current build (1.1.3-rc.2)

- Fixed by step 8: failures are no longer one per-session list. What remains:
  refused images, a full Flow history and quota are recognized only from the
  runtime's text (G6); MCP and Flow notices are text (`notify`), not structure.
- The configuration channel allows one operation at a time and refuses the rest
  with `409 control-busy`.
- Send is accepted before a new session has a model.
- Steer vs. prompt is decided from host-started turns only, so a run started by
  the runtime (Flow) is not treated as running.
