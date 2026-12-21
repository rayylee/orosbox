"""Object-oriented sandbox handle."""

from __future__ import annotations

from typing import Optional, Sequence

from .client import Client
from .errors import NotFoundError
from .models import ExecResult, FileEntry, NetworkPolicy, SandboxInfo
from .pty import Pty


class Sandbox:
    """A handle to one sandbox.

    Example:
        with Sandbox.create(client, template_id="alpine") as sbx:
            print(sbx.exec("echo hi").stdout)
    """

    def __init__(self, client: Client, info: SandboxInfo):
        self.client = client
        self._info = info

    @property
    def id(self) -> str:
        return self._info.id

    @property
    def info(self) -> SandboxInfo:
        return self._info

    @classmethod
    def create(
        cls,
        client: Client,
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
    ) -> "Sandbox":
        info = client.create_sandbox(
            template_id=template_id,
            cpu_millicores=cpu_millicores,
            memory_mb=memory_mb,
            env=env,
            command=command,
            network_policy=network_policy,
            secret_names=secret_names,
            ttl_seconds=ttl_seconds,
            idempotency_key=idempotency_key,
        )
        return cls(client, info)

    @classmethod
    def from_id(cls, client: Client, sandbox_id: str) -> "Sandbox":
        return cls(client, client.get_sandbox(sandbox_id))

    @classmethod
    def list(cls, client: Client) -> list["Sandbox"]:
        return [cls(client, info) for info in client.list_sandboxes()]

    def refresh(self) -> SandboxInfo:
        self._info = self.client.get_sandbox(self.id)
        return self._info

    def exec(self, command: str | Sequence[str], timeout_ms: int = 20000) -> ExecResult:
        return self.client.exec(self.id, command, timeout_ms=timeout_ms)

    def read_file(self, path: str) -> bytes:
        return self.client.read_file(self.id, path)

    def write_file(self, path: str, content: bytes, mode: int = 0o644) -> None:
        self.client.write_file(self.id, path, content, mode=mode)

    def list_files(self, path: str, recursive: bool = False) -> list[FileEntry]:
        return self.client.list_files(self.id, path, recursive=recursive)

    def delete_file(self, path: str, recursive: bool = False) -> None:
        self.client.delete_file(self.id, path, recursive=recursive)

    def pty(self, command: Sequence[str], *, rows: int = 24, cols: int = 80) -> Pty:
        """Start an interactive PTY session inside this sandbox."""
        pty_id = self.client.pty_create(self.id, command, rows=rows, cols=cols)
        return Pty(self.client, self.id, pty_id)

    def pause(self) -> SandboxInfo:
        self._info = self.client.pause(self.id)
        return self._info

    def resume(self) -> SandboxInfo:
        self._info = self.client.resume(self.id)
        return self._info

    def delete(self) -> None:
        self.client.delete_sandbox(self.id)

    def __enter__(self) -> "Sandbox":
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        try:
            self.delete()
        except NotFoundError:
            pass
