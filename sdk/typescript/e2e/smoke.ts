import { Client, NotFoundError, Sandbox } from "../src/index.js";

const baseUrl = process.env.OROSBOX_URL ?? "http://127.0.0.1:18080";
const apiKey = process.env.OROSBOX_API_KEY;
const client = new Client(baseUrl, {
  ...(apiKey ? { apiKey } : {}),
  timeoutMs: 60_000,
});

function check(condition: boolean, message: string): void {
  if (!condition) {
    throw new Error(message);
  }
}

const decoder = new TextDecoder();

async function readUntil(
  pty: { read(timeoutMs?: number): Promise<{ data: Uint8Array }> },
  needle: string,
  attempts = 20,
): Promise<string> {
  let output = "";
  for (let i = 0; i < attempts; i += 1) {
    const chunk = await pty.read(1000);
    output += decoder.decode(chunk.data);
    if (output.includes(needle)) {
      break;
    }
  }
  return output;
}

const nodes = await client.listNodes();
check(nodes.some((node) => node.id === "node-1"), `node-1 not registered: ${JSON.stringify(nodes)}`);
console.log("nodes:", nodes.map((node) => node.id));

const first = await client.createSandbox({
  templateId: "alpine",
  idempotencyKey: "sdk-ts-1",
});
console.log("created:", first.id, first.status);
check(first.status === "running", `unexpected status: ${first.status}`);

const replay = await client.createSandbox({
  templateId: "alpine",
  idempotencyKey: "sdk-ts-1",
});
check(replay.id === first.id, `idempotent replay returned ${replay.id}, want ${first.id}`);
console.log("idempotent replay:", replay.id);

const exec = await client.exec(first.id, "echo hello-from-sdk");
console.log("exec:", exec.exitCode, JSON.stringify(exec.stdout));
check(exec.exitCode === 0, `exec failed: ${exec.stderr}`);
check(exec.stdout.includes("hello-from-sdk"), `unexpected exec output: ${exec.stdout}`);

const paused = await client.pause(first.id);
check(paused.status === "paused", `pause status: ${paused.status}`);
console.log("pause:", paused.status);

const resumed = await client.resume(first.id);
check(resumed.status === "running", `resume status: ${resumed.status}`);
console.log("resume:", resumed.status);

await client.writeFile(first.id, "/tmp/hello.txt", "hello files\n");
const content = decoder.decode(await client.readFile(first.id, "/tmp/hello.txt"));
check(content === "hello files\n", `file content: ${JSON.stringify(content)}`);
console.log("files: write/read ok");

const entries = await client.listFiles(first.id, "/tmp");
check(
  entries.some((entry) => entry.path.endsWith("hello.txt")),
  `hello.txt missing from listing: ${JSON.stringify(entries)}`,
);
console.log("files: list ok");

await client.deleteFile(first.id, "/tmp/hello.txt");
console.log("files: delete ok");

const ptySandbox = await Sandbox.fromId(client, first.id);
const pty = await ptySandbox.pty(["/bin/sh"]);
try {
  const prompt = await readUntil(pty, "/ #");
  check(prompt.includes("/ #"), `no shell prompt: ${JSON.stringify(prompt)}`);
  console.log("pty: prompt ok");

  await pty.sendline("echo hello-pty");
  const output = await readUntil(pty, "\rhello-pty");
  check(output.includes("hello-pty"), `no pty output: ${JSON.stringify(output)}`);
  console.log("pty: command output ok");

  await pty.resize(40, 120);
  await pty.sendline("stty size");
  const size = await readUntil(pty, "\r40 120");
  check(size.includes("40 120"), `stty size: ${JSON.stringify(size)}`);
  console.log("pty: resize ok");
} finally {
  await pty.close();
}

let contextId = "";
{
  await using sandbox = await Sandbox.create(client, {
    templateId: "alpine",
    idempotencyKey: "sdk-ts-2",
  });
  contextId = sandbox.id;
  console.log("context sandbox:", contextId, sandbox.info.status);
  const result = await sandbox.exec("echo ctx");
  check(result.exitCode === 0, `context exec failed: ${result.stderr}`);
}

let deleted = false;
try {
  await client.getSandbox(contextId);
} catch (error) {
  if (error instanceof NotFoundError) {
    deleted = true;
  } else {
    throw error;
  }
}
check(deleted, `context sandbox ${contextId} was not auto-deleted`);
console.log("context sandbox auto-deleted:", contextId);

await client.deleteSandbox(first.id);
console.log("deleted:", first.id);
console.log("sdk-typescript e2e OK");
