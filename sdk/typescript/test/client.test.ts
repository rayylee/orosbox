import assert from "node:assert/strict";
import {
  createServer,
  type IncomingMessage,
  type Server,
  type ServerResponse,
} from "node:http";
import type { AddressInfo } from "node:net";
import { after, before, test } from "node:test";
import {
  APIError,
  AuthError,
  Client,
  NotFoundError,
  PtyResult,
  QuotaExceededError,
  Sandbox,
} from "../src/index.js";

interface RecordedRequest {
  method: string;
  path: string;
  headers: Record<string, string>;
  body: unknown;
}

const requests: RecordedRequest[] = [];

async function readBody(req: IncomingMessage): Promise<unknown> {
  const chunks: Buffer[] = [];
  for await (const chunk of req) {
    chunks.push(chunk as Buffer);
  }
  const raw = Buffer.concat(chunks).toString("utf8");
  if (!raw) {
    return undefined;
  }
  try {
    return JSON.parse(raw);
  } catch {
    return raw;
  }
}

function send(res: ServerResponse, status: number, body?: unknown): void {
  const payload = body === undefined ? "" : JSON.stringify(body);
  res.writeHead(status, {
    "Content-Type": "application/json",
    "Content-Length": Buffer.byteLength(payload),
  });
  res.end(payload);
}

const sandboxRecord = {
  id: "s1",
  team_id: "default",
  template_id: "alpine",
  node_id: "n1",
  sandbox_ip: "10.0.0.2",
  proxy_url: "http://p",
  cpu_millicores: 1000,
  memory_mb: 512,
  status: "running",
  created_at: "2026-01-01T00:00:00Z",
};

const exitedRecord = {
  ...sandboxRecord,
  id: "s2",
  status: "exited",
  exit_code: 7,
  expires_at: "2026-01-01T00:10:00Z",
  created_at: "2026-01-01T00:00:02Z",
};

function createFakeServer(): Server {
  return createServer(async (req, res) => {
    const body = await readBody(req);
    requests.push({
      method: req.method ?? "",
      path: req.url ?? "",
      headers: Object.fromEntries(
        Object.entries(req.headers).map(([key, value]) => [
          key,
          Array.isArray(value) ? value.join(",") : String(value ?? ""),
        ]),
      ),
      body,
    });

    const path = req.url ?? "";
    if (req.method === "POST") {
      if (path === "/v1/sandboxes") {
        send(res, 201, { sandbox_id: "s1", node_id: "n1", proxy_url: "http://p" });
      } else if (path === "/v1/sandboxes/s1/exec") {
        send(res, 200, { exit_code: 0, stdout: "hi\n", stderr: "" });
      } else if (path === "/v1/sandboxes/s1/files/read") {
        send(res, 200, { content: Buffer.from("hello").toString("base64") });
      } else if (path === "/v1/sandboxes/s1/files/write") {
        send(res, 200, { ok: true });
      } else if (path === "/v1/sandboxes/s1/files/list") {
        send(res, 200, {
          entries: [{ path: "/tmp/a.txt", is_dir: false, size: 5 }],
        });
      } else if (path === "/v1/sandboxes/s1/files/delete") {
        send(res, 204);
      } else if (path === "/v1/sandboxes/s1/pty") {
        send(res, 200, { pty_id: "pty-1", sandbox_id: "s1" });
      } else if (path === "/v1/sandboxes/s1/pty/pty-1/read") {
        send(res, 200, {
          data: Buffer.from("hello\r\n").toString("base64"),
          closed: false,
          exit_code: 0,
        });
      } else if (
        path === "/v1/sandboxes/s1/pty/pty-1/write" ||
        path === "/v1/sandboxes/s1/pty/pty-1/resize"
      ) {
        send(res, 200, { ok: true });
      } else if (path === "/v1/sandboxes/s1/pause") {
        send(res, 200, { id: "s1", status: "paused" });
      } else if (path === "/v1/sandboxes/s1/resume") {
        send(res, 200, { id: "s1", status: "running" });
      } else if (path === "/v1/error/auth") {
        send(res, 401, { error: "invalid API key" });
      } else if (path === "/v1/error/notfound") {
        send(res, 404, { error: "sandbox not found" });
      } else if (path === "/v1/error/quota") {
        send(res, 429, { error: "team concurrency limit reached" });
      } else if (path === "/v1/error/server") {
        send(res, 500, { error: "boom" });
      } else {
        send(res, 404, { error: "not found" });
      }
      return;
    }

    if (req.method === "GET") {
      if (path === "/v1/sandboxes/s1") {
        send(res, 200, sandboxRecord);
      } else if (path === "/v1/sandboxes") {
        send(res, 200, [exitedRecord, sandboxRecord]);
      } else if (path === "/v1/nodes") {
        send(res, 200, [
          {
            id: "n1",
            address: "127.0.0.1:1",
            status: "healthy",
            sandbox_ids: ["s1"],
            templates: ["alpine"],
          },
        ]);
      } else if (path === "/v1/error/auth") {
        send(res, 401, { error: "invalid API key" });
      } else if (path === "/v1/error/notfound") {
        send(res, 404, { error: "sandbox not found" });
      } else if (path === "/v1/error/server") {
        send(res, 500, { error: "boom" });
      } else if (path === "/v1/sandboxes/error-auth") {
        send(res, 401, { error: "invalid API key" });
      } else if (path === "/v1/sandboxes/error-notfound") {
        send(res, 404, { error: "sandbox not found" });
      } else if (path === "/v1/sandboxes/error-server") {
        send(res, 500, { error: "boom" });
      } else if (path === "/v1/sandboxes/error-quota") {
        send(res, 429, { error: "team concurrency limit reached" });
      } else {
        send(res, 404, { error: "not found" });
      }
      return;
    }

    if (req.method === "DELETE") {
      if (path === "/v1/sandboxes/s1" || path === "/v1/sandboxes/s1/pty/pty-1") {
        send(res, 204);
      } else {
        send(res, 404, { error: "not found" });
      }
      return;
    }

    send(res, 405, { error: "method not allowed" });
  });
}

let server: Server;
let client: Client;

before(async () => {
  server = createFakeServer();
  await new Promise<void>((resolve) => {
    server.listen(0, "127.0.0.1", () => resolve());
  });
  const address = server.address() as AddressInfo;
  client = new Client(`http://127.0.0.1:${address.port}`, {
    apiKey: "orosbox_test",
    teamId: "team-a",
  });
});

after(async () => {
  await new Promise<void>((resolve, reject) => {
    server.close((error) => (error ? reject(error) : resolve()));
  });
});

test("createSandbox sends auth headers and maps the record", async () => {
  requests.length = 0;
  const info = await client.createSandbox({
    templateId: "alpine",
    env: { A: "B" },
    command: ["echo", "hi"],
    networkPolicy: { allow: [{ host: "example.com", port: 443 }] },
    secretNames: ["API_KEY"],
    idempotencyKey: "idem-1",
  });

  assert.equal(info.id, "s1");
  assert.equal(info.templateId, "alpine");
  assert.equal(info.status, "running");
  assert.ok(info.createdAt instanceof Date);
  assert.equal(info.exitCode, undefined);
  assert.equal(info.expiresAt, undefined);

  const create = requests[0];
  if (!create) {
    throw new Error("missing create request");
  }
  assert.equal(create.method, "POST");
  assert.equal(create.path, "/v1/sandboxes");
  assert.equal(create.headers["x-api-key"], "orosbox_test");
  assert.equal(create.headers["x-team-id"], "team-a");
  assert.equal(create.headers["idempotency-key"], "idem-1");
  assert.equal(create.headers["content-type"], "application/json");
  const body = create.body as Record<string, unknown>;
  assert.equal(body.template_id, "alpine");
  assert.deepEqual(body.env, { A: "B" });
  assert.deepEqual(body.secret_names, ["API_KEY"]);
  assert.deepEqual(body.network_policy, {
    allow: [{ host: "example.com", port: 443 }],
    allow_all: false,
  });
});

test("createSandbox forwards ttl_seconds", async () => {
  requests.length = 0;
  await client.createSandbox({ templateId: "alpine", ttlSeconds: 30 });
  const create = requests[0];
  if (!create) {
    throw new Error("missing create request");
  }
  assert.equal((create.body as Record<string, unknown>).ttl_seconds, 30);
});

test("listSandboxes maps records and exit fields", async () => {
  const sandboxes = await client.listSandboxes();
  assert.equal(sandboxes.length, 2);
  assert.equal(sandboxes[0]?.id, "s2");
  assert.equal(sandboxes[0]?.status, "exited");
  assert.equal(sandboxes[0]?.exitCode, 7);
  assert.ok(sandboxes[0]?.expiresAt instanceof Date);
  assert.equal(sandboxes[1]?.id, "s1");

  const handles = await Sandbox.list(client);
  assert.equal(handles[0]?.id, "s2");
});

test("exec wraps a string in /bin/sh -c", async () => {
  requests.length = 0;
  const result = await client.exec("s1", "echo hi");
  assert.equal(result.exitCode, 0);
  assert.equal(result.stdout, "hi\n");
  const body = requests[0]?.body as Record<string, unknown>;
  assert.deepEqual(body.command, ["/bin/sh", "-c", "echo hi"]);
});

test("exec passes an argv array through", async () => {
  requests.length = 0;
  await client.exec("s1", ["echo", "hi"]);
  const body = requests[0]?.body as Record<string, unknown>;
  assert.deepEqual(body.command, ["echo", "hi"]);
});

test("files round trip is binary safe", async () => {
  requests.length = 0;
  const content = await client.readFile("s1", "/tmp/a.txt");
  assert.deepEqual(content, new TextEncoder().encode("hello"));

  await client.writeFile("s1", "/tmp/a.txt", "hello", 0o600);
  const write = requests[requests.length - 1];
  if (!write) {
    throw new Error("missing write request");
  }
  const body = write.body as Record<string, unknown>;
  assert.equal(body.path, "/tmp/a.txt");
  assert.equal(Buffer.from(String(body.content), "base64").toString("utf8"), "hello");
  assert.equal(body.mode, 0o600);

  const entries = await client.listFiles("s1", "/tmp");
  assert.equal(entries.length, 1);
  assert.equal(entries[0]?.path, "/tmp/a.txt");
  assert.equal(entries[0]?.isDir, false);
  assert.equal(entries[0]?.size, 5);

  await client.deleteFile("s1", "/tmp/a.txt");
  assert.equal(requests[requests.length - 1]?.path, "/v1/sandboxes/s1/files/delete");
});

test("pty create/read/write/resize/close", async () => {
  requests.length = 0;
  const sandbox = await Sandbox.fromId(client, "s1");
  await using pty = await sandbox.pty(["/bin/sh"], { rows: 30, cols: 100 });
  assert.equal(pty.id, "pty-1");

  const chunk = await pty.read(1000);
  assert.deepEqual(chunk.data, new TextEncoder().encode("hello\r\n"));
  assert.equal(chunk.closed, false);

  await pty.write("echo hi\n");
  await pty.sendline("ls");
  await pty.resize(40, 120);

  const create = requests.find((request) => request.path === "/v1/sandboxes/s1/pty");
  if (!create) {
    throw new Error("missing pty create request");
  }
  assert.deepEqual(create.body, { command: ["/bin/sh"], rows: 30, cols: 100 });

  const writes = requests.filter(
    (request) => request.path === "/v1/sandboxes/s1/pty/pty-1/write",
  );
  assert.equal(writes.length, 2);
  assert.equal(
    Buffer.from(String((writes[0]?.body as Record<string, unknown>).data), "base64").toString(),
    "echo hi\n",
  );
  assert.equal(
    Buffer.from(String((writes[1]?.body as Record<string, unknown>).data), "base64").toString(),
    "ls\n",
  );

  const resize = requests.find(
    (request) => request.path === "/v1/sandboxes/s1/pty/pty-1/resize",
  );
  assert.deepEqual(resize?.body, { rows: 40, cols: 120 });

  // await using runs close() on scope exit.
  await pty[Symbol.asyncDispose]();
  const close = requests.find(
    (request) =>
      request.method === "DELETE" && request.path === "/v1/sandboxes/s1/pty/pty-1",
  );
  assert.ok(close);
});

test("pty wait concatenates chunks until closed", async () => {
  const sandbox = await Sandbox.fromId(client, "s1");
  const pty = await sandbox.pty(["/bin/sh"]);
  const results = [
    new PtyResultMock(new TextEncoder().encode("a"), false, 0),
    new PtyResultMock(new TextEncoder().encode("b"), true, 3),
  ];
  const original = client.ptyRead.bind(client);
  let index = 0;
  client.ptyRead = async () => {
    const value = results[index];
    index += 1;
    if (!value) {
      throw new Error("unexpected extra read");
    }
    return value;
  };
  try {
    const result = await pty.wait(100);
    assert.deepEqual(result.data, new TextEncoder().encode("ab"));
    assert.equal(result.closed, true);
    assert.equal(result.exitCode, 3);
  } finally {
    client.ptyRead = original;
    await pty.close();
  }
});

class PtyResultMock implements PtyResult {
  constructor(
    readonly data: Uint8Array,
    readonly closed: boolean,
    readonly exitCode: number,
  ) {}
}

test("pause and resume update the cached info", async () => {
  const sandbox = await Sandbox.fromId(client, "s1");
  assert.equal((await sandbox.pause()).status, "paused");
  assert.equal(sandbox.info.status, "paused");
  assert.equal((await sandbox.resume()).status, "running");
  assert.equal(sandbox.info.status, "running");
});

test("listNodes maps registry fields", async () => {
  const nodes = await client.listNodes();
  assert.equal(nodes.length, 1);
  assert.equal(nodes[0]?.id, "n1");
  assert.deepEqual(nodes[0]?.sandboxIds, ["s1"]);
});

test("error status mapping", async () => {
  await assert.rejects(() => client.getSandbox("error-auth"), AuthError);
  await assert.rejects(() => client.getSandbox("error-notfound"), NotFoundError);
  await assert.rejects(() => client.getSandbox("error-server"), APIError);
  await assert.rejects(() => client.getSandbox("error-quota"), QuotaExceededError);
});

test("asyncDispose deletes the sandbox once", async () => {
  requests.length = 0;
  await using sandbox = await Sandbox.fromId(client, "s1");
  assert.equal(sandbox.id, "s1");
  await sandbox[Symbol.asyncDispose]();
  const deletes = requests.filter(
    (request) => request.method === "DELETE" && request.path === "/v1/sandboxes/s1",
  );
  assert.equal(deletes.length, 1);
});
