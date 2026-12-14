//! mailbot: tiny JMAP (Fastmail) rule runner. Filters + actions in rules.toml, cron schedule per rule.
//! Rules can also run per-email steps (extract, remember, lookup, when, actions); see steps.rs.
use chrono::{DateTime, Duration as CDur, Utc};
use chrono_tz::Tz;
use croner::Cron;
use serde::Deserialize;
use serde_json::{json, Value};
mod imap;
mod state;
mod steps;
use state::Stores;
use std::collections::HashMap;
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HEARTBEAT: &str = "/run/mailbot/heartbeat";
const SESSION_URL: &str = "https://api.fastmail.com/jmap/session";
const USING: [&str; 2] = ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"];
const SUBMISSION: &str = "urn:ietf:params:jmap:submission";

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
    #[serde(default)]
    action: Option<Action>,
    #[serde(default)]
    actions: Vec<Action>,       // several actions, applied in order to every match
    #[serde(default)]
    once: bool,                 // handle each email only once (remembered in state/_seen-<rule>.json)
    #[serde(default, rename = "step")]
    steps: Vec<steps::Step>,    // per-email steps instead of action(s)
}

impl Rule {
    fn all_actions(&self) -> Vec<Action> { self.action.iter().cloned().chain(self.actions.iter().cloned()).collect() }
    /// Short description for logs and the UI.
    fn label(&self) -> String {
        if !self.steps.is_empty() { return format!("{} steps", self.steps.len()); }
        self.all_actions().iter().map(|a| a.kind.clone()).collect::<Vec<_>>().join("+")
    }
    fn seen_store(&self) -> String {
        let n: String = self.name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).take(50).collect();
        format!("_seen-{n}")
    }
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
    #[serde(default)]
    from_any: Vec<String>,        // any of these senders (OR)
    #[serde(default)]
    to_any: Vec<String>,          // any of these recipients (OR; To/Cc/Bcc)
    #[serde(default)]
    subject_any: Vec<String>,     // subject contains any of these (OR)
    body_contains: Option<String>,
    has_keyword: Option<String>,
    not_keyword: Option<String>,
    received_after: Option<String>,  // "2026-12-13" (midnight in the config timezone) or RFC 3339
    received_before: Option<String>,
}

impl Filter {
    fn uses_jmap_only(&self) -> bool {
        !self.from_any.is_empty() || !self.to_any.is_empty() || !self.subject_any.is_empty()
            || self.body_contains.is_some() || self.has_keyword.is_some() || self.not_keyword.is_some()
            || self.received_after.is_some() || self.received_before.is_some()
    }
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Action {
    #[serde(rename = "type")]
    pub kind: String, // mark_read | mark_unread | flag | unflag | move | archive | add_mailbox | remove_mailbox | add_keyword | remove_keyword
    pub mailbox: Option<String>, // target for move / add_mailbox / remove_mailbox; a path like "Amazon/{who}" in steps
    pub keyword: Option<String>, // for add_keyword / remove_keyword
    #[serde(default)]
    pub create: bool,            // move / add_mailbox in steps: create missing folders in the path
    pub to: Option<String>,      // forward: address(es) or a template like "{fwd}"
    pub from: Option<String>,    // forward: one of your Fastmail sending identities
    pub except: Option<String>,  // forward: addresses to leave out, e.g. "{already}" (already sent by another filter)
}

struct Jmap {
    api: String,
    account: String,
    token: String,
    max_set: usize,
    mailboxes: Option<Vec<Mb>>,
    identities: Option<Vec<(String, String)>>, // id, email
    submit_ok: bool,                           // token has the email submission scope
}

#[derive(Clone)]
struct Mb { id: String, name: String, role: Option<String>, parent: Option<String> }

/// The config timezone, for date-only filters.
static CFG_TZ: Mutex<Option<Tz>> = Mutex::new(None);

/// "2026-12-13" (midnight in the config timezone) or a full RFC 3339 time.
fn parse_when(s: &str) -> Result<DateTime<Utc>, String> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s.trim()) { return Ok(t.with_timezone(&Utc)); }
    let d = chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").map_err(|_| format!("bad date '{s}' (use 2026-12-13 or 2026-12-13T08:00:00-06:00)"))?;
    let tz = CFG_TZ.lock().ok().and_then(|g| *g).unwrap_or(chrono_tz::America::Chicago);
    use chrono::TimeZone;
    tz.from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap()).earliest().map(|t| t.with_timezone(&Utc)).ok_or(format!("bad date '{s}'"))
}

fn log(msg: &str) {
    let tz: Tz = "America/Chicago".parse().unwrap();
    println!("{} {}", Utc::now().with_timezone(&tz).format("%Y-%m-%d %H:%M:%S %Z"), msg);
}

pub fn parse_dur(s: &str) -> Result<CDur, String> {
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
        let submit_ok = s["accounts"][&account]["accountCapabilities"].get(SUBMISSION).is_some();
        Ok(Jmap { api, account, token, max_set, mailboxes: None, identities: None, submit_ok })
    }

    fn call(&self, calls: Value) -> Result<Vec<Value>, String> { self.call_using(calls, &USING) }

    fn call_using(&self, calls: Value, using: &[&str]) -> Result<Vec<Value>, String> {
        let body = json!({ "using": using, "methodCalls": calls });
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

    fn load_mailboxes(&mut self) -> Result<(), String> {
        let r = self.call(json!([["Mailbox/get", {"accountId": self.account, "properties": ["name", "role", "parentId"]}, "m"]]))?;
        let list = r[0][1]["list"].as_array().ok_or("Mailbox/get list")?;
        self.mailboxes = Some(list.iter().map(|m| Mb {
            id: m["id"].as_str().unwrap_or("").to_string(),
            name: m["name"].as_str().unwrap_or("").to_string(),
            role: m["role"].as_str().map(|s| s.to_string()),
            parent: m["parentId"].as_str().map(|s| s.to_string()),
        }).collect());
        Ok(())
    }

    /// One mailbox by id, role or name (a name must be unique).
    fn mailbox_id(&mut self, key: &str) -> Result<String, String> {
        if self.mailboxes.is_none() { self.load_mailboxes()?; }
        let mbs = self.mailboxes.as_ref().unwrap();
        let k = key.to_lowercase();
        if let Some(m) = mbs.iter().find(|m| m.id == key) { return Ok(m.id.clone()); }
        if let Some(m) = mbs.iter().find(|m| m.role.as_deref() == Some(k.as_str())) { return Ok(m.id.clone()); }
        let named: Vec<&Mb> = mbs.iter().filter(|m| m.name.to_lowercase() == k).collect();
        match named.len() {
            1 => Ok(named[0].id.clone()),
            0 => Err(format!("mailbox '{key}' not found")),
            n => Err(format!("mailbox name '{key}' matches {n} folders; use its id or a path like Parent/{key}")),
        }
    }

    /// A path "A/B/C": A by id, role or name, then each child by name under the one before.
    /// With create, missing parts are made (in a dry run they are only named, never made).
    fn mailbox_path(&mut self, key: &str, create: bool, dry: bool) -> Result<String, String> {
        let parts: Vec<&str> = key.split('/').map(|p| p.trim()).filter(|p| !p.is_empty()).collect();
        if parts.is_empty() { return Err("empty mailbox".into()); }
        if parts.len() == 1 && !create { return self.mailbox_id(parts[0]); }
        if self.mailboxes.is_none() { self.load_mailboxes()?; }
        let mut parent: Option<String> = None;
        for (i, part) in parts.iter().enumerate() {
            let found = if i == 0 {
                match self.mailbox_id(part) { Ok(id) => Some(id), Err(e) if e.contains("not found") => None, Err(e) => return Err(e) }
            } else {
                let p = parent.clone();
                self.mailboxes.as_ref().unwrap().iter()
                    .find(|m| m.parent == p && m.name.eq_ignore_ascii_case(part)).map(|m| m.id.clone())
            };
            parent = Some(match found {
                Some(id) => id,
                None if !create => return Err(format!("mailbox '{}' not found (add create = true to make it)", parts[..=i].join("/"))),
                None if dry || parent.as_deref().map_or(false, |p| p.starts_with("new:")) => format!("new:{}", parts[..=i].join("/")),
                None => {
                    let r = self.call(json!([["Mailbox/set", {"accountId": self.account,
                        "create": {"c": {"name": part, "parentId": parent}}}, "c"]]))?;
                    let id = r[0][1]["created"]["c"]["id"].as_str()
                        .ok_or_else(|| format!("could not create mailbox '{}': {}", parts[..=i].join("/"), r[0][1]["notCreated"]))?.to_string();
                    log(&format!("created mailbox {}", parts[..=i].join("/")));
                    self.mailboxes.as_mut().unwrap().push(Mb { id: id.clone(), name: part.to_string(), role: None, parent: parent.clone() });
                    id
                }
            });
        }
        Ok(parent.unwrap())
    }

    /// Sends a copy of one email to `to` from one of the account's identities: a new message
    /// "Fwd: subject" with a short note and the original body, saved to Sent.
    fn forward(&mut self, email_id: &str, to: &str, from: &str) -> Result<(), String> {
        if !self.submit_ok { return Err("forward: the Fastmail API token can't send mail (give it the Email submission permission)".into()); }
        if self.identities.is_none() {
            let r = self.call_using(json!([["Identity/get", {"accountId": self.account}, "i"]]), &[USING[0], USING[1], SUBMISSION])?;
            self.identities = Some(r[0][1]["list"].as_array().cloned().unwrap_or_default().iter()
                .map(|i| (i["id"].as_str().unwrap_or("").to_string(), i["email"].as_str().unwrap_or("").to_lowercase())).collect());
        }
        let f = from.to_lowercase();
        let ids = self.identities.as_ref().unwrap();
        let ident = ids.iter().find(|i| i.1 == f)
            .or_else(|| f.split_once('@').and_then(|(_, d)| ids.iter().find(|i| i.1 == format!("*@{d}"))))
            .ok_or_else(|| format!("forward: '{from}' is not one of your sending addresses ({})", ids.iter().map(|i| i.1.as_str()).collect::<Vec<_>>().join(", ")))?
            .0.clone();
        let drafts = self.mailbox_id("drafts")?;
        let sent = self.mailbox_id("sent").ok();
        let r = self.call(json!([["Email/get", {"accountId": self.account, "ids": [email_id],
            "properties": ["subject", "from", "to", "receivedAt", "textBody", "htmlBody", "bodyValues"],
            "fetchAllBodyValues": true, "maxBodyValueBytes": 1048576}, "g"]]))?;
        let m = r[0][1]["list"][0].clone();
        if m.is_null() { return Err(format!("forward: email {email_id} not found")); }
        let part = |key: &str| -> Option<(String, String)> {
            let p = m[key].as_array()?.iter().find(|p| p["type"].as_str().map_or(false, |t| t.starts_with("text/")))?.clone();
            let v = &m["bodyValues"][p["partId"].as_str()?];
            if v["isTruncated"].as_bool().unwrap_or(false) { return None; }
            Some((p["type"].as_str()?.to_lowercase(), v["value"].as_str()?.to_string()))
        };
        let esc = |t: &str| t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let ofrom = m["from"][0]["email"].as_str().unwrap_or("?").to_string();
        let oto = m["to"].as_array().map(|a| a.iter().filter_map(|x| x["email"].as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
        let subj = m["subject"].as_str().unwrap_or("").to_string();
        let date = m["receivedAt"].as_str().unwrap_or("").to_string();
        let note = format!("---------- Forwarded message ----------\nFrom: {ofrom}\nDate: {date}\nSubject: {subj}\nTo: {oto}\n\n");
        let text = part("textBody").filter(|p| p.0 == "text/plain").map(|p| p.1)
            .or_else(|| part("htmlBody").map(|p| steps::html_to_text(&p.1))).unwrap_or_default();
        let html = part("htmlBody").filter(|p| p.0 == "text/html").map(|p| p.1)
            .unwrap_or_else(|| format!("<pre>{}</pre>", esc(&text)));
        let html = format!("<div style=\"font-family:sans-serif;font-size:13px;color:#555\">{}</div><hr>{html}", esc(&note).replace('\n', "<br>"));
        let mut mbx = serde_json::Map::new(); mbx.insert(drafts.clone(), Value::Bool(true));
        let create = json!({"accountId": self.account, "create": {"d": {
            "mailboxIds": mbx, "keywords": {"$draft": true, "$seen": true},
            "from": [{"email": from}], "to": [{"email": to}],
            "subject": format!("Fwd: {subj}"),
            "bodyStructure": {"type": "multipart/alternative", "subParts": [
                {"partId": "t", "type": "text/plain"}, {"partId": "h", "type": "text/html"}]},
            "bodyValues": {"t": {"value": format!("{note}{text}")}, "h": {"value": html}}
        }}});
        let mut on_ok = serde_json::Map::new();
        let mut upd = serde_json::Map::new();
        upd.insert("keywords/$draft".into(), Value::Null);
        upd.insert(format!("mailboxIds/{drafts}"), Value::Null);
        if let Some(s) = &sent { upd.insert(format!("mailboxIds/{s}"), Value::Bool(true)); }
        on_ok.insert("#s".into(), Value::Object(upd));
        let sub = json!({"accountId": self.account,
            "create": {"s": {"identityId": ident, "emailId": "#d", "envelope": {"mailFrom": {"email": from}, "rcptTo": [{"email": to}]}}},
            "onSuccessUpdateEmail": on_ok});
        let r = self.call_using(json!([["Email/set", create, "e"], ["EmailSubmission/set", sub, "s"]]), &[USING[0], USING[1], SUBMISSION])?;
        if r[0][1]["created"]["d"].is_null() { return Err(format!("forward: draft not created: {}", r[0][1]["notCreated"])); }
        if r[1][1]["created"]["s"].is_null() {
            let did = r[0][1]["created"]["d"]["id"].as_str().unwrap_or("").to_string();
            let _ = self.call(json!([["Email/set", {"accountId": self.account, "destroy": [did]}, "x"]]));
            return Err(format!("forward to {to}: not sent: {}", r[1][1]["notCreated"]));
        }
        Ok(())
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
        let any = |key: &str, vals: &[String]| json!({"operator": "OR", "conditions": vals.iter().map(|v| json!({ key: v })).collect::<Vec<_>>()});
        if !f.from_any.is_empty() { conds.push(any("from", &f.from_any)); }
        if !f.to_any.is_empty() { conds.push(any("to", &f.to_any)); }
        if !f.subject_any.is_empty() { conds.push(any("subject", &f.subject_any)); }
        if let Some(v) = &f.body_contains { conds.push(json!({"body": v})); }
        if let Some(v) = &f.has_keyword { conds.push(json!({"hasKeyword": v.to_lowercase()})); }
        if let Some(v) = &f.not_keyword { conds.push(json!({"notKeyword": v.to_lowercase()})); }
        if let Some(v) = &f.received_after { conds.push(json!({"after": fmt(parse_when(v)?)})); }
        if let Some(v) = &f.received_before { conds.push(json!({"before": fmt(parse_when(v)?)})); }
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
        let pairs: Vec<(String, Value)> = ids.iter().map(|id| (id.clone(), patch.clone())).collect();
        self.set_each(&pairs, chunk)
    }

    fn set_each(&self, pairs: &[(String, Value)], chunk: usize) -> Result<usize, String> {
        let mut changed = 0;
        for c in pairs.chunks(chunk.min(self.max_set).max(1)) {
            let mut upd = serde_json::Map::new();
            for (id, p) in c { upd.insert(id.clone(), p.clone()); }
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
/// One email as the steps see it.
struct Msg { id: String, date: String, from: String, subject: String, vars: steps::Vars }

trait Backend {
    fn query(&mut self, f: &Filter, limit: Option<usize>) -> Result<Vec<String>, String>;
    fn samples(&mut self, ids: &[String], n: usize) -> Vec<String>;
    fn apply(&mut self, f: &Filter, action: &Action, ids: &[String], chunk: usize) -> Result<usize, String>;
    /// For steps: read emails with their text, resolve mailbox names, write per-email changes.
    fn fetch(&mut self, _ids: &[String], _headers: &[String]) -> Result<Vec<Msg>, String> { Err(NEEDS_JMAP.into()) }
    fn mailbox(&mut self, _key: &str, _create: bool, _dry: bool) -> Result<String, String> { Err(NEEDS_JMAP.into()) }
    fn set_each(&mut self, _pairs: &[(String, Value)], _chunk: usize) -> Result<usize, String> { Err(NEEDS_JMAP.into()) }
    fn forward(&mut self, _id: &str, _to: &str, _from: &str) -> Result<(), String> { Err(NEEDS_JMAP.into()) }
}
const NEEDS_JMAP: &str = "steps and the newer filters/actions need the Fastmail (JMAP) provider";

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
    fn fetch(&mut self, ids: &[String], headers: &[String]) -> Result<Vec<Msg>, String> {
        let mut out = vec![];
        let mut props: Vec<String> = ["subject", "from", "to", "cc", "receivedAt", "textBody", "bodyValues"].iter().map(|x| x.to_string()).collect();
        for h in headers { props.push(format!("header:{h}:asText:all")); }
        for c in ids.chunks(20) {
            let r = self.call(json!([["Email/get", {"accountId": self.account, "ids": c,
                "properties": props,
                "fetchTextBodyValues": true, "maxBodyValueBytes": 262144}, "g"]]))?;
            for m in r[0][1]["list"].as_array().ok_or("Email/get list")? {
                let mut body = String::new();
                for part in m["textBody"].as_array().cloned().unwrap_or_default() {
                    let pid = part["partId"].as_str().unwrap_or("");
                    let v = m["bodyValues"][pid]["value"].as_str().unwrap_or("");
                    let t = if part["type"].as_str().unwrap_or("").eq_ignore_ascii_case("text/html") { steps::html_to_text(v) } else { v.to_string() };
                    if !body.is_empty() { body.push('\n'); }
                    body.push_str(&t);
                }
                let addrs = |k: &str| m[k].as_array().map(|a| a.iter().filter_map(|x| x["email"].as_str().map(String::from)).collect::<Vec<_>>()).unwrap_or_default();
                let from = addrs("from").first().cloned().unwrap_or_default();
                let subject = m["subject"].as_str().unwrap_or("").to_string();
                let mut vars: steps::Vars = HashMap::new();
                let mut put = |k: &str, v: String| { if !v.is_empty() { vars.insert(k.to_string(), vec![v]); } };
                put("subject", subject.clone());
                put("received", m["receivedAt"].as_str().unwrap_or("").to_string());
                put("from", from.clone());
                put("from_name", m["from"][0]["name"].as_str().unwrap_or("").to_string());
                put("to", addrs("to").into_iter().chain(addrs("cc")).collect::<Vec<_>>().join(", "));
                put("text", format!("{subject}\n{body}"));
                put("body", body);
                for h in headers {
                    let vals: Vec<String> = m[format!("header:{h}:asText:all")].as_array().map(|a| a.iter()
                        .filter_map(|x| x.as_str()).map(|x| x.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|x| !x.is_empty()).collect()).unwrap_or_default();
                    if !vals.is_empty() { vars.insert(format!("header:{h}"), vals); }
                }
                out.push(Msg { id: m["id"].as_str().unwrap_or("").to_string(), date: m["receivedAt"].as_str().unwrap_or("?").get(..10).unwrap_or("?").to_string(),
                    from, subject, vars });
            }
        }
        Ok(out)
    }
    fn mailbox(&mut self, key: &str, create: bool, dry: bool) -> Result<String, String> { self.mailbox_path(key, create, dry) }
    fn forward(&mut self, id: &str, to: &str, from: &str) -> Result<(), String> { Jmap::forward(self, id, to, from) }
    fn set_each(&mut self, pairs: &[(String, Value)], chunk: usize) -> Result<usize, String> { Jmap::set_each(self, pairs, chunk) }
    fn apply(&mut self, f: &Filter, action: &Action, ids: &[String], chunk: usize) -> Result<usize, String> {
        let kw = |k: &Option<String>| k.as_deref().map(|s| s.to_lowercase()).ok_or_else(|| format!("{} needs keyword", action.kind));
        let patch = match action.kind.as_str() {
            "mark_read" => json!({"keywords/$seen": true}),
            "mark_unread" => json!({"keywords/$seen": null}),
            "flag" => json!({"keywords/$flagged": true}),
            "unflag" => json!({"keywords/$flagged": null}),
            "add_keyword" => json!({ format!("keywords/{}", kw(&action.keyword)?): true }),
            "remove_keyword" => json!({ format!("keywords/{}", kw(&action.keyword)?): null }),
            "add_mailbox" | "remove_mailbox" => {
                let id = self.mailbox_id(action.mailbox.as_deref().ok_or("needs action.mailbox")?)?;
                json!({ format!("mailboxIds/{id}"): if action.kind == "add_mailbox" { Value::Bool(true) } else { Value::Null } })
            }
            "move" | "archive" => {
                let target = if action.kind == "archive" { "archive".to_string() } else {
                    action.mailbox.clone().ok_or("move needs action.mailbox")? };
                let dst = self.mailbox_id(&target)?;
                let mut p = serde_json::Map::new();
                if let Some(src) = &f.mailbox {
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

fn run_rule(j: &mut dyn Backend, rule: &Rule, chunk: usize, force_dry: bool, want_samples: bool, stores: &mut Stores) -> Result<Outcome, String> {
    let seen = rule.seen_store();
    // with once, the limit counts only emails not handled yet, so a long backlog moves forward run by run
    let mut ids = j.query(&rule.filter, if rule.once { None } else { rule.limit })?;
    if rule.once { ids.retain(|id| !stores.has(&seen, id)); if let Some(l) = rule.limit { ids.truncate(l); } }
    let matched = ids.len();
    let dry = rule.dry_run || force_dry;
    if matched == 0 { return Ok(Outcome { matched, changed: 0, samples: vec![] }); }
    if rule.steps.is_empty() {
        let (changed, samples) = if dry {
            (0, if want_samples { j.samples(&ids, 5) } else { vec![] })
        } else {
            let mut changed = 0;
            for a in rule.all_actions() { changed = changed.max(j.apply(&rule.filter, &a, &ids, chunk)?); }
            (changed, vec![])
        };
        if !dry {
            if rule.once { for id in &ids { stores.put(&seen, id, "", 400 * 86400); } }
            stores.commit()?;
        }
        return Ok(Outcome { matched, changed, samples });
    }
    // steps: read and handle 20 emails at a time, saving progress after each batch
    let mut changed = 0;
    let mut samples = vec![];
    let mut failed: Vec<String> = vec![];
    let headers = steps::header_names(&rule.steps);
    for batch in ids.chunks(20) {
        let msgs = j.fetch(batch, &headers)?;
        let mut pairs: Vec<(String, Value)> = vec![];
        let mut sends: Vec<(String, String, String, String)> = vec![]; // id, to, from, what
        for m in msgs {
            let mut vars = m.vars;
            let (edit, touched) = {
                let mut mb = |k: &str, create: bool| j.mailbox(k, create, dry);
                steps::run(&rule.steps, &mut vars, stores, &mut mb).map_err(|e| format!("{} ({}): {e}", m.subject, m.date))?
            };
            if want_samples && samples.len() < 10 {
                let vals: Vec<String> = touched.iter().map(|k| format!("{k}={}", vars.get(k).map(|v| v.join("/")).unwrap_or_else(|| "-".into()))).collect();
                samples.push(format!("{} | {} | {} | {} | {}", m.date, m.from, m.subject, vals.join(" "),
                    if edit.labels.is_empty() { "no action".to_string() } else { edit.labels.join(", ") }));
            }
            if !edit.is_empty() { pairs.push((m.id.clone(), edit.patch())); }
            for (to, from) in &edit.forwards { sends.push((m.id.clone(), to.clone(), from.clone(), format!("{} ({})", m.subject, m.date))); }
        }
        if dry { continue; }
        if !pairs.is_empty() { changed += j.set_each(&pairs, chunk)?; }
        // forwards: an email that failed to send is not marked handled, so it is tried again next run
        let mut bad: Vec<String> = vec![];
        for (id, to, from, what) in &sends {
            let key = format!("{id}>{}", to.to_lowercase());
            if bad.contains(id) || stores.has(&seen, &key) { continue; }
            match j.forward(id, to, from) {
                Ok(()) => {
                    log(&format!("forwarded rule={} to={to} email=\"{what}\"", rule.name));
                    stores.put(&seen, &key, "", 400 * 86400); stores.commit()?; // never sent twice, even if a later step fails
                    if !pairs.iter().any(|p| &p.0 == id) { changed += 1; }
                }
                Err(e) => { log(&format!("forward failed rule={} to={to} email=\"{what}\": {e}", rule.name)); bad.push(id.clone()); failed.push(e); }
            }
        }
        if rule.once { for id in batch.iter().filter(|id| !bad.contains(id)) { stores.put(&seen, id, "", 400 * 86400); } }
        stores.commit()?;
    }
    if let Some(e) = failed.first() { return Err(format!("{} forward(s) failed, will retry next run; first: {e}", failed.len())); }
    Ok(Outcome { matched, changed, samples })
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
fn execute(cfg: &Config, path: &str, only: Option<&str>, force_dry: bool) -> Vec<RunRes> {
    let _g = RUN_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut out = vec![];
    let mut j = match connect_backend() { Ok(j) => j, Err(e) => { log(&format!("error: {e}")); return out; } };
    // one memory for the whole run: a later rule sees what an earlier one remembered (even in a dry run, where nothing is saved)
    let mut stores = Stores::new(path);
    for r in cfg.rules.iter().filter(|r| r.enabled != Some(false) && only.map_or(true, |o| o == r.name)) {
        let t = std::time::Instant::now();
        let dry = r.dry_run || force_dry;
        let mut res = RunRes { name: r.name.clone(), action: r.label(), matched: 0, changed: 0, dry, error: None };
        match run_rule(&mut *j, r, cfg.chunk_size, force_dry, dry, &mut stores) {
            Ok(o) => { res.matched = o.matched; res.changed = o.changed;
                log(&format!("run rule={} action={} matched={} changed={} dry_run={} ms={}", r.name, r.label(), o.matched, o.changed, dry, t.elapsed().as_millis()));
                for smp in o.samples { log(&format!("  dry_run rule={} {smp}", r.name)); } }
            Err(e) => { log(&format!("run rule={} error: {e}", r.name)); res.error = Some(e); }
        }
        out.push(res);
    }
    out
}

const KINDS: [&str; 10] = steps::RULE_KINDS;

fn parse(text: &str) -> Result<(Config, Tz), String> {
    let cfg: Config = toml::from_str(text).map_err(|e| e.to_string())?;
    let tz: Tz = cfg.timezone.parse().map_err(|_| format!("bad timezone {}", cfg.timezone))?;
    if let Ok(mut g) = CFG_TZ.lock() { *g = Some(tz); }
    let mut seen = std::collections::HashSet::new();
    for r in &cfg.rules {
        if !seen.insert(r.name.clone()) { return Err(format!("duplicate rule name '{}'", r.name)); }
        Cron::new(&r.schedule).parse().map_err(|e| format!("rule {}: bad schedule: {e}", r.name))?;
        let acts = r.all_actions();
        if r.steps.is_empty() {
            if acts.is_empty() { return Err(format!("rule {}: needs [rule.action], actions = [...] or [[rule.step]]", r.name)); }
            for a in &acts { steps::validate_action(a, &KINDS, &format!("rule {}", r.name))?; }
        } else {
            if !acts.is_empty() { return Err(format!("rule {}: with steps, put actions inside a step", r.name)); }
            steps::validate(&r.steps, &r.name)?;
            if steps::has_forward(&r.steps) && !r.once {
                return Err(format!("rule {}: a rule that forwards needs once = true, so no email is sent twice", r.name));
            }
        }
        for d in [&r.filter.older_than, &r.filter.newer_than].into_iter().flatten() {
            parse_dur(d).map_err(|e| format!("rule {}: {e}", r.name))?;
        }
        for d in [&r.filter.received_after, &r.filter.received_before].into_iter().flatten() {
            parse_when(d).map_err(|e| format!("rule {}: {e}", r.name))?;
        }
        for a in &acts { if a.create || a.to.is_some() || a.from.is_some() || a.except.is_some() {
            return Err(format!("rule {}: create, to and from only work inside steps", r.name)); } }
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
        ("GET", "/memory") => {
            let mut st = Stores::new(path);
            let list: Vec<Value> = st.summary().into_iter().map(|(n, c)| json!({"store": n, "entries": c})).collect();
            reply(req, 200, "application/json", json!({"ok": true, "stores": list}).to_string())
        }
        ("GET", "/rules") => reply(req, 200, "text/plain; charset=utf-8", std::fs::read_to_string(path).unwrap_or_default()),
        ("POST", "/validate") => match parse(&body) {
            Err(e) => jerr(req, e),
            Ok((cfg, tz)) => {
                let rules: Vec<Value> = cfg.rules.iter().map(|r| json!({"name": r.name, "action": r.label(),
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
                    let _g = RUN_LOCK.lock().unwrap_or_else(|p| p.into_inner());
                    let mut stores = Stores::new(path); // shared across rules so a dry run sees what earlier rules would remember; never committed
                    for r in &cfg.rules {
                        if r.enabled == Some(false) { out.push(json!({"name": r.name, "action": r.label(), "note": "disabled"})); continue; }
                        match run_rule(&mut *j, r, cfg.chunk_size, true, true, &mut stores) {
                            Ok(o) => out.push(json!({"name": r.name, "action": r.label(), "matched": o.matched, "samples": o.samples})),
                            Err(e) => out.push(json!({"name": r.name, "action": r.label(), "note": format!("error: {e}")})),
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
                let res = execute(&cfg, path, qrule.as_deref(), false);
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
        match load(&path) { Ok((cfg, _)) => { execute(&cfg, &path, only.as_deref(), force_dry); }, Err(e) => { eprintln!("{e}"); std::process::exit(2); } }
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
                    execute(&cfg, &path, Some(&r.name), force_dry);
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
