# Orosbox Python SDK

Zero-dependency Python SDK for the Orosbox control plane. It uses only the
standard library (`urllib`), works on Python 3.9+, and is synchronous.

## Install

```bash
pip install -e sdk/python
```

Or copy `sdk/python/src/orosbox` into your project.

## Quickstart

```python
from orosbox import Client, NetworkPolicy, NetworkRule, Sandbox

client = Client("http://127.0.0.1:8080", api_key="orosbox_...")

with Sandbox.create(
    client,
    template_id="alpine",
    cpu_millicores=1000,
    memory_mb=512,
    network_policy=NetworkPolicy(allow=(NetworkRule(host="example.com", port=443),)),
) as sbx:
    print(sbx.id, sbx.info.status)
    result = sbx.exec("echo hello")
    print(result.stdout)
    print(sbx.pause().status)
    print(sbx.resume().status)
```

## API

| Method | Description |
|---|---|
| `Client.create_sandbox(...)` | Create a sandbox; returns `SandboxInfo` |
| `Client.create_sandbox(..., secret_names=[...])` | Inject team secrets as env vars |
| `Client.get_sandbox(id)` | Fetch a sandbox |
| `Client.delete_sandbox(id)` | Delete a sandbox |
| `Client.exec(id, command, timeout_ms=20000)` | Run a command |
| `Client.read_file(id, path)` / `write_file(...)` | File read/write |
| `Client.list_files(id, path, recursive=False)` | List files |
| `Client.delete_file(id, path, recursive=False)` | Delete a file |
| `Client.pause(id)` / `Client.resume(id)` | Pause/resume |
| `Client.list_nodes()` | List nodes |
| `Sandbox.create(client, ...)` | Object-oriented create |
| `Sandbox.from_id(client, id)` | Attach to an existing sandbox |
| `Sandbox.exec(...)` / `.pause()` / `.resume()` / `.delete()` | Handle methods |
| `Sandbox.refresh()` | Re-fetch sandbox info |

`exec` accepts either a string (run through `/bin/sh -c`) or a list of argv.
`create_sandbox` accepts `secret_names`; the control plane decrypts the team's
secrets and injects them as environment variables.
`read_file` / `write_file` / `list_files` / `delete_file` use the Files API;
content is bytes on the Python side and base64 in JSON.

## Errors

- `AuthError` — 401/403
- `NotFoundError` — 404
- `QuotaExceededError` — 429
- `APIError` — other 4xx/5xx
- `TransportError` — network/timeout

## Tests

```bash
cd sdk/python
python3 -m unittest discover -s tests -v
```

The e2e test against a real control plane is:

```bash
make e2e-sdk-python
```


## PTY

Start an interactive PTY session inside a sandbox:

```python
with sbx.pty(["/bin/sh"]) as pty:
    pty.sendline("echo hello")
    chunk = pty.read(timeout_ms=5000)
    print(chunk.data.decode())          # b'hello\r\n'
    pty.resize(40, 120)

    result = pty.wait()                  # read until the process exits
    print(result.exit_code)
```

`Pty.read()` long-polls one output chunk and returns a `PtyResult(data, closed,
exit_code)`. The node agent answers terminal cursor queries automatically, so
line editors like BusyBox `ash` work without extra client logic. `Pty.close()`
kills the process; the context manager calls it for you.
