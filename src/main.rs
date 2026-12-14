//! mailbot: tiny JMAP (Fastmail) rule runner. Filters + actions in rules.toml, cron schedule per rule.
use chrono::{DateTime, Duration as CDur, Utc};
use chrono_tz::Tz;
use croner::Cron;
use serde::Deserialize;
use serde_json::{json, Value};
mod imap;
use std::collections::HashMap;
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HEARTBEAT: &str = "/run/mailbot/heartbeat";
const SESSION_URL: &str = "https://api.fastmail.com/jmap/session";
const USING: [&str; 2] = ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default = "default_tz")]
    timezone: String,
    #[serde(default = "default_chunk")]
    chunk_size: usize,
    #[serde(default, rename = "rule")]
    rules: Vec<Rule>,
}
fn default_tz() -> String { "America/Chicago".into() }
fn default_chunk() -> usize { 500 }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    name: String,
    schedule: String, // 5-field cron, evaluated in config timezone
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    limit: Option<usize>, // max emails touched per run
    #[serde(default)]
    filter: Filter,
    action: Action,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Filter {
    mailbox: Option<String>,      // id, role (inbox, archive...) or name
    unread: Option<bool>,         // true = unread only, false = read only
    flagged: Option<bool>,
    older_than: Option<String>,   // 30m, 12h, 7d, 2w
    newer_than: Option<String>,
    from: Option<String>,
    to: Option<String>,
    subject_contains: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Action {
    #[serde(rename = "type")]
    kind: String, // mark_read | mark_unread | flag | unflag | move | archive
    mailbox: Option<String>, // target for move
}

struct Jmap {
    api: String,
    account: String,
    token: String,
    max_set: usize,
    mailboxes: Option<Vec<(String, String, Option<String>)>>, // id, name, role
}

fn log(msg: &str) {
    let tz: Tz = "America/Chicago".parse().unwrap();
    println!("{} {}", Utc::now().with_timezone(&tz).format("%Y-%m-%d %H:%M:%S %Z"), msg);
}

fn parse_dur(s: &str) -> Result<CDur, String> {
    let s = s.trim();
    let (n, u) = s.split_at(s.len().saturating_sub(1));
    let n: i64 = n.parse().map_err(|_| format!("bad duration '{s}'"))?;
    match u {
        "m" => Ok(CDur::minutes(n)),
        "h" => Ok(CDur::hours(n)),
        "d" => Ok(CDur::days(n)),
        "w" => Ok(CDur::weeks(n)),
        _ => Err(format!("bad duration unit in '{s}' (use m/h/d/w)")),
    }
}

impl Jmap {
    fn connect(token: String) -> Result<Jmap, String> {
        let s: Value = ureq::get(&env("JMAP_SESSION_URL").unwrap_or_else(|| SESSION_URL.to_string()))
            .set("Authorization", &format!("Bearer {token}"))
            .timeout(Duration::from_secs(30))
            .call().map_err(|e| format!("session: {e}"))?
            .into_json().map_err(|e| format!("session json: {e}"))?;
        let account = s["primaryAccounts"]["urn:ietf:params:jmap:mail"].as_str().ok_or("no mail account")?.to_string();
        if s["accounts"][&account]["isReadOnly"].as_bool().unwrap_or(false) {
            return Err("token is read-only".into());
        }
        let api = s["apiUrl"].as_str().ok_or("no apiUrl")?.to_string();
        let max_set = s["capabilities"]["urn:ietf:params:jmap:core"]["maxObjectsInSet"].as_u64().unwrap_or(500) as usize;
        Ok(Jmap { api, account, token, max_set, mailboxes: None })
    }

    fn call(&self, calls: Value) -> Result<Vec<Value>, String> {
        let body = json!({ "using": USING, "methodCalls": calls });
        let r: Value = ureq::post(&self.api)
            .set("Authorization", &format!("Bearer {}", self.token))
            .timeout(Duration::from_secs(120))
            .send_json(body).map_err(|e| format!("jmap: {e}"))?
            .into_json().map_err(|e| format!("jmap json: {e}"))?;
        let resp = r["methodResponses"].as_array().ok_or("no methodResponses")?.clone();
        for m in &resp {
            if m[0] == "error" { return Err(format!("jmap error: {}", m[1])); }
        }
        Ok(resp)
    }

    fn mailbox_id(&mut self, key: &str) -> Result<String, String> {
        if self.mailboxes.is_none() {
            let r = self.call(json!([["Mailbox/get", {"accountId": self.account, "properties": ["name", "role"]}, "m"]]))?;
            let list = r[0][1]["list"].as_array().ok_or("Mailbox/get list")?;
            self.mailboxes = Some(list.iter().map(|m| (
                m["id"].as_str().unwrap_or("").to_string(),
                m["name"].as_str().unwrap_or("").to_string(),
                m["role"].as_str().map(|s| s.to_string()),
            )).collect());
        }
        let mbs = self.mailboxes.as_ref().unwrap();
        let k = key.to_lowercase();
        if let Some(m) = mbs.iter().find(|m| m.0 == key) { return Ok(m.0.clone()); }
        if let Some(m) = mbs.iter().find(|m| m.2.as_deref() == Some(k.as_str())) { return Ok(m.0.clone()); }
        if let Some(m) = mbs.iter().find(|m| m.1.to_lowercase() == k) { return Ok(m.0.clone()); }
        Err(format!("mailbox '{key}' not found"))
    }

    /// Returns (matching ids oldest first).
    fn jquery(&mut self, f: &Filter, limit: Option<usize>) -> Result<Vec<String>, String> {
        let mut conds: Vec<Value> = vec![];
        if let Some(m) = &f.mailbox { let id = self.mailbox_id(m)?; conds.push(json!({"inMailbox": id})); }
        match f.unread { Some(true) => conds.push(json!({"notKeyword": "$seen"})), Some(false) => conds.push(json!({"hasKeyword": "$seen"})), None => {} }
        match f.flagged { Some(true) => conds.push(json!({"hasKeyword": "$flagged"})), Some(false) => conds.push(json!({"notKeyword": "$flagged"})), None => {} }
        let fmt = |t: DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        if let Some(o) = &f.older_than { conds.push(json!({"before": fmt(Utc::now() - parse_dur(o)?)})); }
        if let Some(n) = &f.newer_than { conds.push(json!({"after": fmt(Utc::now() - parse_dur(n)?)})); }
        if let Some(v) = &f.from { conds.push(json!({"from": v})); }
        if let Some(v) = &f.to { conds.push(json!({"to": v})); }
        if let Some(v) = &f.subject_contains { conds.push(json!({"subject": v})); }
        let filter = json!({"operator": "AND", "conditions": conds});
        let mut ids: Vec<String> = vec![];
        let page = 500usize;
        loop {
            let want = match limit { Some(l) => (l - ids.len()).min(page), None => page };
            if want == 0 { break; }
            let r = self.call(json!([["Email/query", {
                "accountId": self.account, "filter": filter,
                "sort": [{"property": "receivedAt", "isAscending": true}],
                "position": ids.len(), "limit": want
            }, "q"]]))?;
            let got: Vec<String> = r[0][1]["ids"].as_array().ok_or("query ids")?
                .iter().filter_map(|v| v.as_str().map(String::from)).collect();
            let n = got.len();
            ids.extend(got);
            if n < want { break; }
        }
        Ok(ids)
    }

    fn set_chunks(&self, ids: &[String], patch: &Value, chunk: usize) -> Result<usize, String> {
        let mut changed = 0;
        for c in ids.chunks(chunk.min(self.max_set).max(1)) {
            let mut upd = serde_json::Map::new();
            for id in c { upd.insert(id.clone(), patch.clone()); }
            let r = self.call(json!([["Email/set", {"accountId": self.account, "update": upd}, "s"]]))?;
            changed += r[0][1]["updated"].as_object().map(|o| o.len()).unwrap_or(0);
            if let Some(nu) = r[0][1]["notUpdated"].as_object() {
                if !nu.is_empty() { log(&format!("warn: {} emails not updated (first: {})", nu.len(), nu.values().next().unwrap())); }
            }
        }
        Ok(changed)
    }
}

struct Outcome { matched: usize, changed: usize, samples: Vec<String> }

/// A mail provider: find matching message ids, optionally describe a few, apply a rule's action.
trait Backend {
    fn query(&mut self, f: &Filter, limit: Option<usize>) -> Result<Vec<String>, String>;
    fn samples(&mut self, ids: &[String], n: usize) -> Vec<String>;
    fn apply(&mut self, rule: &Rule, ids: &[String], chunk: usize) -> Result<usize, String>;
}

impl Backend for Jmap {
    fn query(&mut self, f: &Filter, limit: Option<usize>) -> Result<Vec<String>, String> { self.jquery(f, limit) }
    fn samples(&mut self, ids: &[String], n: usize) -> Vec<String> {
        let want: Vec<&String> = ids.iter().take(n).collect();
        let r = match self.call(json!([["Email/get", {"accountId": self.account, "ids": want, "properties": ["subject", "receivedAt", "from"]}, "g"]])) {
            Ok(r) => r, Err(e) => return vec![format!("(sample fetch failed: {e})")],
        };
        r[0][1]["list"].as_array().map(|l| l.iter().map(|m| {
            let from = m["from"][0]["email"].as_str().unwrap_or("?");
            format!("{} | {} | {}", m["receivedAt"].as_str().unwrap_or("?").get(..10).unwrap_or("?"), from, m["subject"].as_str().unwrap_or(""))
        }).collect()).unwrap_or_default()
    }
    fn apply(&mut self, rule: &Rule, ids: &[String], chunk: usize) -> Result<usize, String> {
        let patch = match rule.action.kind.as_str() {
            "mark_read" => json!({"keywords/$seen": true}),
            "mark_unread" => json!({"keywords/$seen": null}),
            "flag" => json!({"keywords/$flagged": true}),
            "unflag" => json!({"keywords/$flagged": null}),
            "move" | "archive" => {
                let target = if rule.action.kind == "archive" { "archive".to_string() } else {
                    rule.action.mailbox.clone().ok_or("move needs action.mailbox")? };
                let dst = self.mailbox_id(&target)?;
                let mut p = serde_json::Map::new();
                if let Some(src) = &rule.filter.mailbox {
                    let s = self.mailbox_id(src)?;
                    if s != dst { p.insert(format!("mailboxIds/{s}"), Value::Null); }
                    p.insert(format!("mailboxIds/{dst}"), Value::Bool(true));
                } else {
                    p.insert("mailboxIds".into(), json!({ dst: true }));
                }
                Value::Object(p)
            }
            k => return Err(format!("unknown action '{k}'")),
        };
        self.set_chunks(ids, &patch, chunk)
    }
}

fn run_rule(j: &mut dyn Backend, rule: &Rule, chunk: usize, force_dry: bool, want_samples: bool) -> Result<Outcome, String> {
    let ids = j.query(&rule.filter, rule.limit)?;
    let matched = ids.len();
    let dry = rule.dry_run || force_dry;
    if dry || matched == 0 {
        let samples = if dry && want_samples && matched > 0 { j.samples(&ids, 5) } else { vec![] };
        return Ok(Outcome { matched, changed: 0, samples });
    }
    let changed = j.apply(rule, &ids, chunk)?;
    Ok(Outcome { matched, changed, samples: vec![] })
}

fn env(k: &str) -> Option<String> { std::env::var(k).ok().filter(|v| !v.is_empty()) }

fn imap_preset(p: &str) -> Option<&'static str> {
    match p { "gmail" => Some("imap.gmail.com"), "yahoo" => Some("imap.mail.yahoo.com"), "icloud" => Some("imap.mail.me.com"),
        "outlook" | "hotmail" => Some("outlook.office365.com"), "fastmail-imap" => Some("imap.fastmail.com"), _ => None }
}

/// Checks the environment for the selected PROVIDER (no network).
fn env_check() -> Result<(), String> {
    let p = env("PROVIDER").unwrap_or_else(|| "fastmail".into()).to_lowercase();
    match p.as_str() {
        "fastmail" | "jmap" => env("FASTMAIL_API_TOKEN").or_else(|| env("JMAP_TOKEN")).map(|_| ()).ok_or("FASTMAIL_API_TOKEN not set".into()),
        "imap" | "gmail" | "yahoo" | "icloud" | "outlook" | "hotmail" | "fastmail-imap" => {
            if env("IMAP_HOST").is_none() && imap_preset(&p).is_none() { return Err("IMAP_HOST not set".into()); }
            for k in ["IMAP_USER", "IMAP_PASSWORD"] { if env(k).is_none() { return Err(format!("{k} not set")); } }
            Ok(())
        }
        o => Err(format!("unknown PROVIDER '{o}' (fastmail, imap, gmail, yahoo, icloud, outlook)")),
    }
}

fn connect_backend() -> Result<Box<dyn Backend>, String> {
    env_check()?;
    let p = env("PROVIDER").unwrap_or_else(|| "fastmail".into()).to_lowercase();
    if matches!(p.as_str(), "fastmail" | "jmap") {
        let t = env("FASTMAIL_API_TOKEN").or_else(|| env("JMAP_TOKEN")).unwrap();
        return Ok(Box::new(Jmap::connect(t)?));
    }
    let host = env("IMAP_HOST").or_else(|| imap_preset(&p).map(String::from)).unwrap();
    let port: u16 = env("IMAP_PORT").and_then(|v| v.parse().ok()).unwrap_or(993);
    Ok(Box::new(imap::Imap::connect(&host, port, &env("IMAP_USER").unwrap(), &env("IMAP_PASSWORD").unwrap())?))
}

struct RunRes { name: String, action: String, matched: usize, changed: usize, dry: bool, error: Option<String> }

/// Runs the given saved rules (all enabled, or just the one named). Serialized by RUN_LOCK so UI and scheduler never overlap.
fn execute(cfg: &Config, only: Option<&str>, force_dry: bool) -> Vec<RunRes> {
    let _g = RUN_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut out = vec![];
    let mut j = match connect_backend() { Ok(j) => j, Err(e) => { log(&format!("error: {e}")); return out; } };
    for r in cfg.rules.iter().filter(|r| r.enabled != Some(false) && only.map_or(true, |o| o == r.name)) {
        let t = std::time::Instant::now();
        let dry = r.dry_run || force_dry;
        let mut res = RunRes { name: r.name.clone(), action: r.action.kind.clone(), matched: 0, changed: 0, dry, error: None };
        match run_rule(&mut *j, r, cfg.chunk_size, force_dry, false) {
            Ok(o) => { res.matched = o.matched; res.changed = o.changed;
                log(&format!("run rule={} action={} matched={} changed={} dry_run={} ms={}", r.name, r.action.kind, o.matched, o.changed, dry, t.elapsed().as_millis())); }
            Err(e) => { log(&format!("run rule={} error: {e}", r.name)); res.error = Some(e); }
        }
        out.push(res);
    }
    out
}

const KINDS: [&str; 6] = ["mark_read", "mark_unread", "flag", "unflag", "move", "archive"];

fn parse(text: &str) -> Result<(Config, Tz), String> {
    let cfg: Config = toml::from_str(text).map_err(|e| e.to_string())?;
    let tz: Tz = cfg.timezone.parse().map_err(|_| format!("bad timezone {}", cfg.timezone))?;
    let mut seen = std::collections::HashSet::new();
    for r in &cfg.rules {
        if !seen.insert(r.name.clone()) { return Err(format!("duplicate rule name '{}'", r.name)); }
        Cron::new(&r.schedule).parse().map_err(|e| format!("rule {}: bad schedule: {e}", r.name))?;
        if !KINDS.contains(&r.action.kind.as_str()) { return Err(format!("rule {}: unknown action type '{}' (use {})", r.name, r.action.kind, KINDS.join("|"))); }
        if r.action.kind == "move" && r.action.mailbox.is_none() { return Err(format!("rule {}: move needs action.mailbox", r.name)); }
        for d in [&r.filter.older_than, &r.filter.newer_than].into_iter().flatten() {
            parse_dur(d).map_err(|e| format!("rule {}: {e}", r.name))?;
        }
    }
    Ok((cfg, tz))
}

fn load(path: &str) -> Result<(Config, Tz), String> {
    let s = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
    parse(&s).map_err(|e| format!("{path}: {e}"))
}

fn next_after(r: &Rule, tz: Tz) -> DateTime<Utc> {
    Cron::new(&r.schedule).parse().unwrap().find_next_occurrence(&Utc::now().with_timezone(&tz), false).unwrap().with_timezone(&Utc)
}
fn fmt_t(t: DateTime<Utc>, tz: Tz) -> String { t.with_timezone(&tz).format("%Y-%m-%d %H:%M %Z").to_string() }

fn beat() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let _ = std::fs::write(HEARTBEAT, now.to_string());
}

fn health() -> i32 {
    let t: u64 = std::fs::read_to_string(HEARTBEAT).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if now.saturating_sub(t) < 120 { 0 } else { 1 }
}

// ---------- web UI ----------
static SAVE_LOCK: Mutex<()> = Mutex::new(());
static RUN_LOCK: Mutex<()> = Mutex::new(());
const UI_HTML: &str = include_str!("ui.html");

fn reply(req: tiny_http::Request, code: u16, ctype: &str, body: String) {
    let h = tiny_http::Header::from_bytes("Content-Type", ctype).unwrap();
    let _ = req.respond(tiny_http::Response::from_string(body).with_status_code(code).with_header(h));
}
fn jerr(req: tiny_http::Request, e: String) { reply(req, 200, "application/json", json!({"ok": false, "error": e}).to_string()); }

fn handle(mut req: tiny_http::Request, path: &str) {
    let method = req.method().as_str().to_string();
    let full = req.url().to_string();
    let url = full.split('?').next().unwrap_or("/").to_string();
    let qrule: Option<String> = full.split_once('?').and_then(|(_, q)| q.split('&').find_map(|kv| kv.strip_prefix("rule=").map(|v| pct_decode(v))));
    let mut body = String::new();
    if method == "POST" { let _ = req.as_reader().take(262_144).read_to_string(&mut body); }
    match (method.as_str(), url.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => reply(req, 200, "text/html; charset=utf-8", UI_HTML.to_string()),
        ("GET", "/rules") => reply(req, 200, "text/plain; charset=utf-8", std::fs::read_to_string(path).unwrap_or_default()),
        ("POST", "/validate") => match parse(&body) {
            Err(e) => jerr(req, e),
            Ok((cfg, tz)) => {
                let rules: Vec<Value> = cfg.rules.iter().map(|r| json!({"name": r.name, "action": r.action.kind,
                    "next": if r.enabled == Some(false) { "disabled".to_string() } else { format!("{}{}", fmt_t(next_after(r, tz), tz), if r.dry_run { " (dry_run)" } else { "" }) }})).collect();
                reply(req, 200, "application/json", json!({"ok": true, "message": format!("valid: {} rules", cfg.rules.len()), "rules": rules}).to_string());
            }
        },
        ("POST", "/dryrun") => match parse(&body) {
            Err(e) => jerr(req, e),
            Ok((cfg, _)) => match connect_backend() {
                Err(e) => jerr(req, e),
                Ok(mut j) => {
                    let mut out = vec![];
                    for r in &cfg.rules {
                        if r.enabled == Some(false) { out.push(json!({"name": r.name, "action": r.action.kind, "note": "disabled"})); continue; }
                        match run_rule(&mut *j, r, cfg.chunk_size, true, true) {
                            Ok(o) => out.push(json!({"name": r.name, "action": r.action.kind, "matched": o.matched, "samples": o.samples})),
                            Err(e) => out.push(json!({"name": r.name, "action": r.action.kind, "note": format!("error: {e}")})),
                        }
                    }
                    log("ui: dry run executed (nothing changed)");
                    reply(req, 200, "application/json", json!({"ok": true, "message": "dry run (nothing changed)", "rules": out}).to_string());
                }
            },
        },
        ("POST", "/run") => match load(path) {
            Err(e) => jerr(req, e),
            Ok((cfg, _)) => {
                if let Some(n) = &qrule {
                    if !cfg.rules.iter().any(|r| &r.name == n && r.enabled != Some(false)) { jerr(req, format!("no enabled saved rule named '{n}'")); return; }
                }
                log(&format!("ui: run now ({})", qrule.as_deref().unwrap_or("all rules")));
                let res = execute(&cfg, qrule.as_deref(), false);
                let rules: Vec<Value> = res.iter().map(|r| json!({"name": r.name, "action": r.action, "matched": r.matched, "changed": r.changed,
                    "note": r.error.as_ref().map(|e| format!("error: {e}")).unwrap_or_else(|| if r.dry { "dry_run: nothing changed".into() } else { String::new() })})).collect();
                reply(req, 200, "application/json", json!({"ok": true, "message": "run finished", "rules": rules, "run": true}).to_string());
            }
        },
        ("POST", "/save") => match parse(&body) {
            Err(e) => jerr(req, format!("not saved: {e}")),
            Ok((cfg, _)) => {
                let _g = SAVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
                let res = (|| -> std::io::Result<()> {
                    if std::path::Path::new(path).exists() { std::fs::copy(path, format!("{path}.bak"))?; }
                    let tmp = format!("{path}.tmp");
                    std::fs::write(&tmp, body.as_bytes())?;
                    std::fs::rename(&tmp, path)
                })();
                match res {
                    Ok(()) => { log(&format!("ui: rules saved ({} rules)", cfg.rules.len()));
                        reply(req, 200, "application/json", json!({"ok": true, "message": format!("saved {} rules; previous kept as rules.toml.bak; active within ~10 s", cfg.rules.len())}).to_string()) }
                    Err(e) => jerr(req, format!("write failed: {e}")),
                }
            }
        },
        _ => reply(req, 404, "text/plain", "not found".into()),
    }
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes(); let mut out = vec![]; let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() { if let Ok(v) = u8::from_str_radix(&s[i+1..i+3], 16) { out.push(v); i += 3; continue; } }
        out.push(if b[i] == b'+' { b' ' } else { b[i] }); i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn serve(port: u16, path: String) {
    let server = match tiny_http::Server::http(("0.0.0.0", port)) { Ok(s) => s, Err(e) => { log(&format!("ui: cannot bind {port}: {e}")); return; } };
    log(&format!("ui: listening on :{port}"));
    for req in server.incoming_requests() {
        let p = path.clone();
        std::thread::spawn(move || handle(req, &p));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--health") { std::process::exit(health()); }
    let val = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned();
    let path = val("--config").or_else(|| std::env::var("MAILBOT_CONFIG").ok()).unwrap_or("/config/rules.toml".into());
    let once = args.iter().any(|a| a == "--once");
    let force_dry = args.iter().any(|a| a == "--dry-run");
    let only = val("--rule");
    if let Err(e) = env_check() { eprintln!("{e}"); std::process::exit(2); }

    if once {
        match load(&path) { Ok((cfg, _)) => { execute(&cfg, only.as_deref(), force_dry); }, Err(e) => { eprintln!("{e}"); std::process::exit(2); } }
        return;
    }

    // daemon: an invalid file at startup keeps the UI up so it can be fixed there
    let (mut cfg, mut tz) = match load(&path) {
        Ok(x) => x,
        Err(e) => { log(&format!("config invalid at startup, running with no rules: {e}"));
            (Config { timezone: default_tz(), chunk_size: default_chunk(), rules: vec![] }, chrono_tz::America::Chicago) }
    };
    let port: u16 = std::env::var("MAILBOT_UI_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8946);
    if port != 0 { let p = path.clone(); std::thread::spawn(move || serve(port, p)); }

    log(&format!("mailbot {} started: {} rules, tz {}", env!("CARGO_PKG_VERSION"), cfg.rules.len(), cfg.timezone));
    let mut next: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    let reload = |cfg: &mut Config, tz: &mut Tz, mtime: &mut Option<SystemTime>, force: bool| {
        let m = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if force || m != *mtime {
            *mtime = m;
            match load(&path) {
                Ok((c, t)) => { *cfg = c; *tz = t; log(&format!("config reloaded: {} rules", cfg.rules.len())); }
                Err(e) => log(&format!("config reload failed, keeping last good rules: {e}")),
            }
        }
    };
    loop {
        beat();
        reload(&mut cfg, &mut tz, &mut mtime, false);
        let now = Utc::now();
        let names: Vec<String> = cfg.rules.iter().filter(|r| r.enabled != Some(false)).map(|r| r.name.clone()).collect();
        for name in names {
            let Some(r) = cfg.rules.iter().find(|r| r.name == name) else { continue };
            let key = format!("{}|{}|{}", r.name, r.schedule, cfg.timezone);
            let due = match next.get(&key) {
                Some(t) => *t,
                None => {
                    let t = next_after(r, tz);
                    log(&format!("next run rule={} at {}", r.name, fmt_t(t, tz)));
                    next.insert(key.clone(), t);
                    t
                }
            };
            if now >= due {
                reload(&mut cfg, &mut tz, &mut mtime, true); // always use the freshest rules for a run
                if let Some(r) = cfg.rules.iter().find(|r| r.name == name && r.enabled != Some(false)) {
                    execute(&cfg, Some(&r.name), force_dry);
                    let t = next_after(r, tz);
                    log(&format!("next run rule={} at {}", r.name, fmt_t(t, tz)));
                    next.insert(format!("{}|{}|{}", r.name, r.schedule, cfg.timezone), t);
                }
                next.remove(&key);
                beat();
            }
        }
        std::thread::sleep(Duration::from_secs(10));
    }
}
