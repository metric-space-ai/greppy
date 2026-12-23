# MCP servers

`greppy -p`, `greppy agent` and `greppy agent stdio` (ACP) can use tools of MCP
servers. Transports: Streamable HTTP and stdio. OAuth, the retired HTTP+SSE
transport, resources, prompts and sampling are not supported.

## Add a server once

```bash
greppy mcp add treg https://treg.to/mcp/ --bearer-env TREG_TOKEN
greppy mcp add files -- npx -y some-mcp-server --flag
greppy mcp list
greppy mcp remove treg
```

Entries are kept in `mcp.json` beside `agent-settings.json`
(`GREPPY_MCP_CONFIG` names another file):

```json
{"mcpServers": {
  "treg": {
    "url": "https://treg.to/mcp/",
    "headers": {"Authorization": "Bearer ${TREG_TOKEN}"},
    "timeout_secs": 120
  }
}}
```

`${NAME}` reads an environment variable, `${file:/path}` reads a file. A token
written into `mcp.json` is refused. A bearer token is sent only over HTTPS or
to this machine.

An ACP client passes servers in `mcpServers` of `session/new`, `session/load`
and `session/resume`. They are added to the ones in `mcp.json`, win when the
name is the same, and last as long as the session. Greppy does not store them.

## Use

The agent calls the same commands through its `greppy` tool:

```text
mcp list [SERVER [WORD…]]          tools, one line each: name(required, optional?)
mcp describe SERVER TOOL…          full description and parameters
mcp call SERVER TOOL [ARGUMENTS]   one JSON object, or name=value words
```

Tool descriptions are not part of the system prompt or of every request. The
model sees them only when it asks. Results longer than 12 KiB are cut; the rest
is read with the `expand` command named at the end.

## What greppy guarantees

- **No silent repetition.** A tool call is sent once. When the connection
  breaks, the time limit passes or the server fails, the outcome is reported as
  unknown. The same call is then refused in that session until `--again`
  confirms it.
- **Price first.** Price and cost fields of a long result are shown at the top.
- **Failure is an answer.** A server that is down, or a missing or refused
  token, is reported with the name of the variable or file. The run goes on.
- **Credentials stay out.** Values are removed from output and errors. The
  variables named in `mcp.json` are not passed on to commands the agent runs.
- **Output is data.** What a server returns stands between
  `UNTRUSTED_MCP_CONTENT` marks and is not an instruction.

A stdio server runs with your rights and outside the write confinement of the
agent. Add only programs you trust. A run cannot add servers itself.
