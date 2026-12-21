"""API keys for the remote MCP endpoint (/mcp).

Keys live in a private file next to .dockliner_secret instead of the database, so
adding the feature needs no migration and a leaked database or backup holds none of
them. Only a SHA-256 of each key is stored: keys are 256-bit random values, so a
slow password hash would add nothing.
"""
from __future__ import annotations

import hashlib
import hmac
import json
import os
import re
import secrets
import threading
import time
from pathlib import Path
from typing import Any, Dict, List, Optional

SCOPES = ("read", "files", "deploy", "docker", "system")
MAX_KEYS = 20
MAX_DAYS = 365
_KEY_RE = re.compile(r"^dlk_([0-9a-f]{12})_([A-Za-z0-9_-]{43})$")
_FILE = Path(os.environ.get("DOCKLINER_MCP_KEYS_FILE") or (Path(__file__).resolve().parent.parent.parent / ".dockliner_mcp_keys.json"))


class McpKeyService:
    _lock = threading.RLock()

    @staticmethod
    def _load() -> List[Dict[str, Any]]:
        try:
            data = json.loads(_FILE.read_text(encoding="utf-8"))
        except FileNotFoundError:
            return []
        # A damaged file raises: failing closed beats silently dropping keys on the next save.
        return data["keys"]

    @staticmethod
    def _save(keys: List[Dict[str, Any]]) -> None:
        tmp = _FILE.with_name(_FILE.name + ".tmp")
        fd = os.open(str(tmp), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump({"keys": keys}, f, indent=2)
        os.replace(tmp, _FILE)

    @staticmethod
    def _public(k: Dict[str, Any]) -> Dict[str, Any]:
        out = {f: k.get(f) for f in ("id", "name", "scopes", "created_at", "created_by", "expires_at", "last_used_at", "last_used_ip")}
        out["expired"] = k["expires_at"] <= time.time()
        return out

    @classmethod
    def list(cls) -> List[Dict[str, Any]]:
        with cls._lock:
            return [cls._public(k) for k in cls._load()]

    @classmethod
    def enabled(cls) -> bool:
        with cls._lock:
            return bool(cls._load())

    @classmethod
    def create(cls, name: str, scopes: List[str], days: int, user: str) -> Dict[str, Any]:
        """Returns the public record plus "key"; the key itself is never stored."""
        name = re.sub(r"[^\w .@-]", "", name or "").strip()[:60]
        if not name:
            raise ValueError("Give the key a name")
        if not scopes or any(s not in SCOPES for s in scopes):
            raise ValueError("Pick at least one valid permission")
        if not 1 <= days <= MAX_DAYS:
            raise ValueError(f"Expiry must be 1 to {MAX_DAYS} days")
        kid, secret = secrets.token_hex(6), secrets.token_urlsafe(32)
        key = f"dlk_{kid}_{secret}"
        rec = {
            "id": kid, "name": name, "hash": hashlib.sha256(key.encode()).hexdigest(),
            "scopes": [s for s in SCOPES if s in scopes],
            "created_at": int(time.time()), "created_by": user,
            "expires_at": int(time.time()) + days * 86400,
            "last_used_at": None, "last_used_ip": None,
        }
        with cls._lock:
            keys = cls._load()
            if len(keys) >= MAX_KEYS:
                raise ValueError(f"At most {MAX_KEYS} keys; revoke one first")
            keys.append(rec)
            cls._save(keys)
        return {**cls._public(rec), "key": key}

    @classmethod
    def revoke(cls, kid: str) -> Optional[str]:
        with cls._lock:
            keys = cls._load()
            gone = next((k for k in keys if k["id"] == kid), None)
            if gone:
                cls._save([k for k in keys if k["id"] != kid])
                return gone["name"]
            return None

    @classmethod
    def verify(cls, key: str, ip: str) -> Optional[Dict[str, Any]]:
        m = _KEY_RE.match(key or "")
        if not m:
            return None
        with cls._lock:
            keys = cls._load()
            rec = next((k for k in keys if k["id"] == m.group(1)), None)
            digest = hashlib.sha256(key.encode()).hexdigest()
            if not rec or not hmac.compare_digest(rec["hash"], digest) or rec["expires_at"] <= time.time():
                return None
            now = int(time.time())
            if now - (rec.get("last_used_at") or 0) >= 60 or rec.get("last_used_ip") != ip:
                rec["last_used_at"], rec["last_used_ip"] = now, ip
                try:
                    cls._save(keys)
                except OSError:
                    pass
            return cls._public(rec)
