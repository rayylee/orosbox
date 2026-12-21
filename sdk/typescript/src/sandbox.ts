import type { Client } from "./client.js";
import { NotFoundError } from "./errors.js";
import type {
  CreateSandboxOptions,
  ExecResult,
  FileEntry,
  PtyOptions,
  SandboxInfo,
} from "./models.js";
import { Pty } from "./pty.js";

/** A handle to one sandbox. */
export class Sandbox {
  private readonly client: Client;
  private current: SandboxInfo;

  constructor(client: Client, info: SandboxInfo) {
    this.client = client;
    this.current = info;
  }

  get id(): string {
    return this.current.id;
  }

  get info(): SandboxInfo {
    return this.current;
  }

  static async create(
    client: Client,
    options: CreateSandboxOptions,
  ): Promise<Sandbox> {
    return new Sandbox(client, await client.createSandbox(options));
  }

  static async fromId(client: Client, sandboxId: string): Promise<Sandbox> {
    return new Sandbox(client, await client.getSandbox(sandboxId));
  }

  static async list(client: Client): Promise<Sandbox[]> {
    const infos = await client.listSandboxes();
    return infos.map((info) => new Sandbox(client, info));
  }

  async refresh(): Promise<SandboxInfo> {
    this.current = await this.client.getSandbox(this.id);
    return this.current;
  }

  exec(command: string | readonly string[], timeoutMs = 20_000): Promise<ExecResult> {
    return this.client.exec(this.id, command, timeoutMs);
  }

  readFile(path: string): Promise<Uint8Array> {
    return this.client.readFile(this.id, path);
  }

  writeFile(path: string, content: Uint8Array | string, mode = 0o644): Promise<void> {
    return this.client.writeFile(this.id, path, content, mode);
  }

  listFiles(path: string, recursive = false): Promise<FileEntry[]> {
    return this.client.listFiles(this.id, path, recursive);
  }

  deleteFile(path: string, recursive = false): Promise<void> {
    return this.client.deleteFile(this.id, path, recursive);
  }

  /** Start an interactive PTY session inside this sandbox. */
  async pty(command: readonly string[], options: PtyOptions = {}): Promise<Pty> {
    const ptyId = await this.client.ptyCreate(this.id, command, options);
    return new Pty(this.client, this.id, ptyId);
  }

  async pause(): Promise<SandboxInfo> {
    this.current = await this.client.pause(this.id);
    return this.current;
  }

  async resume(): Promise<SandboxInfo> {
    this.current = await this.client.resume(this.id);
    return this.current;
  }

  async delete(): Promise<void> {
    await this.client.deleteSandbox(this.id);
  }

  async [Symbol.asyncDispose](): Promise<void> {
    try {
      await this.delete();
    } catch (error) {
      if (!(error instanceof NotFoundError)) {
        throw error;
      }
    }
  }
}
