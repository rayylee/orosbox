# Orosbox TypeScript SDK

Zero-dependency TypeScript client for the [Orosbox](../../README.md) control
plane. Runs on Node.js 18+ and uses the platform `fetch`; the package has no
runtime dependencies.

## Install

From the monorepo:

```bash
npm install ./sdk/typescript
```

or link it locally for development:

```bash
cd sdk/typescript
npm install
npm run build
npm link
```

## Quickstart

```ts
import { Client, Sandbox } from "orosbox";

const client = new Client("http://127.0.0.1:8080", {
  apiKey: process.env.OROSBOX_API_KEY,
  teamId: "team-a",
});

await using sandbox = await Sandbox.create(client, {
  templateId: "alpine",
  cpuMillicores: 1000,
  memoryMb: 512,
});

const result = await sandbox.exec("echo hello");
console.log(result.stdout); // "hello\n"
```

`await using` deletes the sandbox when the scope exits (Node 22+, TypeScript
5.2+). `Sandbox` and `Pty` also expose `[Symbol.asyncDispose]` for manual use.

## Client

```ts
const info = await client.createSandbox({
  templateId: "alpine",
  env: { FOO: "bar" },
  command: ["sleep", "3600"],
  networkPolicy: { allow: [{ host: "example.com", port: 443 }] },
  secretNames: ["API_KEY"],
  idempotencyKey: "create-1",
});

await client.getSandbox(info.id);
await client.deleteSandbox(info.id);
await client.exec(info.id, "echo hi");
await client.pause(info.id);
await client.resume(info.id);
await client.listNodes();
```

## Files

```ts
await sandbox.writeFile("/tmp/a.txt", "hello", 0o600);
const content = await sandbox.readFile("/tmp/a.txt"); // Uint8Array
const entries = await sandbox.listFiles("/tmp", true);
await sandbox.deleteFile("/tmp/a.txt");
```

`readFile` returns a `Uint8Array` and `writeFile` accepts a `Uint8Array` or
string, so binary content round-trips unchanged.

## PTY

```ts
const pty = await sandbox.pty(["/bin/sh"]);
try {
  const chunk = await pty.read(5000);
  console.log(new TextDecoder().decode(chunk.data));

  await pty.sendline("echo hello-pty");
  const output = await pty.read(5000);
  console.log(new TextDecoder().decode(output.data));

  await pty.resize(40, 120);
} finally {
  await pty.close();
}
```

`Pty.read()` long-polls one output chunk and returns
`{ data: Uint8Array, closed: boolean, exitCode: number }`. `Pty.wait()` reads
until the process exits and returns the accumulated output with the real exit
code. The node agent answers terminal cursor-position queries automatically, so
line editors like BusyBox `ash` work without extra client logic.

## Errors

All SDK errors extend `SandboxError`:

| Class | Meaning |
|---|---|
| `TransportError` | The request never reached the control plane |
| `APIError` | 4xx/5xx response; has `status` and `body` |
| `AuthError` | 401/403 |
| `NotFoundError` | 404 |
| `QuotaExceededError` | 429 (team quota or concurrency limit) |
| `ProtocolError` | Response did not match the documented shape |

```ts
import { AuthError, NotFoundError } from "orosbox";

try {
  await client.getSandbox("missing");
} catch (error) {
  if (error instanceof NotFoundError) {
    // handle
  }
}
```

## Development

```bash
cd sdk/typescript
npm install
npm test       # compile + node:test unit tests
npm run build  # emit dist/
```

Run the SDK against a real control plane and gVisor node:

```bash
make e2e-sdk-typescript
```
