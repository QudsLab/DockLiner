import hashlib, hmac, json, os, secrets, time
from pathlib import Path
from typing import Optional
from datetime import datetime, timedelta
from fastapi import Request, HTTPException, Depends
from fastapi.responses import RedirectResponse
from blake3 import blake3
from app.core.config import ALLOWED_USERS, _write_env_value

def hash_pass(password: str) -> str:
    return blake3(password.encode("utf-8")).hexdigest(length=64)

def verify(user: str, password: str) -> bool:
    h = hash_pass(password)
    for entry in ALLOWED_USERS:
        if entry.get("user") == user and hmac.compare_digest(str(entry.get("hash") or ""), h):
            return True
    return False

# ---------- signed session cookie ----------
# The cookie used to hold just the user name, which anyone could set by hand to
# get in without a password. It now carries "user|issued|signature": an HMAC with
# a secret key that only this server knows, bound to the user's current password
# hash (changing a password, or removing the user, ends their sessions).

SESSION_MAX_AGE = 30 * 24 * 3600
_SECRET_FILE = Path(os.environ.get("DOCKLINER_SECRET_FILE") or (Path(__file__).resolve().parent.parent.parent / ".dockliner_secret"))
_secret_cache: Optional[bytes] = None


def _secret() -> bytes:
    """Random per-install key, created on first use; not tracked by git."""
    global _secret_cache
    if _secret_cache:
        return _secret_cache
    try:
        key = _SECRET_FILE.read_text(encoding="utf-8").strip()
    except OSError:
        key = ""
    if len(key) < 32:
        key = secrets.token_hex(32)
        try:
            _SECRET_FILE.write_text(key, encoding="utf-8")
            try:
                os.chmod(_SECRET_FILE, 0o600)
            except OSError:
                pass
        except OSError:
            pass  # read-only install: sessions then last until the next restart
    _secret_cache = key.encode("utf-8")
    return _secret_cache


def _user_hash(user: str) -> Optional[str]:
    for entry in ALLOWED_USERS:
        if entry.get("user") == user:
            return str(entry.get("hash") or "")
    return None


def _sign(user: str, issued: int, pw_hash: str) -> str:
    msg = f"{user}|{issued}|{pw_hash}".encode("utf-8")
    return hmac.new(_secret(), msg, hashlib.sha256).hexdigest()


def make_session(user: str) -> str:
    issued = int(time.time())
    return f"{user}|{issued}|{_sign(user, issued, _user_hash(user) or '')}"


def read_session(value: str) -> str:
    """The user name if the cookie is genuine, current and the user still exists, else ""."""
    try:
        user, issued_s, sig = (value or "").rsplit("|", 2)
        issued = int(issued_s)
    except ValueError:
        return ""
    if not user or time.time() - issued > SESSION_MAX_AGE or issued > time.time() + 300:
        return ""
    pw_hash = _user_hash(user)
    if pw_hash is None:
        return ""
    return user if hmac.compare_digest(sig, _sign(user, issued, pw_hash)) else ""


def get_session_user(request: Request) -> str:
    return read_session(request.cookies.get("dockliner_user", ""))

def require_auth(request: Request):
    user = get_session_user(request)
    if not user:
        raise HTTPException(status_code=307, headers={"Location":"/login"}, detail="Not authenticated")
    return user

def require_admin(request: Request):
    """root, or the first configured user when there is no root."""
    user = require_auth(request)
    names = [e.get("user") for e in ALLOWED_USERS]
    if user != ("root" if "root" in names else names[0]):
        raise HTTPException(status_code=403, detail="Administrator only")
    return user

def uses_default_password() -> bool:
    """The default is printed in the README, so anyone can log in with it."""
    default = hash_pass("qwer.1234")
    return any(e.get("hash") == default for e in ALLOWED_USERS)

def set_password(user: str, password: str) -> None:
    users = [{**e, "hash": hash_pass(password)} if e.get("user") == user else e for e in ALLOWED_USERS]
    if not _write_env_value("USERS", json.dumps(users, separators=(",", ":"))):
        raise OSError("could not write .env")
    ALLOWED_USERS[:] = users  # in place: sessions signed with the old password end now

def login_user(user: str) -> dict:
    return {"dockliner_user": make_session(user), "dockliner_login": str(datetime.utcnow())}

def logout_user() -> dict:
    return {"dockliner_user": "", "dockliner_login": ""}
