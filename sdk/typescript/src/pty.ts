import type { Client } from "./client.js";
import { NotFoundError } from "./errors.js";
import type { PtyResult } from "./models.js";

/** A handle to one PTY session inside a sandbox. */
export class Pty {
  private readonly client: Client;
  private readonly sandboxId: string;
  private readonly ptyId: string;

  constructor(client: Client, sandboxId: string, ptyId: string) {
    this.client = client;
    this.sandboxId = sandboxId;
    this.ptyId = ptyId;
  }

  get id(): string {
    return this.ptyId;
  }

  /** Long-poll one output chunk. `closed` flips to true once the process exits. */
  read(timeoutMs = 5_000): Promise<PtyResult> {
    return this.client.ptyRead(this.sandboxId, this.ptyId, timeoutMs);
  }

  write(data: Uint8Array | string): Promise<void> {
    return this.client.ptyWrite(this.sandboxId, this.ptyId, data);
  }

  sendline(line: string): Promise<void> {
    return this.write(line + "\n");
  }

  resize(rows: number, cols: number): Promise<void> {
    return this.client.ptyResize(this.sandboxId, this.ptyId, rows, cols);
  }

  /** Read until the process exits and return everything it printed. */
  async wait(timeoutMs = 30_000): Promise<PtyResult> {
    const chunks: Uint8Array[] = [];
    let total = 0;
    for (;;) {
      const result = await this.read(timeoutMs);
      chunks.push(result.data);
      total += result.data.length;
      if (result.closed) {
        const data = new Uint8Array(total);
        let offset = 0;
        for (const chunk of chunks) {
          data.set(chunk, offset);
          offset += chunk.length;
        }
        return { data, closed: true, exitCode: result.exitCode };
      }
    }
  }

  async close(): Promise<void> {
    try {
      await this.client.ptyClose(this.sandboxId, this.ptyId);
    } catch (error) {
      if (!(error instanceof NotFoundError)) {
        throw error;
      }
    }
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }
}
