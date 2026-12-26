# What a run hands in

Every `greppy -p` run ends with a commit under `refs/greppy/agent/<id>`, also
when it only answered a question, ran out of time, or was started in a folder
without a repository (greppy then keeps a repository of its own). The commit
message is the agent's final answer. Your checkout stays as it was.

```bash
greppy delivery list
greppy delivery show ID [--diff]
greppy delivery accept ID [--to DIR]   # take the changes over, without a commit
greppy delivery reject ID
greppy -p "WHAT TO CHANGE" --on ID     # rework: a new run that starts there
```

`ID` is the run's id or the beginning of it.

## Say what you expect

```bash
greppy -p "Find revenue and staff of the company" --deliver contract.json
```

```json
{
  "version": 1,
  "files": [
    {"path": "result.json", "schema": "result.schema.json"},
    {"path": "sources/", "required": false}
  ],
  "check": "python3 check.py",
  "check_timeout_secs": 600,
  "attempts": 3
}
```

Every field is optional. `--deliver` takes the JSON itself or a file.

- `files`: the files to deliver, as a path or an object. A path that ends in `/`
  covers everything below it. With `files` given, any other changed file fails
  the check, and at least one file has to change.
- `schema`: a JSON Schema, inline or as a file name. Greppy reads it before the
  run starts, relative to the folder of the call and then to the repository.
  Supported are the usual keywords for types, objects, arrays, strings, numbers
  and combinations, and local `$ref`; an unknown keyword is an error instead of
  being ignored.
- `check`: a command line that has to succeed. It runs in the agent's sandbox.
- `attempts`: how often the agent may hand in. After a failed check it receives
  the failures and continues.
- `ends_when_complete`: `true` ends the run with the command that makes the last
  required file match its schema. The agent then writes no closing answer, so
  `description` holds what it said with that command. Use it when the files are
  the whole result; a file that is written in several steps must not match its
  schema before the last one.

Greppy does the checking, not the model. Without `--deliver` nothing is checked.
The agent does not see the contract, so say in the task which files you want.
Once it writes one of them, Greppy adds to the answer whether the file matches
its schema, and with the last one that all are there; the other checks it sees
only when they fail.

## Read the result

With `--json`, the last event has the type `result` and carries `delivery`:

| Field | Meaning |
|---|---|
| `id`, `ref`, `commit`, `base` | the run and its commit; `base` is where it started |
| `status` | `done`, `partial` (something was changed, but it is not finished) or `blocked` (nothing was changed) |
| `reason` | why it is not `done`: the first failed check, the deadline, a model error |
| `reported` | the status the agent stated itself; it can lower the status only when a contract is given |
| `repository`, `managed` | where the commit is; `managed` when greppy made that repository |
| `description` | the final answer |
| `files` | `path`, `change` (`added`, `modified`, `deleted`), `bytes`, `sha256`, `required` |
| `checks` | `kind` (`exists`, `scope`, `schema`, `command`), `subject`, `ok`, `exit_code`, `output` |
| `attempts` | how often the agent handed in |
| `bundle` | `bytes` and `sha256` of what `greppy delivery export` writes |

`commit` is null only when the run ended before it had a working folder. With a
contract, `partial` and `blocked` exit with 5. A deadline, a model error or a
missing gateway keeps its own exit code and still ends with this event.

## Fetch it from another machine

```bash
ssh HOST greppy delivery export ID > run.bundle
git fetch run.bundle 'refs/greppy/agent/*:refs/greppy/agent/*'
```

The bundle needs the start commit (`base`) in the receiving repository. When
`managed` is true it is complete, and an empty repository will do. Bundles are kept
for 30 days and are written anew when they are needed after that.
