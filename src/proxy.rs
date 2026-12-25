//! Only in debug builds: what is not written yet is asked from the Python version, to compare both.
use axum::{body::Body, http::{HeaderMap, Uri}, response::Response};
use futures_util::StreamExt;
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpStream};

pub async fn pass(old: &str, method: &str, uri: &Uri, headers: &HeaderMap, body: Body) -> Response {
    let broken = |e: String| Response::builder().status(502).body(Body::from(e)).unwrap();
    let mut all = vec![];
    let mut s = body.into_data_stream();
    while let Some(Ok(c)) = s.next().await { all.extend_from_slice(&c); }
    let mut t = match TcpStream::connect(old.trim_start_matches("http://")).await { Ok(t) => t, Err(e) => return broken(e.to_string()) };
    let mut head = format!("{method} {} HTTP/1.0\r\n", uri);
    for (k, v) in headers { if !["connection", "content-length", "accept-encoding", "transfer-encoding"].contains(&k.as_str()) { head += &format!("{k}: {}\r\n", String::from_utf8_lossy(v.as_bytes())); } }
    head += &format!("content-length: {}\r\nconnection: close\r\n\r\n", all.len());
    if let Err(e) = async { t.write_all(head.as_bytes()).await?; t.write_all(&all).await }.await { return broken(e.to_string()); }
    let mut got = vec![];
    let end = loop {
        let mut b = [0; 8192];
        match t.read(&mut b).await { Ok(0) | Err(_) => return broken("no answer".into()), Ok(n) => got.extend_from_slice(&b[..n]) }
        if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") { break i; }
    };
    let text = String::from_utf8_lossy(&got[..end]).into_owned();
    let mut lines = text.split("\r\n");
    let mut out = Response::builder().status(lines.next().and_then(|l| l.split(' ').nth(1)?.parse::<u16>().ok()).unwrap_or(502)).header("x-from", "python");
    for l in lines { if let Some((k, v)) = l.split_once(':') { if !["connection", "transfer-encoding", "content-length"].contains(&k.to_lowercase().as_str()) { out = out.header(k, v.trim()); } } }
    let first = bytes::Bytes::copy_from_slice(&got[end + 4..]);
    let rest = futures_util::stream::unfold(t, |mut t| async move { let mut b = vec![0; 65536]; match t.read(&mut b).await { Ok(n) if n > 0 => { b.truncate(n); Some((Ok::<_, std::io::Error>(bytes::Bytes::from(b)), t)) } _ => None } });
    out.body(Body::from_stream(futures_util::stream::once(async { Ok(first) }).chain(rest))).unwrap()
}
