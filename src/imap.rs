//! Minimal IMAP4rev1 backend (TLS via rustls, implicit TLS on port 993). Password / app-password login only.
#![allow(deprecated)]
use crate::{parse_dur, Action, Backend, Filter, NEEDS_JMAP};
use chrono::Utc;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

type Tls = StreamOwned<ClientConnection, TcpStream>;

pub struct Imap {
    r: BufReader<Tls>,
    n: u32,
    caps: String,
    boxes: Option<Vec<(String, Vec<String>)>>, // name, lowercase attributes
    sel: Option<String>,
}

fn q(s: &str) -> String { format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")) }

impl Imap {
    pub fn connect(host: &str, port: u16, user: &str, pass: &str) -> Result<Imap, String> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions().map_err(|e| e.to_string())?
            .with_root_certificates(roots).with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| format!("bad host: {e}"))?;
        let conn = ClientConnection::new(Arc::new(cfg), name).map_err(|e| e.to_string())?;
        let tcp = TcpStream::connect((host, port)).map_err(|e| format!("imap connect {host}:{port}: {e}"))?;
        tcp.set_read_timeout(Some(Duration::from_secs(90))).ok();
        tcp.set_write_timeout(Some(Duration::from_secs(30))).ok();
        let mut im = Imap { r: BufReader::new(StreamOwned::new(conn, tcp)), n: 0, caps: String::new(), boxes: None, sel: None };
        im.line()?; // greeting
        im.run(&format!("LOGIN {} {}", q(user), q(pass))).map_err(|e| format!("imap login failed: {e}"))?;
        im.caps = im.run("CAPABILITY")?.join(" ").to_uppercase();
        Ok(im)
    }

    /// One logical response line; IMAP literals ({N}) are read and appended after a newline.
    fn line(&mut self) -> Result<String, String> {
        let mut out = String::new();
        loop {
            let mut b = Vec::new();
            let n = self.r.read_until(b'\n', &mut b).map_err(|e| format!("imap read: {e}"))?;
            if n == 0 { return Err("imap: connection closed".into()); }
            let s = String::from_utf8_lossy(&b).to_string();
            let t = s.trim_end_matches(['\r', '\n']);
            out.push_str(t);
            if t.ends_with('}') {
                if let Some(i) = t.rfind('{') {
                    if let Ok(len) = t[i + 1..t.len() - 1].parse::<usize>() {
                        let mut buf = vec![0u8; len];
                        self.r.read_exact(&mut buf).map_err(|e| format!("imap read: {e}"))?;
                        out.push('\n');
                        out.push_str(&String::from_utf8_lossy(&buf));
                        continue;
                    }
                }
            }
            return Ok(out);
        }
    }

    /// Sends a tagged command; returns untagged response lines. Errors on NO/BAD.
    fn run(&mut self, cmd: &str) -> Result<Vec<String>, String> {
        self.n += 1;
        let tag = format!("A{}", self.n);
        let w = self.r.get_mut();
        w.write_all(format!("{tag} {cmd}\r\n").as_bytes()).map_err(|e| format!("imap write: {e}"))?;
        w.flush().map_err(|e| format!("imap write: {e}"))?;
        let mut out = vec![];
        loop {
            let l = self.line()?;
            if let Some(rest) = l.strip_prefix(&format!("{tag} ")) {
                return if rest.to_uppercase().starts_with("OK") { Ok(out) } else { Err(rest.to_string()) };
            }
            out.push(l);
        }
    }

    fn load_boxes(&mut self) -> Result<(), String> {
        if self.boxes.is_some() { return Ok(()); }
        let lines = self.run("LIST \"\" \"*\"")?;
        let mut v = vec![];
        for l in lines {
            let Some(o) = l.find('(') else { continue };
            let Some(c) = l[o..].find(')') else { continue };
            let attrs: Vec<String> = l[o + 1..o + c].split_whitespace().map(|a| a.to_lowercase()).collect();
            let rest = l[o + c + 1..].trim_start();
            let after = if let Some(r) = rest.strip_prefix('"') { r.find('"').map(|i| &rest[i + 2..]).unwrap_or("") } else { rest.split_once(' ').map(|x| x.1).unwrap_or("") };
            let name = after.trim();
            let name = if name.starts_with('"') && name.ends_with('"') && name.len() >= 2 { name[1..name.len() - 1].replace("\\\"", "\"").replace("\\\\", "\\") } else { name.to_string() };
            if !name.is_empty() { v.push((name, attrs)); }
        }
        self.boxes = Some(v);
        Ok(())
    }

    /// Mailbox key: INBOX, an exact (case-insensitive) name, or a role: archive, trash, sent, junk/spam, drafts.
    fn mbox(&mut self, key: &str) -> Result<String, String> {
        let k = key.to_lowercase();
        if k == "inbox" { return Ok("INBOX".into()); }
        self.load_boxes()?;
        let boxes = self.boxes.as_ref().unwrap();
        if let Some(b) = boxes.iter().find(|b| b.0.to_lowercase() == k) { return Ok(b.0.clone()); }
        let attrs: &[&str] = match k.as_str() {
            "archive" => &["\\archive", "\\all"], "trash" => &["\\trash"], "sent" => &["\\sent"],
            "junk" | "spam" => &["\\junk"], "drafts" => &["\\drafts"], _ => &[],
        };
        for a in attrs { if let Some(b) = boxes.iter().find(|b| b.1.iter().any(|x| x == a)) { return Ok(b.0.clone()); } }
        Err(format!("mailbox '{key}' not found"))
    }

    fn select(&mut self, name: &str) -> Result<(), String> {
        if self.sel.as_deref() != Some(name) { self.run(&format!("SELECT {}", q(name)))?; self.sel = Some(name.to_string()); }
        Ok(())
    }
}

impl Drop for Imap {
    fn drop(&mut self) { let _ = self.run("LOGOUT"); }
}

fn text(s: &str) -> Result<String, String> {
    if s.is_ascii() { Ok(q(s)) } else { Err("IMAP search text must be ASCII".into()) }
}

impl Backend for Imap {
    fn query(&mut self, f: &Filter, limit: Option<usize>) -> Result<Vec<String>, String> {
        if f.uses_jmap_only() { return Err(NEEDS_JMAP.into()); }
        let m = self.mbox(f.mailbox.as_deref().unwrap_or("INBOX"))?;
        self.select(&m)?;
        let mut c: Vec<String> = vec![];
        match f.unread { Some(true) => c.push("UNSEEN".into()), Some(false) => c.push("SEEN".into()), None => {} }
        match f.flagged { Some(true) => c.push("FLAGGED".into()), Some(false) => c.push("UNFLAGGED".into()), None => {} }
        let day = |d: chrono::Duration| (Utc::now() - d).format("%d-%b-%Y").to_string();
        if let Some(o) = &f.older_than { c.push(format!("BEFORE {}", day(parse_dur(o)?))); }
        if let Some(n) = &f.newer_than { c.push(format!("SINCE {}", day(parse_dur(n)?))); }
        if let Some(v) = &f.from { c.push(format!("FROM {}", text(v)?)); }
        if let Some(v) = &f.to { c.push(format!("TO {}", text(v)?)); }
        if let Some(v) = &f.subject_contains { c.push(format!("SUBJECT {}", text(v)?)); }
        if c.is_empty() { c.push("ALL".into()); }
        let lines = self.run(&format!("UID SEARCH {}", c.join(" ")))?;
        let mut ids: Vec<String> = vec![];
        for l in lines { if let Some(r) = l.strip_prefix("* SEARCH") { ids.extend(r.split_whitespace().map(String::from)); } }
        if let Some(l) = limit { ids.truncate(l); }
        Ok(ids)
    }

    fn samples(&mut self, ids: &[String], n: usize) -> Vec<String> {
        let set = ids.iter().take(n).cloned().collect::<Vec<_>>().join(",");
        let lines = match self.run(&format!("UID FETCH {set} (BODY.PEEK[HEADER.FIELDS (FROM SUBJECT DATE)])")) {
            Ok(l) => l, Err(e) => return vec![format!("(sample fetch failed: {e})")],
        };
        lines.iter().filter(|l| l.contains("FETCH")).map(|l| {
            let get = |k: &str| l.lines().find(|x| x.to_lowercase().starts_with(k)).map(|x| x[k.len()..].trim().to_string()).unwrap_or_default();
            format!("{} | {} | {}", get("date:"), get("from:"), get("subject:"))
        }).collect()
    }

    fn apply(&mut self, f: &Filter, action: &Action, ids: &[String], chunk: usize) -> Result<usize, String> {
        let src = self.mbox(f.mailbox.as_deref().unwrap_or("INBOX"))?;
        self.select(&src)?;
        let kind = action.kind.as_str();
        let dst = match kind {
            "move" => Some(self.mbox(action.mailbox.as_deref().ok_or("move needs action.mailbox")?)?),
            "archive" => Some(self.mbox("archive")?),
            _ => None,
        };
        if dst.as_deref() == Some(src.as_str()) { return Ok(0); }
        let mut changed = 0;
        for c in ids.chunks(chunk.max(1)) {
            let set = c.join(",");
            match kind {
                "mark_read" => { self.run(&format!("UID STORE {set} +FLAGS.SILENT (\\Seen)"))?; }
                "mark_unread" => { self.run(&format!("UID STORE {set} -FLAGS.SILENT (\\Seen)"))?; }
                "flag" => { self.run(&format!("UID STORE {set} +FLAGS.SILENT (\\Flagged)"))?; }
                "unflag" => { self.run(&format!("UID STORE {set} -FLAGS.SILENT (\\Flagged)"))?; }
                "move" | "archive" => {
                    let d = q(dst.as_deref().unwrap());
                    if self.caps.contains(" MOVE") { self.run(&format!("UID MOVE {set} {d}"))?; }
                    else if self.caps.contains("UIDPLUS") {
                        self.run(&format!("UID COPY {set} {d}"))?;
                        self.run(&format!("UID STORE {set} +FLAGS.SILENT (\\Deleted)"))?;
                        self.run(&format!("UID EXPUNGE {set}"))?;
                    } else { return Err("server supports neither MOVE nor UIDPLUS".into()); }
                }
                "add_mailbox" | "remove_mailbox" | "add_keyword" | "remove_keyword" => return Err(NEEDS_JMAP.into()),
                k => return Err(format!("unknown action '{k}'")),
            }
            changed += c.len();
        }
        Ok(changed)
    }
}
