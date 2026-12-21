"""Interactive PTY handle for one sandbox process."""

from __future__ import annotations

from typing import TYPE_CHECKING

from .errors import NotFoundError
from .models import PtyResult

if TYPE_CHECKING:  # pragma: no cover
    from .client import Client


class Pty:
    """A handle to one PTY session inside a sandbox.

    Example:
        with sbx.pty(["/bin/sh"]) as pty:
            pty.sendline("echo hello")
            print(pty.read().data.decode())
    """

    def __init__(self, client: "Client", sandbox_id: str, pty_id: str):
        self.client = client
        self.sandbox_id = sandbox_id
        self._id = pty_id
        self._closed = False

    @property
    def id(self) -> str:
        return self._id

    def read(self, timeout_ms: int = 5000) -> PtyResult:
        """Long-poll one output chunk. Returns ``closed=True`` once the process exits."""
        result = self.client.pty_read(self.sandbox_id, self._id, timeout_ms=timeout_ms)
        if result.closed:
            self._closed = True
        return result

    def write(self, data: bytes | str) -> None:
        if isinstance(data, str):
            data = data.encode("utf-8")
        self.client.pty_write(self.sandbox_id, self._id, data)

    def sendline(self, line: str) -> None:
        self.write(line + "\n")

    def resize(self, rows: int, cols: int) -> None:
        self.client.pty_resize(self.sandbox_id, self._id, rows, cols)

    def wait(self, timeout_ms: int = 30000) -> PtyResult:
        """Read until the process exits and return everything it printed."""
        chunks: list[bytes] = []
        exit_code = 0
        while True:
            result = self.read(timeout_ms=timeout_ms)
            chunks.append(result.data)
            if result.closed:
                exit_code = result.exit_code
                break
        return PtyResult(data=b"".join(chunks), closed=True, exit_code=exit_code)

    def close(self) -> None:
        try:
            self.client.pty_close(self.sandbox_id, self._id)
        except NotFoundError:
            pass
        self._closed = True

    def __enter__(self) -> "Pty":
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()
