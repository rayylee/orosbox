"""Exception hierarchy for the orosbox SDK."""

from __future__ import annotations

from typing import Any, Optional


class SandboxError(Exception):
    """Base class for all SDK errors."""


class TransportError(SandboxError):
    """Raised when the HTTP request cannot reach the control plane."""


class APIError(SandboxError):
    """Raised when the control plane returns a 4xx/5xx response."""

    def __init__(self, status_code: int, message: str, body: Optional[Any] = None):
        super().__init__(message)
        self.status_code = status_code
        self.message = message
        self.body = body


class AuthError(APIError):
    """401/403 from the control plane."""


class NotFoundError(APIError):
    """404 from the control plane."""


class QuotaExceededError(APIError):
    """429 from the control plane."""
