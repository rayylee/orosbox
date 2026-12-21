"""Request/response models for the orosbox SDK."""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime
from typing import Any, Optional, Sequence


@dataclass(frozen=True)
class NetworkRule:
    """One egress rule: domain suffix, CIDR, and/or port (0 = any)."""

    host: str = ""
    cidr: str = ""
    port: int = 0

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {}
        if self.host:
            out["host"] = self.host
        if self.cidr:
            out["cidr"] = self.cidr
        if self.port:
            out["port"] = self.port
        return out


@dataclass(frozen=True)
class NetworkPolicy:
    """Default-deny egress policy with an allowlist."""

    allow: Sequence[NetworkRule] = field(default_factory=tuple)
    allow_all: bool = False

    def to_dict(self) -> dict[str, Any]:
        return {
            "allow": [rule.to_dict() for rule in self.allow],
            "allow_all": self.allow_all,
        }


@dataclass(frozen=True)
class SandboxInfo:
    id: str
    team_id: str = ""
    template_id: str = ""
    node_id: str = ""
    sandbox_ip: str = ""
    proxy_url: str = ""
    cpu_millicores: int = 0
    memory_mb: int = 0
    status: str = "running"
    exit_code: Optional[int] = None
    expires_at: Optional[datetime] = None
    created_at: Optional[datetime] = None

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> "SandboxInfo":
        def parse_time(value: Any) -> Optional[datetime]:
            if not isinstance(value, str):
                return None
            try:
                return datetime.fromisoformat(value.replace("Z", "+00:00"))
            except ValueError:
                return None

        created_at = parse_time(data.get("created_at"))
        expires_at = parse_time(data.get("expires_at"))
        return cls(
            id=data["id"],
            team_id=data.get("team_id", ""),
            template_id=data.get("template_id", ""),
            node_id=data.get("node_id", ""),
            sandbox_ip=data.get("sandbox_ip", ""),
            proxy_url=data.get("proxy_url", ""),
            cpu_millicores=data.get("cpu_millicores", 0),
            memory_mb=data.get("memory_mb", 0),
            status=data.get("status", "running"),
            exit_code=data.get("exit_code"),
            expires_at=expires_at,
            created_at=created_at,
        )


@dataclass(frozen=True)
class ExecResult:
    exit_code: int
    stdout: str
    stderr: str


@dataclass(frozen=True)
class PtyResult:
    """One chunk read from a PTY, or the final closed state."""

    data: bytes = b""
    closed: bool = False
    exit_code: int = 0


@dataclass(frozen=True)
class NodeInfo:
    id: str
    address: str = ""
    status: str = ""
    sandbox_ids: tuple[str, ...] = ()
    templates: tuple[str, ...] = ()

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> "NodeInfo":
        return cls(
            id=data["id"],
            address=data.get("address", ""),
            status=data.get("status", ""),
            sandbox_ids=tuple(data.get("sandbox_ids", ())),
            templates=tuple(data.get("templates", ())),
        )


@dataclass(frozen=True)
class FileEntry:
    path: str
    is_dir: bool = False
    size: int = 0

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> "FileEntry":
        return cls(
            path=data.get("path", ""),
            is_dir=bool(data.get("is_dir", False)),
            size=int(data.get("size", 0)),
        )
