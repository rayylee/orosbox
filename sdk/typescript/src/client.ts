import {
  APIError,
  AuthError,
  NotFoundError,
  ProtocolError,
  QuotaExceededError,
} from "./errors.js";
import {
  decodeBase64,
  encodeBase64,
  requestJson,
  toBytes,
  type FetchLike,
} from "./http.js";
import {
  internal,
  type CreateSandboxOptions,
  type ExecResult,
  type FileEntry,
  type NetworkPolicy,
  type NodeInfo,
  type PtyOptions,
  type PtyResult,
  type SandboxInfo,
} from "./models.js";

export interface ClientOptions {
  apiKey?: string;
  teamId?: string;
  /** Request timeout in milliseconds. PTY reads extend this automatically. */
  timeoutMs?: number;
  /** Custom fetch implementation, useful for tests and proxies. */
  fetch?: FetchLike;
}

interface RequestArgs {
  body?: unknown;
  idempotencyKey?: string;
  timeoutMs?: number;
}

function asRecord(value: unknown, what: string): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new ProtocolError(`unexpected ${what} response`);
  }
  return value as Record<string, unknown>;
}

/** HTTP client for an Orosbox control plane. */
export class Client {
  readonly baseUrl: string;
  private readonly apiKey?: string;
  private readonly teamId?: string;
  private readonly timeoutMs: number;
  private readonly fetchImpl?: FetchLike;

  constructor(baseUrl = "http://127.0.0.1:8080", options: ClientOptions = {}) {
    this.baseUrl = baseUrl.replace(/\/+$/, "");
    this.apiKey = options.apiKey;
    this.teamId = options.teamId;
    this.timeoutMs = options.timeoutMs ?? 30_000;
    this.fetchImpl = options.fetch;
  }

  private url(path: string): string {
    return this.baseUrl + path;
  }

  private headers(idempotencyKey?: string): Record<string, string> {
    const headers: Record<string, string> = {};
    if (this.apiKey) {
      headers["X-API-Key"] = this.apiKey;
    }
    if (this.teamId) {
      headers["X-Team-ID"] = this.teamId;
    }
    if (idempotencyKey) {
      headers["Idempotency-Key"] = idempotencyKey;
    }
    return headers;
  }

  private async request(
    method: string,
    path: string,
    args: RequestArgs = {},
  ): Promise<unknown> {
    const { status, body } = await requestJson(method, this.url(path), {
      headers: this.headers(args.idempotencyKey),
      body: args.body,
      timeoutMs: args.timeoutMs ?? this.timeoutMs,
      fetchImpl: this.fetchImpl,
    });
    if (status >= 400) {
      let message = "";
      if (typeof body === "object" && body !== null && "error" in body) {
        message = String((body as Record<string, unknown>).error);
      }
      if (!message) {
        message = `HTTP ${status}`;
      }
      if (status === 401 || status === 403) {
        throw new AuthError(status, message, body);
      }
      if (status === 404) {
        throw new NotFoundError(status, message, body);
      }
      if (status === 429) {
        throw new QuotaExceededError(status, message, body);
      }
      throw new APIError(status, message, body);
    }
    return body;
  }

  /** Create a sandbox and return its full record. */
  async createSandbox(options: CreateSandboxOptions): Promise<SandboxInfo> {
    const body: Record<string, unknown> = {
      template_id: options.templateId,
      cpu_millicores: options.cpuMillicores ?? 1000,
      memory_mb: options.memoryMb ?? 512,
    };
    if (options.env) {
      body.env = options.env;
    }
    if (options.command) {
      body.command = [...options.command];
    }
    if (options.networkPolicy) {
      body.network_policy = internal.networkPolicyToJSON(options.networkPolicy);
    }
    if (options.secretNames) {
      body.secret_names = [...options.secretNames];
    }
    if (options.ttlSeconds && options.ttlSeconds > 0) {
      body.ttl_seconds = options.ttlSeconds;
    }

    const data = asRecord(
      await this.request("POST", "/v1/sandboxes", {
        body,
        idempotencyKey: options.idempotencyKey,
      }),
      "create sandbox",
    );
    // The create response is intentionally small; fetch the full record.
    return this.getSandbox(String(data.sandbox_id));
  }

  /** List the calling team's sandboxes, newest first. */
  async listSandboxes(): Promise<SandboxInfo[]> {
    const body = await this.request("GET", "/v1/sandboxes");
    if (!Array.isArray(body)) {
      throw new ProtocolError("unexpected sandbox list response");
    }
    return body.map(internal.sandboxInfoFromJSON);
  }

  async getSandbox(sandboxId: string): Promise<SandboxInfo> {
    return internal.sandboxInfoFromJSON(
      await this.request("GET", `/v1/sandboxes/${encodeURIComponent(sandboxId)}`),
    );
  }

  async deleteSandbox(sandboxId: string): Promise<void> {
    await this.request("DELETE", `/v1/sandboxes/${encodeURIComponent(sandboxId)}`);
  }

  /** Run a command. A string is wrapped in `/bin/sh -c`. */
  async exec(
    sandboxId: string,
    command: string | readonly string[],
    timeoutMs = 20_000,
  ): Promise<ExecResult> {
    const argv = typeof command === "string" ? ["/bin/sh", "-c", command] : [...command];
    const data = asRecord(
      await this.request("POST", `/v1/sandboxes/${encodeURIComponent(sandboxId)}/exec`, {
        body: { command: argv, timeout_ms: timeoutMs },
      }),
      "exec",
    );
    return {
      exitCode: Number(data.exit_code ?? -1),
      stdout: String(data.stdout ?? ""),
      stderr: String(data.stderr ?? ""),
    };
  }

  async readFile(sandboxId: string, path: string): Promise<Uint8Array> {
    const data = asRecord(
      await this.request("POST", `/v1/sandboxes/${encodeURIComponent(sandboxId)}/files/read`, {
        body: { path },
      }),
      "file read",
    );
    return decodeBase64(String(data.content ?? ""));
  }

  async writeFile(
    sandboxId: string,
    path: string,
    content: Uint8Array | string,
    mode = 0o644,
  ): Promise<void> {
    await this.request("POST", `/v1/sandboxes/${encodeURIComponent(sandboxId)}/files/write`, {
      body: {
        path,
        content: encodeBase64(toBytes(content)),
        mode,
      },
    });
  }

  async listFiles(
    sandboxId: string,
    path: string,
    recursive = false,
  ): Promise<FileEntry[]> {
    const data = asRecord(
      await this.request("POST", `/v1/sandboxes/${encodeURIComponent(sandboxId)}/files/list`, {
        body: { path, recursive },
      }),
      "file list",
    );
    const entries = Array.isArray(data.entries) ? data.entries : [];
    return entries.map(internal.fileEntryFromJSON);
  }

  async deleteFile(sandboxId: string, path: string, recursive = false): Promise<void> {
    await this.request("POST", `/v1/sandboxes/${encodeURIComponent(sandboxId)}/files/delete`, {
      body: { path, recursive },
    });
  }

  /** Start a PTY session and return its id. */
  async ptyCreate(
    sandboxId: string,
    command: readonly string[],
    options: PtyOptions = {},
  ): Promise<string> {
    const data = asRecord(
      await this.request("POST", `/v1/sandboxes/${encodeURIComponent(sandboxId)}/pty`, {
        body: {
          command: [...command],
          rows: options.rows ?? 24,
          cols: options.cols ?? 80,
        },
      }),
      "pty create",
    );
    const ptyId = String(data.pty_id ?? "");
    if (!ptyId) {
      throw new ProtocolError("pty create response has no pty_id");
    }
    return ptyId;
  }

  /** Long-poll one output chunk. */
  async ptyRead(sandboxId: string, ptyId: string, timeoutMs = 5_000): Promise<PtyResult> {
    const data = asRecord(
      await this.request(
        "POST",
        `/v1/sandboxes/${encodeURIComponent(sandboxId)}/pty/${encodeURIComponent(ptyId)}/read`,
        {
          body: { timeout_ms: timeoutMs },
          timeoutMs: Math.max(this.timeoutMs, timeoutMs + 5_000),
        },
      ),
      "pty read",
    );
    return {
      data: decodeBase64(String(data.data ?? "")),
      closed: Boolean(data.closed ?? false),
      exitCode: Number(data.exit_code ?? 0),
    };
  }

  async ptyWrite(
    sandboxId: string,
    ptyId: string,
    data: Uint8Array | string,
  ): Promise<void> {
    await this.request(
      "POST",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/pty/${encodeURIComponent(ptyId)}/write`,
      { body: { data: encodeBase64(toBytes(data)) } },
    );
  }

  async ptyResize(
    sandboxId: string,
    ptyId: string,
    rows: number,
    cols: number,
  ): Promise<void> {
    await this.request(
      "POST",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/pty/${encodeURIComponent(ptyId)}/resize`,
      { body: { rows, cols } },
    );
  }

  async ptyClose(sandboxId: string, ptyId: string): Promise<void> {
    await this.request(
      "DELETE",
      `/v1/sandboxes/${encodeURIComponent(sandboxId)}/pty/${encodeURIComponent(ptyId)}`,
    );
  }

  async pause(sandboxId: string): Promise<SandboxInfo> {
    return internal.sandboxInfoFromJSON(
      await this.request("POST", `/v1/sandboxes/${encodeURIComponent(sandboxId)}/pause`),
    );
  }

  async resume(sandboxId: string): Promise<SandboxInfo> {
    return internal.sandboxInfoFromJSON(
      await this.request("POST", `/v1/sandboxes/${encodeURIComponent(sandboxId)}/resume`),
    );
  }

  async listNodes(): Promise<NodeInfo[]> {
    const body = await this.request("GET", "/v1/nodes");
    if (!Array.isArray(body)) {
      throw new ProtocolError("unexpected nodes response");
    }
    return body.map(internal.nodeInfoFromJSON);
  }
}
