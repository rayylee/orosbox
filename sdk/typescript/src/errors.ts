/** Base class for all SDK errors. */
export class SandboxError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "SandboxError";
  }
}

/** The HTTP request never reached the control plane. */
export class TransportError extends SandboxError {
  constructor(message: string) {
    super(message);
    this.name = "TransportError";
  }
}

/** The control plane answered with a 4xx/5xx status. */
export class APIError extends SandboxError {
  readonly status: number;
  readonly body: unknown;

  constructor(status: number, message: string, body: unknown = undefined) {
    super(message);
    this.name = "APIError";
    this.status = status;
    this.body = body;
  }
}

/** 401/403 from the control plane. */
export class AuthError extends APIError {
  constructor(status: number, message: string, body: unknown = undefined) {
    super(status, message, body);
    this.name = "AuthError";
  }
}

/** 404 from the control plane. */
export class NotFoundError extends APIError {
  constructor(status: number, message: string, body: unknown = undefined) {
    super(status, message, body);
    this.name = "NotFoundError";
  }
}

/** 429 from the control plane (team quota or concurrency limit). */
export class QuotaExceededError extends APIError {
  constructor(status: number, message: string, body: unknown = undefined) {
    super(status, message, body);
    this.name = "QuotaExceededError";
  }
}

/** An API response did not match the documented shape. */
export class ProtocolError extends SandboxError {
  constructor(message: string) {
    super(message);
    this.name = "ProtocolError";
  }
}
