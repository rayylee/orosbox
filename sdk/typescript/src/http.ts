import { TransportError } from "./errors.js";

export type FetchLike = typeof fetch;

export interface JsonResponse {
  status: number;
  body: unknown;
}

export interface RequestOptions {
  headers?: Record<string, string>;
  body?: unknown;
  timeoutMs?: number;
  fetchImpl?: FetchLike;
}

/**
 * Perform a JSON request and return (status, decoded body).
 *
 * HTTP error statuses are returned, not raised, so callers can map them to
 * SDK exceptions. Transport failures raise TransportError.
 */
export async function requestJson(
  method: string,
  url: string,
  options: RequestOptions = {},
): Promise<JsonResponse> {
  const headers: Record<string, string> = {
    Accept: "application/json",
    ...(options.headers ?? {}),
  };

  let payload: Uint8Array | undefined;
  if (options.body !== undefined) {
    const encoder = new TextEncoder();
    payload = encoder.encode(JSON.stringify(options.body));
    headers["Content-Type"] = "application/json";
  }

  const fetchImpl = options.fetchImpl ?? fetch;
  const timeoutMs = options.timeoutMs ?? 30_000;

  let response: Response;
  try {
    response = await fetchImpl(url, {
      method,
      headers,
      body: payload,
      signal: AbortSignal.timeout(timeoutMs),
    });
  } catch (error) {
    throw new TransportError(String(error));
  }

  const text = await response.text();
  if (!text) {
    return { status: response.status, body: undefined };
  }
  try {
    return { status: response.status, body: JSON.parse(text) };
  } catch {
    return { status: response.status, body: text };
  }
}

export function encodeBase64(data: Uint8Array): string {
  const parts: string[] = [];
  const chunkSize = 0x8000;
  for (let offset = 0; offset < data.length; offset += chunkSize) {
    parts.push(String.fromCharCode(...data.subarray(offset, offset + chunkSize)));
  }
  return btoa(parts.join(""));
}

export function decodeBase64(text: string): Uint8Array {
  const binary = atob(text);
  const out = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) {
    out[i] = binary.charCodeAt(i);
  }
  return out;
}

export function toBytes(data: Uint8Array | string): Uint8Array {
  if (typeof data === "string") {
    return new TextEncoder().encode(data);
  }
  return data;
}
