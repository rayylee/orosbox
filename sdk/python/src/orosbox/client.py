"""Synchronous client for the orosbox control plane."""

from __future__ import annotations

import base64
from typing import Any, Optional, Sequence

from .errors import (
    APIError,
    AuthError,
    NotFoundError,
    QuotaExceededError,
)
from .http import request_json
from .models import ExecResult, FileEntry, NetworkPolicy, NodeInfo, PtyResult, SandboxInfo


class Client:
    """HTTP client for a control plane.

    Example:
        client = Client("http://127.0.0.1:8080", api_key="orosbox_...")
        info = client.create_sandbox(template_id="alpine")
    """

    def __init__(
        self,
        base_url: str = "http://127.0.0.1:8080",
        *,
        api_key: Optional[str] = None,
        team_id: Optional[str] = None,
        timeout: float = 30.0,
    ):
        self.base_url = base_url.rstrip("/")
        self.api_key = api_key
        self.team_id = team_id
        self.timeout = timeout

    def _url(self, path: str) -> str:
        return self.base_url + path

    def _headers(self, idempotency_key: Optional[str] = None) -> dict[str, str]:
        headers: dict[str, str] = {}
        if self.api_key:
            headers["X-API-Key"] = self.api_key
        if self.team_id:
            headers["X-Team-ID"] = self.team_id
        if idempotency_key:
            headers["Idempotency-Key"] = idempotency_key
        return headers

    def _request(
        self,
        method: str,
        path: str,
        *,
        body: Optional[Any] = None,
        idempotency_key: Optional[str] = None,
        timeout: Optional[float] = None,
    ) -> Any:
        status, payload = request_json(
            method,
            self._url(path),
            headers=self._headers(idempotency_key),
            body=body,
            timeout=timeout if timeout is not None else self.timeout,
        )
        if status >= 400:
            message = ""
            if isinstance(payload, dict):
                message = str(payload.get("error", ""))
            if not message:
                message = f"HTTP {status}"
            if status in (401, 403):
                raise AuthError(status, message, payload)
            if status == 404:
                raise NotFoundError(status, message, payload)
            if status == 429:
                raise QuotaExceededError(status, message, payload)
            raise APIError(status, message, payload)
        return payload

    def create_sandbox(
        self,
        *,
        template_id: str,
        cpu_millicores: int = 1000,
        memory_mb: int = 512,
        env: Optional[dict[str, str]] = None,
        command: Optional[Sequence[str]] = None,
        network_policy: Optional[NetworkPolicy] = None,
        secret_names: Optional[Sequence[str]] = None,
        ttl_seconds: int = 0,
        idempotency_key: Optional[str] = None,
    ) -> SandboxInfo:
        body: dict[str, Any] = {
            "template_id": template_id,
            "cpu_millicores": cpu_millicores,
            "memory_mb": memory_mb,
        }
        if env:
            body["env"] = env
        if command:
            body["command"] = list(command)
        if network_policy is not None:
            body["network_policy"] = network_policy.to_dict()
        if secret_names:
            body["secret_names"] = list(secret_names)
        if ttl_seconds > 0:
            body["ttl_seconds"] = ttl_seconds

        data = self._request(
            "POST",
            "/v1/sandboxes",
            body=body,
            idempotency_key=idempotency_key,
        )
        if not isinstance(data, dict):
            raise APIError(500, "unexpected create response", data)
        # The create response is intentionally small; fetch the full record.
        return self.get_sandbox(str(data["sandbox_id"]))

    def list_sandboxes(self) -> list[SandboxInfo]:
        data = self._request("GET", "/v1/sandboxes")
        if not isinstance(data, list):
            raise APIError(500, "unexpected sandbox list response", data)
        return [SandboxInfo.from_dict(item) for item in data]

    def get_sandbox(self, sandbox_id: str) -> SandboxInfo:
        data = self._request("GET", f"/v1/sandboxes/{sandbox_id}")
        if not isinstance(data, dict):
            raise APIError(500, "unexpected sandbox response", data)
        return SandboxInfo.from_dict(data)

    def delete_sandbox(self, sandbox_id: str) -> None:
        self._request("DELETE", f"/v1/sandboxes/{sandbox_id}")

    def exec(
        self,
        sandbox_id: str,
        command: str | Sequence[str],
        timeout_ms: int = 20000,
    ) -> ExecResult:
        if isinstance(command, str):
            command = ["/bin/sh", "-c", command]
        data = self._request(
            "POST",
            f"/v1/sandboxes/{sandbox_id}/exec",
            body={"command": list(command), "timeout_ms": timeout_ms},
        )
        if not isinstance(data, dict):
            raise APIError(500, "unexpected exec response", data)
        return ExecResult(
            exit_code=int(data.get("exit_code", -1)),
            stdout=str(data.get("stdout", "")),
            stderr=str(data.get("stderr", "")),
        )

    def read_file(self, sandbox_id: str, path: str) -> bytes:
        data = self._request(
            "POST",
            f"/v1/sandboxes/{sandbox_id}/files/read",
            body={"path": path},
        )
        if not isinstance(data, dict):
            raise APIError(500, "unexpected file read response", data)
        return base64.b64decode(data.get("content", ""))

    def write_file(
        self,
        sandbox_id: str,
        path: str,
        content: bytes,
        mode: int = 0o644,
    ) -> None:
        self._request(
            "POST",
            f"/v1/sandboxes/{sandbox_id}/files/write",
            body={
                "path": path,
                "content": base64.b64encode(content).decode("ascii"),
                "mode": mode,
            },
        )

    def list_files(
        self,
        sandbox_id: str,
        path: str,
        recursive: bool = False,
    ) -> list[FileEntry]:
        data = self._request(
            "POST",
            f"/v1/sandboxes/{sandbox_id}/files/list",
            body={"path": path, "recursive": recursive},
        )
        if not isinstance(data, dict):
            raise APIError(500, "unexpected file list response", data)
        return [FileEntry.from_dict(item) for item in data.get("entries", [])]

    def delete_file(
        self,
        sandbox_id: str,
        path: str,
        recursive: bool = False,
    ) -> None:
        self._request(
            "POST",
            f"/v1/sandboxes/{sandbox_id}/files/delete",
            body={"path": path, "recursive": recursive},
        )

    def pty_create(
        self,
        sandbox_id: str,
        command: Sequence[str],
        *,
        rows: int = 24,
        cols: int = 80,
    ) -> str:
        data = self._request(
            "POST",
            f"/v1/sandboxes/{sandbox_id}/pty",
            body={"command": list(command), "rows": rows, "cols": cols},
        )
        if not isinstance(data, dict) or not data.get("pty_id"):
            raise APIError(500, "unexpected pty create response", data)
        return str(data["pty_id"])

    def pty_read(self, sandbox_id: str, pty_id: str, timeout_ms: int = 5000) -> PtyResult:
        data = self._request(
            "POST",
            f"/v1/sandboxes/{sandbox_id}/pty/{pty_id}/read",
            body={"timeout_ms": timeout_ms},
            timeout=max(self.timeout, timeout_ms / 1000.0 + 5.0),
        )
        if not isinstance(data, dict):
            raise APIError(500, "unexpected pty read response", data)
        return PtyResult(
            data=base64.b64decode(data.get("data", "")),
            closed=bool(data.get("closed", False)),
            exit_code=int(data.get("exit_code", 0)),
        )

    def pty_write(self, sandbox_id: str, pty_id: str, data: bytes) -> None:
        self._request(
            "POST",
            f"/v1/sandboxes/{sandbox_id}/pty/{pty_id}/write",
            body={"data": base64.b64encode(data).decode("ascii")},
        )

    def pty_resize(self, sandbox_id: str, pty_id: str, rows: int, cols: int) -> None:
        self._request(
            "POST",
            f"/v1/sandboxes/{sandbox_id}/pty/{pty_id}/resize",
            body={"rows": rows, "cols": cols},
        )

    def pty_close(self, sandbox_id: str, pty_id: str) -> None:
        self._request("DELETE", f"/v1/sandboxes/{sandbox_id}/pty/{pty_id}")

    def pause(self, sandbox_id: str) -> SandboxInfo:
        data = self._request("POST", f"/v1/sandboxes/{sandbox_id}/pause")
        if not isinstance(data, dict):
            raise APIError(500, "unexpected pause response", data)
        return SandboxInfo.from_dict(data)

    def resume(self, sandbox_id: str) -> SandboxInfo:
        data = self._request("POST", f"/v1/sandboxes/{sandbox_id}/resume")
        if not isinstance(data, dict):
            raise APIError(500, "unexpected resume response", data)
        return SandboxInfo.from_dict(data)

    def list_nodes(self) -> list[NodeInfo]:
        data = self._request("GET", "/v1/nodes")
        if not isinstance(data, list):
            raise APIError(500, "unexpected nodes response", data)
        return [NodeInfo.from_dict(item) for item in data]

    def close(self) -> None:
        """Kept for API symmetry; urllib needs no explicit close."""

    def __enter__(self) -> "Client":
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()
