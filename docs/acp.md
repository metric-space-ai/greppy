# ACP host integration

`greppy agent stdio` exposes the coding agent to an ACP host such as Workjet.
It uses newline-delimited JSON-RPC on stdin/stdout. Human diagnostics go to
stderr. The host launches a dedicated process and supplies the project or
worktree folder in `session/new` or `session/load`.

```sh
greppy agent stdio --endpoint http://127.0.0.1:8317 --model MODEL_ID
```

`--max-turns N` bounds one prompt to N assistant turns; without it a prompt has no turn cap (default 0) and is bounded by the run deadline. The endpoint is an
Anthropic Messages-compatible gateway. Authentication reuses `GREPPY_API_KEY`
from the agent process; ACP clients do not transmit or persist a secret. Model
selection can be supplied with `--model`, `session/set_model`, or the `model`
option in `session/set_config_option`.

The host controls the working folder. ACP tools execute in that folder after
client permission; the host should supply its intended isolated worktree when
isolation is needed. The ACP entry point does not create or automatically apply
a one-shot proposal from `refs/greppy/agent/`.

## Supported operations

| Operation | Behavior |
| --- | --- |
| `initialize` | Negotiates protocol1 and reports capabilities/version. |
| `authenticate` | Accepts the advertised `greppy.env` method. |
| `session/new` | Creates a persisted session for an existing folder. |
| `session/load`, `session/resume` | Loads saved history and recorded model; emits replay updates. |
| `session/list` | Lists persisted sessions for the supplied folder/project. |
| `session/prompt` | Accepts text content blocks and streams agent/tool updates. |
| `session/set_model`, `session/set_config_option` | Stores the selected model for subsequent turns. |
| `session/cancel` | Cancels model reads and permission waits; an executing tool finishes at its safe boundary. |
| `session/close` | Closes an idle session. |

The agent sends `session/update` text, thought, and tool events. Before a tool
executes it sends `session/request_permission`; only a selected advertised
allow option permits execution. Rejection, cancellation, missing responses on
connection loss, and unrecognized options deny execution. Permission memory
and cancellation are scoped to the session. Closing stdin cancels outstanding
prompts and permission waits before process shutdown.

Session history and model metadata use Greppy's existing session store. Each
session captures its data root and logical project when created or loaded;
concurrent prompts do not change process-wide project environment variables.
Completed turns stage messages, cumulative usage, stop reason, and initial title
in a private file, then replace the session log atomically. Failed staging keeps
both saved and live history unchanged. A stable per-session writer lease spans
validation and replacement across processes; competing writers fail explicitly,
and append/model writes use the same lease. A restarted host can load the same
session id. Replayed updates carry `_meta.isReplay` so the host can distinguish restored
history from a new turn.

## Verified route output metadata

A host may pass a verified per-response limit for the initial route with
`greppy agent stdio --model MODEL_ID --max-output-tokens N`. The finite positive
value is not a context-window size or a turn/deadline budget. Greppy does not
infer global vendor limits from a harness profile. Without caller metadata,
an unknown route starts with 32,000 tokens; if the provider refuses that and names
its limit, Greppy uses the named limit and remembers it for this route.

For fresh metadata after model selection or resume, `initialize` advertises:

```json
{"greppyOutputLimit":{"version":1,"method":"_greppy/set_output_limit"}}
```

This object lives inside `agentCapabilities._meta`. Hosts must check support
before calling the custom request `_greppy/set_output_limit` with these fields:

| Field | Required value |
| --- | --- |
| `sessionId` | An existing idle, open session. |
| `modelId` | The exact current model ID, including any reasoning suffix. |
| `endpoint` | The exact gateway endpoint configured for this process. |
| `maxOutputTokens` | A caller-verified JSON unsigned integer from `1` through `18446744073709551614`, inclusive. Strings, booleans, fractional numbers, zero and the unlimited sentinel are rejected. |

The extension result echoes those four accepted values. Invalid/missing limit
or route metadata returns JSON-RPC `-32602`; an unknown session returns `-32002`.
A closed or busy session returns `-32600`. Requests require initialization like
other session methods. A stale or missing route identity is rejected. Limits are held only in live memory, discarded
on model change or session load/resume, and never restored from saved history.
A new process/endpoint requires newly verified route metadata. The limit flows
through the existing `AgentConfig::with_max_tokens` path to numeric wire
`max_tokens`, including continuation after a truncated response.

The extension does not add an option or custom root fields to standard
`session/set_config_option`. Standard `configOptions` selectors and their
full-state responses remain unchanged. This separation follows ACP v1's
[configuration option](https://agentclientprotocol.com/protocol/v1/session-config-options)
and [extension](https://agentclientprotocol.com/protocol/v1/extensibility) contracts.

## Imported Workjet history

`initialize` advertises `agentCapabilities._meta.workjetImportHistory = {"version":1}`.
A host with an imported transcript synchronizes it before `session/prompt`:

```json
{"jsonrpc":"2.0","id":"import","method":"_workjet/import_history","params":{"sessionId":"SESSION","messages":[{"id":"STABLE_ID","role":"user","text":"Archived question"},{"id":"STABLE_REPLY_ID","role":"assistant","text":"Archived answer"}]}}
```

The result contains `acceptedMessageIds` in the exact submitted order. The
snapshot includes only the original archive and later messages appended to that
archive. Workjet's own continuation and the current prompt are excluded: Greppy
already owns its native history, including tool calls and results.

The first snapshot is appended as model history. Repeating it is a no-op; a
longer snapshot appends only its new messages after existing native history.
Previously accepted IDs, roles, and text are immutable. Duplicate IDs, changed
or shortened prefixes, unsupported roles, busy/closed sessions, and persistence
failures return explicit errors. The host must receive the complete ordered
acknowledgement before prompting.

Messages and acknowledgement metadata replace the log atomically under the
same per-session writer lease as native turns. Both staged contents and the
containing directory are synchronized on Unix before IDs are acknowledged.
Windows uses same-directory `MoveFileExW` with `MOVEFILE_WRITE_THROUGH` and
`MOVEFILE_REPLACE_EXISTING`, and flushes the visible log when validating retries.
Failure
before replacement leaves saved and live history unchanged. A directory-sync
failure after replacement leaves a visible but unconfirmed log: the session
closes without acknowledging IDs or changing live history, and must be loaded
again before continuing. Retrying the loaded snapshot synchronizes its directory
entry without duplicating messages. Acknowledgements store IDs, roles,
and SHA-256 text hashes; ordinary message persistence retains its existing
redaction policy. Loading or resuming a session restores accepted IDs so a host
restart cannot duplicate the archive. Import synchronization does not add
native turns or token usage.

## Wire shape and limits

Requests and responses use JSON-RPC2.0. Notifications accept the standard
missing id and Workjet/Effect's empty-string id. Outbound notifications include
an empty id and headers array for that client. Typed failures include the
Effect `Cause`/`Fail` representation as well as the JSON-RPC error code/message.

MCP servers in `mcpServers` are used over Streamable HTTP and stdio; see
[mcp.md](mcp.md). An entry greppy cannot use does not end the session, the
agent is told why. Images, audio, embedded resource context, forking, and
pagination cursors are unsupported and fail explicitly. A session
cannot receive overlapping prompts. Stream size/event caps remain those of the
existing Messages client.

This draft integration still requires compilation, loopback regression
execution, and a real Workjet ACP-client test before release. The Workjet
provider adapter must launch this entry point and configure the gateway/model;
adding only a menu label does not establish a working harness.
