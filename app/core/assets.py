"""Links to /static files that browsers may keep for good: the version in them follows the content."""
import hashlib
from pathlib import Path
from typing import Dict, Tuple

_ROOT = Path("app/static")
_seen: Dict[str, Tuple[int, str]] = {}


def static_url(name: str) -> str:
    try:
        mtime = (_ROOT / name).stat().st_mtime_ns
        if name not in _seen or _seen[name][0] != mtime:
            _seen[name] = (mtime, hashlib.sha256((_ROOT / name).read_bytes()).hexdigest()[:10])
        return f"/static/{name}?v={_seen[name][1]}"
    except OSError:
        return f"/static/{name}"
