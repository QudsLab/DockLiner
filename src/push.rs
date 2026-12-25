//! Web push to the installed app (PWA) and to browsers: RFC 8291 encryption and RFC 8292 (VAPID).
use crate::{store, util::*};
use aes_gcm::{aead::Aead, Aes128Gcm, KeyInit};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use hmac::Mac;
use p256::{ecdh, ecdsa::{signature::Signer, Signature, SigningKey}, elliptic_curve::sec1::ToEncodedPoint, PublicKey, SecretKey};
use serde_json::{json, Value as J};
use std::{sync::Mutex, time::Duration};

/// The browser says where its messages go. Only the known push services are asked, so nobody can make
/// this server send requests elsewhere.
pub fn allowed(endpoint: &str) -> bool {
    let Some(rest) = endpoint.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").to_lowercase();
    let host = host.strip_suffix(":443").unwrap_or(&host);
    !host.contains(['@', ':', '\\']) && (["fcm.googleapis.com", "android.googleapis.com", "updates.push.services.mozilla.com", "web.push.apple.com"].contains(&host)
        || [".push.services.mozilla.com", ".push.apple.com", ".notify.windows.com"].iter().any(|s| host.ends_with(s)))
}
fn unb64(t: &str) -> Res<Vec<u8>> { B64.decode(t.trim_end_matches('=')).map_err(|_| Fail::new(400, "The browser sent a key that cannot be used")) }
fn key() -> Res<SecretKey> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock();
    if let Some(k) = store::get("push_key").as_str().and_then(|t| B64.decode(t).ok()).and_then(|b| SecretKey::from_slice(&b).ok()) { return Ok(k); }
    let k = SecretKey::random(&mut rand::rngs::OsRng);
    store::put("push_key", &json!(B64.encode(k.to_bytes())))?;
    Ok(k)
}
fn point(k: &PublicKey) -> Vec<u8> { k.to_encoded_point(false).as_bytes().to_vec() }
pub fn public_key() -> Res<String> { Ok(B64.encode(point(&key()?.public_key()))) }

pub fn subscribe(user: &str, endpoint: &str, p256dh: &str, auth: &str, device: &str) -> Res<()> {
    if !allowed(endpoint) || endpoint.len() > 2000 { return bad("This browser uses a push service DockLiner does not know"); }
    if PublicKey::from_sec1_bytes(&unb64(p256dh)?).is_err() || unb64(auth)?.len() != 16 { return bad("The browser sent a key that cannot be used"); }
    unsubscribe(endpoint)?;
    crate::db::monitor().insert("mon_push", json!({"username": cut(user, 100), "endpoint": endpoint, "p256dh": cut(p256dh, 200), "auth": cut(auth, 100), "device": cut(device, 300), "at": now()})).map(|_| ())
}
pub fn unsubscribe(endpoint: &str) -> Res<()> { store::run("DELETE FROM mon_push WHERE endpoint = ?", &[json!(endpoint)]).map(|_| ()) }
pub fn devices() -> Res<Vec<J>> { store::q("SELECT id, username AS `user`, device, at FROM mon_push ORDER BY id", &[]) }

fn mac(k: &[u8], parts: &[&[u8]]) -> Vec<u8> { let mut m = <hmac::Hmac<sha2::Sha256> as Mac>::new_from_slice(k).unwrap(); for p in parts { m.update(p); } m.finalize().into_bytes().to_vec() }
/// HKDF for at most 32 bytes.
fn derive(salt: &[u8], info: &[u8], size: usize, secret: &[u8]) -> Vec<u8> { mac(&mac(salt, &[secret]), &[info, &[1]])[..size].to_vec() }
fn encrypt(data: &[u8], p256dh: &str, auth: &str, mine: SecretKey, salt: [u8; 16]) -> Res<Vec<u8>> {
    let theirs = unb64(p256dh)?;
    let their_key = PublicKey::from_sec1_bytes(&theirs).map_err(|_| Fail::new(400, "bad key"))?;
    let me = point(&mine.public_key());
    let shared = ecdh::diffie_hellman(mine.to_nonzero_scalar(), their_key.as_affine());
    let secret = derive(&unb64(auth)?, &[b"WebPush: info\0".as_slice(), &theirs, &me].concat(), 32, shared.raw_secret_bytes());
    let (key, nonce) = (derive(&salt, b"Content-Encoding: aes128gcm\0", 16, &secret), derive(&salt, b"Content-Encoding: nonce\0", 12, &secret));
    let sealed = Aes128Gcm::new_from_slice(&key).unwrap().encrypt(aes_gcm::Nonce::from_slice(&nonce), [data, &[2]].concat().as_slice()).map_err(|_| Fail::new(500, "could not encrypt"))?;
    Ok([&salt[..], &4096u32.to_be_bytes(), &[me.len() as u8], &me, &sealed].concat())
}
fn authorization(endpoint: &str) -> Res<String> {
    let host = endpoint["https://".len()..].split('/').next().unwrap_or("");
    let part = |v: J| B64.encode(v.to_string());
    let body = format!("{}.{}", part(json!({"typ": "JWT", "alg": "ES256"})), part(json!({"aud": format!("https://{host}"), "exp": now() + 12 * 3600, "sub": "https://github.com/QudsLab/DockLiner"})));
    let k = key()?;
    let s: Signature = SigningKey::from(&k).sign(body.as_bytes());
    Ok(format!("vapid t={body}.{}, k={}", B64.encode(s.to_bytes()), B64.encode(point(&k.public_key()))))
}
/// To every device. A device that unsubscribed is forgotten.
pub fn send(title: &str, body: &str, url: &str, tag: &str) -> J {
    let data = json!({"title": cut(title, 120), "body": cut(body, 600), "url": url, "tag": tag}).to_string();
    let (mut sent, mut failed) = (0, 0);
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(10)).build();
    for d in store::q("SELECT endpoint, p256dh, auth FROM mon_push", &[]).unwrap_or_default() {
        let to = d.s("endpoint");
        if !allowed(&to) { continue; }
        let r = (|| {
            let b = encrypt(data.as_bytes(), &d.s("p256dh"), &d.s("auth"), SecretKey::random(&mut rand::rngs::OsRng), rand::random())?;
            match agent.post(&to).set("Content-Encoding", "aes128gcm").set("TTL", "86400").set("Urgency", "high").set("Authorization", &authorization(&to)?).send_bytes(&b) {
                Err(ureq::Error::Status(404 | 410, _)) => { unsubscribe(&to)?; Ok(false) }
                Err(e) => Err(crate::net::said(e)),
                Ok(a) => Ok(a.status() < 300),
            }
        })();
        if r.unwrap_or(false) { sent += 1 } else { failed += 1 }
    }
    json!({"sent": sent, "failed": failed})
}

/// The example in RFC 8291, section 5.
#[test]
fn rfc8291() {
    let mine = SecretKey::from_slice(&B64.decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw").unwrap()).unwrap();
    let salt = B64.decode("DGv6ra1nlYgDCS1FRnbzlw").unwrap().try_into().unwrap();
    let out = encrypt(b"When I grow up, I want to be a watermelon", "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4", "BTBZMqHH6r4Tts7J_aSIgg", mine, salt).unwrap();
    assert_eq!(B64.encode(out), "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN");
    assert!(allowed("https://fcm.googleapis.com/fcm/send/x") && !allowed("https://fcm.googleapis.com.evil.test/") && !allowed("https://a@fcm.googleapis.com/") && !allowed("http://fcm.googleapis.com/"));
}
