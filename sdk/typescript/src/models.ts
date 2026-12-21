/** One egress rule: host suffix, CIDR, and/or port (0 = any). */
export interface NetworkRule {
  host?: string;
  cidr?: string;
  port?: number;
}

/** Default-deny egress policy with an allowlist. */
export interface NetworkPolicy {
  allow?: readonly NetworkRule[];
  allowAll?: boolean;
}

/** A sandbox record as returned by the control plane. */
export interface SandboxInfo {
  id: string;
  teamId: string;
  templateId: string;
  nodeId: string;
  sandboxIp: string;
  proxyUrl: string;
  cpuMillicores: number;
  memoryMb: number;
  status: string;
  exitCode?: number;
  expiresAt?: Date;
  createdAt?: Date;
}

/** Result of running a command in a sandbox. */
export interface ExecResult {
  exitCode: number;
  stdout: string;
  stderr: string;
}

/** One directory entry from the Files API. */
export interface FileEntry {
  path: string;
  isDir: boolean;
  size: number;
}

/** One chunk read from a PTY, or the final closed state. */
export interface PtyResult {
  data: Uint8Array;
  closed: boolean;
  exitCode: number;
}

/** A node as seen by the control plane registry. */
export interface NodeInfo {
  id: string;
  address: string;
  status: string;
  sandboxIds: readonly string[];
  templates: readonly string[];
}

/** Options for creating a sandbox. */
export interface CreateSandboxOptions {
  templateId: string;
  cpuMillicores?: number;
  memoryMb?: number;
  env?: Record<string, string>;
  command?: readonly string[];
  networkPolicy?: NetworkPolicy;
  secretNames?: readonly string[];
  /** Sandbox lifetime in seconds; zero/omitted means no expiry. */
  ttlSeconds?: number;
  idempotencyKey?: string;
}

/** Options for starting a PTY session. */
export interface PtyOptions {
  rows?: number;
  cols?: number;
}

function networkPolicyToJSON(policy: NetworkPolicy): Record<string, unknown> {
  return {
    allow: (policy.allow ?? []).map((rule) => ({
      ...(rule.host ? { host: rule.host } : {}),
      ...(rule.cidr ? { cidr: rule.cidr } : {}),
      ...(rule.port ? { port: rule.port } : {}),
    })),
    allow_all: policy.allowAll ?? false,
  };
}

function sandboxInfoFromJSON(raw: unknown): SandboxInfo {
  if (typeof raw !== "object" || raw === null) {
    throw new TypeError("sandbox response is not an object");
  }
  const data = raw as Record<string, unknown>;
  const parseTime = (value: unknown): Date | undefined => {
    if (typeof value !== "string") {
      return undefined;
    }
    const parsed = new Date(value);
    return Number.isNaN(parsed.getTime()) ? undefined : parsed;
  };
  const createdAt = parseTime(data.created_at);
  const expiresAt = parseTime(data.expires_at);
  return {
    id: String(data.id ?? ""),
    teamId: String(data.team_id ?? ""),
    templateId: String(data.template_id ?? ""),
    nodeId: String(data.node_id ?? ""),
    sandboxIp: String(data.sandbox_ip ?? ""),
    proxyUrl: String(data.proxy_url ?? ""),
    cpuMillicores: Number(data.cpu_millicores ?? 0),
    memoryMb: Number(data.memory_mb ?? 0),
    status: String(data.status ?? "running"),
    ...(typeof data.exit_code === "number" ? { exitCode: data.exit_code } : {}),
    ...(expiresAt ? { expiresAt } : {}),
    ...(createdAt ? { createdAt } : {}),
  };
}

function fileEntryFromJSON(raw: unknown): FileEntry {
  if (typeof raw !== "object" || raw === null) {
    throw new TypeError("file entry is not an object");
  }
  const data = raw as Record<string, unknown>;
  return {
    path: String(data.path ?? ""),
    isDir: Boolean(data.is_dir ?? false),
    size: Number(data.size ?? 0),
  };
}

function nodeInfoFromJSON(raw: unknown): NodeInfo {
  if (typeof raw !== "object" || raw === null) {
    throw new TypeError("node response is not an object");
  }
  const data = raw as Record<string, unknown>;
  return {
    id: String(data.id ?? ""),
    address: String(data.address ?? ""),
    status: String(data.status ?? ""),
    sandboxIds: Array.isArray(data.sandbox_ids)
      ? data.sandbox_ids.map((value) => String(value))
      : [],
    templates: Array.isArray(data.templates)
      ? data.templates.map((value) => String(value))
      : [],
  };
}

export const internal = {
  networkPolicyToJSON,
  sandboxInfoFromJSON,
  fileEntryFromJSON,
  nodeInfoFromJSON,
};
