"""Web push to the installed app (PWA) and to browsers: RFC 8291 encryption and RFC 8292 (VAPID)."""
import base64
import json
import os
import struct
import threading
import time
from typing import Any, Dict, List
from urllib.parse import urlsplit

import httpx
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.asymmetric.utils import decode_dss_signature
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from cryptography.hazmat.primitives.kdf.hkdf import HKDF

from app.services import monitor_store as store

# The browser says where its messages go. Only the known push services are asked, so nobody can
# make this server send requests elsewhere.
HOSTS = ("fcm.googleapis.com", "android.googleapis.com", "updates.push.services.mozilla.com", "web.push.apple.com")
SUFFIXES = (".push.services.mozilla.com", ".push.apple.com", ".notify.windows.com")


def _b64(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def _unb64(text: str) -> bytes:
    return base64.urlsafe_b64decode(text + "=" * (-len(text) % 4))


def _point(key) -> bytes:
    return key.public_bytes(serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)


_key_lock = threading.Lock()


def _key() -> ec.EllipticCurvePrivateKey:
    with _key_lock:
        saved = store.get("push_key")
        if not saved:
            fresh = ec.generate_private_key(ec.SECP256R1())
            saved = _b64(fresh.private_numbers().private_value.to_bytes(32, "big"))
            store.put("push_key", saved)
    return ec.derive_private_key(int.from_bytes(_unb64(saved), "big"), ec.SECP256R1())


def public_key() -> str:
    return _b64(_point(_key().public_key()))


def allowed(endpoint: str) -> bool:
    u = urlsplit(endpoint or "")
    host = (u.hostname or "").lower()
    return u.scheme == "https" and u.port in (None, 443) and not u.username and (host in HOSTS or host.endswith(SUFFIXES))


def subscribe(user: str, endpoint: str, p256dh: str, auth: str, device: str) -> None:
    if not allowed(endpoint) or len(endpoint) > 2000:
        raise ValueError("This browser uses a push service DockLiner does not know")
    try:
        ec.EllipticCurvePublicKey.from_encoded_point(ec.SECP256R1(), _unb64(p256dh))
        if len(_unb64(auth)) != 16:
            raise ValueError
    except Exception:
        raise ValueError("The browser sent a key that cannot be used")
    unsubscribe(endpoint)
    with store.engine().begin() as con:
        con.execute(store.push.insert().values(username=user[:100], endpoint=endpoint, p256dh=p256dh[:200], auth=auth[:100],
                                               device=device[:300], at=int(time.time())))


def unsubscribe(endpoint: str) -> None:
    with store.engine().begin() as con:
        con.execute(store.push.delete().where(store.push.c.endpoint == endpoint))


def devices() -> List[Dict[str, Any]]:
    return [{"id": r[0], "user": r[1], "device": r[2], "at": r[3]} for r in
            store.rows("SELECT id, username, device, at FROM mon_push ORDER BY id")]


def encrypt(data: bytes, p256dh: str, auth: str) -> bytes:
    theirs = _unb64(p256dh)
    mine = ec.generate_private_key(ec.SECP256R1())
    mine_point = _point(mine.public_key())
    shared = mine.exchange(ec.ECDH(), ec.EllipticCurvePublicKey.from_encoded_point(ec.SECP256R1(), theirs))
    derive = lambda salt, info, size, secret: HKDF(hashes.SHA256(), size, salt, info).derive(secret)
    secret = derive(_unb64(auth), b"WebPush: info\0" + theirs + mine_point, 32, shared)
    salt = os.urandom(16)
    key = derive(salt, b"Content-Encoding: aes128gcm\0", 16, secret)
    nonce = derive(salt, b"Content-Encoding: nonce\0", 12, secret)
    return salt + struct.pack(">IB", 4096, len(mine_point)) + mine_point + AESGCM(key).encrypt(nonce, data + b"\x02", None)


def _authorization(endpoint: str) -> str:
    u = urlsplit(endpoint)
    part = lambda d: _b64(json.dumps(d, separators=(",", ":")).encode())
    body = part({"typ": "JWT", "alg": "ES256"}) + "." + part({
        "aud": f"{u.scheme}://{u.netloc}", "exp": int(time.time()) + 12 * 3600, "sub": "https://github.com/QudsLab/DockLiner"})
    r, s = decode_dss_signature(_key().sign(body.encode(), ec.ECDSA(hashes.SHA256())))
    return f"vapid t={body}.{_b64(r.to_bytes(32, 'big') + s.to_bytes(32, 'big'))}, k={public_key()}"


def send(title: str, body: str, url: str = "/alerts", tag: str = "") -> Dict[str, int]:
    """To every device. A device that unsubscribed is forgotten."""
    data = json.dumps({"title": title[:120], "body": body[:600], "url": url, "tag": tag}).encode()
    sent = failed = 0
    for endpoint, p256dh, auth in store.rows("SELECT endpoint, p256dh, auth FROM mon_push"):
        if not allowed(endpoint):
            continue
        try:
            r = httpx.post(endpoint, content=encrypt(data, p256dh, auth), timeout=10, follow_redirects=False,
                           headers={"Content-Encoding": "aes128gcm", "TTL": "86400", "Urgency": "high", "Authorization": _authorization(endpoint)})
            if r.status_code in (404, 410):
                unsubscribe(endpoint)
            sent, failed = (sent + 1, failed) if r.status_code < 300 else (sent, failed + 1)
        except Exception:
            failed += 1
    return {"sent": sent, "failed": failed}
