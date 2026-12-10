//! Web server building blocks shared by the thermostat's and the dashboard's web UIs: responses,
//! redirects, forms, the page frame and style, and firmware upload. Each device keeps its own
//! routes and pages.

use core::fmt::Write as _;

use embedded_io_async::{Read, Write};
use heapless::String;

use crate::http::{self, BufWriter, Escape, HttpError, Request};
use crate::platform::Ota;

/// Write a complete response. The body is rendered into the start of `buf` first, to learn its
/// length; the last 512 bytes of `buf` hold the head.
pub async fn respond<S: Write>(
    sock: &mut S,
    buf: &mut [u8],
    status: u16,
    content_type: &str,
    extra_headers: &[&str],
    body: impl FnOnce(&mut BufWriter<'_>) -> core::fmt::Result,
) -> Result<(), HttpError> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        303 => "See Other",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        422 => "Unprocessable Content",
        _ => "Internal Server Error",
    };
    let split = buf.len() - 512;
    let (body_buf, head_buf) = buf.split_at_mut(split);
    let mut b = BufWriter::new(body_buf);
    let _ = body(&mut b);
    let mut h = BufWriter::new(head_buf);
    let _ = write!(
        h,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n",
        b.len()
    );
    for x in extra_headers {
        let _ = write!(h, "{x}\r\n");
    }
    let _ = h.write_str("\r\n");
    http::write_all(sock, h.as_bytes()).await?;
    http::write_all(sock, b.as_bytes()).await?;
    sock.flush().await.map_err(|_| HttpError::Io)
}

/// 303 to `to`. `session`: `Some(token)` sets the session cookie, `Some("")` clears it.
pub async fn redirect<S: Write>(
    sock: &mut S,
    buf: &mut [u8],
    to: &str,
    session: Option<&str>,
) -> Result<(), HttpError> {
    let mut loc: String<64> = String::new();
    let _ = write!(loc, "Location: {to}");
    let mut cookie: String<128> = String::new();
    match session {
        Some("") => {
            let _ = cookie
                .push_str("Set-Cookie: session=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict");
        }
        Some(t) => {
            let _ = write!(
                cookie,
                "Set-Cookie: session={t}; Path=/; HttpOnly; SameSite=Strict"
            );
        }
        None => {}
    }
    let headers: &[&str] = if cookie.is_empty() {
        &[&loc]
    } else {
        &[&loc, &cookie]
    };
    respond(sock, buf, 303, "text/plain", headers, |_| Ok(())).await
}

pub async fn error<S: Write>(
    sock: &mut S,
    buf: &mut [u8],
    status: u16,
    msg: &str,
) -> Result<(), HttpError> {
    respond(sock, buf, status, "text/plain", &[], |w| w.write_str(msg)).await
}

/// An HTML page in the shared frame: `app` in the header, `nav` (raw HTML) beside it when given,
/// then `title` and the content.
pub async fn page<S: Write>(
    sock: &mut S,
    buf: &mut [u8],
    app: &str,
    nav: Option<&str>,
    title: &str,
    content: impl FnOnce(&mut BufWriter<'_>) -> core::fmt::Result,
) -> Result<(), HttpError> {
    respond(sock, buf, 200, "text/html; charset=utf-8", &[], |w| {
        write!(
            w,
            "<!doctype html><html><head><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\">\
<title>{title} · {app}</title><style>{CSS}</style></head><body><header><b>{app}</b>"
        )?;
        if let Some(nav) = nav {
            w.write_str(nav)?;
        }
        write!(w, "</header><main><h1>{title}</h1>")?;
        content(w)?;
        w.write_str("</main></body></html>")
    })
    .await
}

pub const CSS: &str = "body{font-family:system-ui,sans-serif;margin:0;background:#f4f5f7;color:#222}\
header{display:flex;gap:1em;align-items:center;justify-content:space-between;background:#234;color:#fff;padding:.6em 1em}\
nav{display:flex;gap:1em;align-items:center}nav a{color:#fff}nav form{margin:0}\
main{max-width:34em;margin:1em auto;background:#fff;padding:1em 1.5em;border-radius:6px}\
label{display:block;margin:.6em 0 .2em}input{width:100%;padding:.4em;box-sizing:border-box}\
button{margin-top:1em;padding:.4em 1em}fieldset{margin:1em 0;border:1px solid #ccc}\
.ok{background:#dfd;padding:.5em}.err{background:#fdd;padding:.5em}td{padding:.2em .8em .2em 0}\
input[type=checkbox]{width:auto}.s{margin-left:2em}.b{display:inline;margin:0}\
.b button{margin:0 0 0 .6em;padding:.1em .6em}.h input{width:4.5em}";

pub enum Notice {
    Ok(&'static str),
    Err(&'static str),
}

pub fn notice(w: &mut BufWriter<'_>, n: Option<Notice>) -> core::fmt::Result {
    match n {
        Some(Notice::Ok(m)) => write!(w, "<p class=ok>{m}</p>"),
        Some(Notice::Err(m)) => write!(w, "<p class=err>{m}</p>"),
        None => Ok(()),
    }
}

/// Read a form body (`Content-Length` bytes, starting with `prefix` already read with the head).
pub async fn read_form<'b, S: Read>(
    sock: &mut S,
    req: &Request<'_>,
    prefix: &[u8],
    buf: &'b mut [u8],
) -> Result<&'b str, HttpError> {
    let len = req.content_length;
    if len > buf.len() || prefix.len() > len {
        return Err(HttpError::Malformed);
    }
    buf[..prefix.len()].copy_from_slice(prefix);
    let mut got = prefix.len();
    while got < len {
        let n = sock
            .read(&mut buf[got..len])
            .await
            .map_err(|_| HttpError::Io)?;
        if n == 0 {
            return Err(HttpError::Closed);
        }
        got += n;
    }
    core::str::from_utf8(&buf[..len]).map_err(|_| HttpError::Malformed)
}

/// Stream the request body into the OTA sink. The outer `Result` is for I/O
/// failures (connection dropped), the inner one for update errors to report.
pub async fn receive_update<S: Read, O: Ota>(
    sock: &mut S,
    ota: &mut O,
    req: &Request<'_>,
    prefix: &[u8],
    buf: &mut [u8],
) -> Result<Result<String<32>, &'static str>, HttpError> {
    let total = req.content_length as u32;
    if total == 0 {
        return Ok(Err("empty body"));
    }
    if let Err(e) = ota.ota_begin(total) {
        return Ok(Err(e.as_str()));
    }
    let mut offset = 0u32;
    let mut pending: &[u8] = &prefix[..prefix.len().min(total as usize)];
    loop {
        if !pending.is_empty() {
            if let Err(e) = ota.ota_write(offset, pending) {
                ota.ota_abort();
                return Ok(Err(e.as_str()));
            }
            offset += pending.len() as u32;
        }
        if offset >= total {
            break;
        }
        let want = buf.len().min((total - offset) as usize);
        let n = match sock.read(&mut buf[..want]).await {
            Ok(0) | Err(_) => {
                ota.ota_abort();
                return Err(HttpError::Closed);
            }
            Ok(n) => n,
        };
        pending = &buf[..n];
    }
    Ok(ota.ota_finish().map_err(|e| e.as_str()))
}

/// The firmware page: running version, a file picker and upload progress (posts to `/api/update`,
/// then polls `/api/status` until the new version answers).
pub fn update_page(w: &mut BufWriter<'_>, version: &str) -> core::fmt::Result {
    write!(
        w,
        "<p>Running <b>{}</b>. Upload a <code>.img</code> built by <code>cargo xtask build</code>. \
The new firmware is verified, swapped in on reboot and rolled back automatically if it fails to confirm itself.</p>\
<input type=file id=f accept=.img><button id=b>Upload</button><p><progress id=p max=1 value=0></progress> <span id=m></span></p>\
<script>{}</script>",
        Escape(version),
        UPDATE_JS
    )
}

const UPDATE_JS: &str = "b.onclick=()=>{const file=f.files[0];if(!file)return;const x=new XMLHttpRequest();\
x.open('POST','/api/update');x.upload.onprogress=e=>{p.value=e.loaded/e.total};\
x.onload=()=>{const r=JSON.parse(x.responseText);if(!r.ok){m.textContent='Failed: '+r.error;return}\
m.textContent='Installed '+r.version+', rebooting…';const poll=()=>fetch('/api/status').then(r=>r.json())\
.then(s=>{m.textContent='Running '+s.version}).catch(()=>setTimeout(poll,2000));setTimeout(poll,4000)};\
x.onerror=()=>{m.textContent='Upload failed'};x.send(file)}";
