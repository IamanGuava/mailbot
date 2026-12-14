//! Per-email steps: read each matched email, pull values out of it (extract), keep them between runs
//! (remember / lookup), decide with conditions (when) and act on that one email (action / actions).
//! Everything is configured in rules.toml; see README "Steps".
use crate::state::{self, Stores};
use crate::{parse_dur, Action};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::HashMap;

#[derive(Deserialize, Clone)]
#[serde(untagged)]
pub enum OneOrMany<T> { One(T), Many(Vec<T>) }
impl<T: Clone> OneOrMany<T> {
    pub fn to_vec(&self) -> Vec<T> { match self { OneOrMany::One(x) => vec![x.clone()], OneOrMany::Many(v) => v.clone() } }
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Cond {
    pub var: String,
    pub exists: Option<bool>,      // true = has a value, false = has none
    pub equals: Option<String>,    // any value equals (case-insensitive)
    pub matches: Option<String>,   // any value matches this regex
    pub not_matches: Option<String>, // no value matches this regex
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Extract {
    #[serde(default)]
    pub var: String,               // where the match goes; optional when the regex has named groups (?P<name>...)
    #[serde(default = "default_from")]
    pub from: String,              // a variable: text (subject + body), subject, body, from, from_name, to, or one you set
    pub regex: String,
    pub group: Option<usize>,      // capture group; default 1 if the regex has one, else the whole match
    #[serde(default)]
    pub all: bool,                 // keep every match, not just the first
}
fn default_from() -> String { "text".into() }

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Remember {
    pub store: String,
    pub key: String,               // template, e.g. "{order}"; "{var}" alone stores every value of var
    pub value: String,             // template, e.g. "{person}"
    pub keep: Option<String>,      // how long to keep it, default 180d
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    pub store: String,
    pub key: String,               // template; "{var}" alone tries every value of var
    pub var: String,               // where the found value goes
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct SetVar { pub var: String, pub value: String }

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub when: Option<OneOrMany<Cond>>,
    pub extract: Option<Extract>,
    pub remember: Option<Remember>,
    pub lookup: Option<Lookup>,
    pub set: Option<SetVar>,
    pub action: Option<Action>,
    #[serde(default)]
    pub actions: Vec<Action>,
    #[serde(default)]
    pub stop: bool,
}

pub const STEP_KINDS: [&str; 10] = ["mark_read", "mark_unread", "flag", "unflag", "move", "archive",
    "add_mailbox", "remove_mailbox", "add_keyword", "remove_keyword"];

pub type Vars = HashMap<String, Vec<String>>;

fn re(s: &str, what: &str) -> Result<Regex, String> {
    regex::RegexBuilder::new(s).case_insensitive(true).build().map_err(|e| format!("{what}: bad regex: {e}"))
}

fn tpl_vars(t: &str) -> Vec<String> {
    let mut out = vec![]; let mut rest = t;
    while let Some(i) = rest.find('{') {
        let after = &rest[i + 1..];
        match after.find('}') { Some(j) => { out.push(after[..j].to_string()); rest = &after[j + 1..]; } None => break }
    }
    out
}

fn valid_keyword(k: &str) -> bool {
    !k.is_empty() && k.len() <= 64 && k.chars().all(|c| c.is_ascii_alphanumeric() || "$_-.".contains(c))
}

pub fn validate_action(a: &Action, kinds: &[&str], ctx: &str) -> Result<(), String> {
    if !kinds.contains(&a.kind.as_str()) { return Err(format!("{ctx}: unknown action type '{}' (use {})", a.kind, kinds.join("|"))); }
    match a.kind.as_str() {
        "move" | "add_mailbox" | "remove_mailbox" if a.mailbox.is_none() => Err(format!("{ctx}: {} needs mailbox", a.kind)),
        "add_keyword" | "remove_keyword" => match &a.keyword {
            Some(k) if valid_keyword(k) => Ok(()),
            _ => Err(format!("{ctx}: {} needs keyword (letters, digits, $ _ - .)", a.kind)),
        },
        _ => Ok(()),
    }
}

/// Checks a rule's steps when the file is validated or saved, so mistakes never reach a run.
pub fn validate(steps: &[Step], rule: &str) -> Result<(), String> {
    for (i, s) in steps.iter().enumerate() {
        let ctx = format!("rule {rule}: step {}", i + 1);
        let ops = [s.extract.is_some(), s.remember.is_some(), s.lookup.is_some(), s.set.is_some(),
            s.action.is_some() || !s.actions.is_empty()].iter().filter(|b| **b).count();
        if ops > 1 { return Err(format!("{ctx}: a step does one thing (extract, remember, lookup, set or action/actions)")); }
        if ops == 0 && !s.stop { return Err(format!("{ctx}: empty step (add extract, remember, lookup, set, action(s) or stop = true)")); }
        if s.action.is_some() && !s.actions.is_empty() { return Err(format!("{ctx}: use action or actions, not both")); }
        for c in s.when.as_ref().map(|w| w.to_vec()).unwrap_or_default() {
            if c.var.is_empty() { return Err(format!("{ctx}: when needs var")); }
            let n = [c.exists.is_some(), c.equals.is_some(), c.matches.is_some(), c.not_matches.is_some()].iter().filter(|b| **b).count();
            if n == 0 { return Err(format!("{ctx}: when on '{}' needs exists, equals, matches or not_matches", c.var)); }
            if let Some(r) = &c.matches { re(r, &ctx)?; }
            if let Some(r) = &c.not_matches { re(r, &ctx)?; }
        }
        if let Some(e) = &s.extract {
            let r = re(&e.regex, &ctx)?;
            let named = r.capture_names().flatten().count();
            if e.var.is_empty() && named == 0 { return Err(format!("{ctx}: extract needs var, or named groups like (?P<order>...)")); }
            if !e.var.is_empty() && named > 0 { return Err(format!("{ctx}: use var or named groups, not both")); }
            if let Some(g) = e.group { if g >= r.captures_len() { return Err(format!("{ctx}: regex has no group {g}")); } }
        }
        if let Some(m) = &s.remember {
            if !state::valid_name(&m.store) { return Err(format!("{ctx}: store name must be letters, digits, - or _")); }
            if tpl_vars(&m.key).is_empty() { return Err(format!("{ctx}: remember key should use a variable, like \"{{order}}\"")); }
            if let Some(k) = &m.keep { parse_dur(k).map_err(|e| format!("{ctx}: {e}"))?; }
        }
        if let Some(l) = &s.lookup {
            if !state::valid_name(&l.store) { return Err(format!("{ctx}: store name must be letters, digits, - or _")); }
            if l.var.is_empty() { return Err(format!("{ctx}: lookup needs var")); }
        }
        if let Some(v) = &s.set { if v.var.is_empty() { return Err(format!("{ctx}: set needs var")); } }
        for a in s.action.iter().chain(s.actions.iter()) { validate_action(a, &STEP_KINDS, &ctx)?; }
    }
    Ok(())
}

/// "{a} and {b}" with each variable's first value; None if any variable has no value.
fn render(t: &str, vars: &Vars) -> Option<String> {
    let mut out = t.to_string();
    for v in tpl_vars(t) {
        let val = vars.get(&v).and_then(|x| x.first())?;
        out = out.replace(&format!("{{{v}}}"), val);
    }
    Some(out)
}

/// Like render, but a template that is exactly "{var}" gives every value of var.
fn render_all(t: &str, vars: &Vars) -> Vec<String> {
    let names = tpl_vars(t);
    if names.len() == 1 && t == format!("{{{}}}", names[0]) { return vars.get(&names[0]).cloned().unwrap_or_default(); }
    render(t, vars).into_iter().collect()
}

fn cond_ok(c: &Cond, vars: &Vars) -> Result<bool, String> {
    let vals = vars.get(&c.var).cloned().unwrap_or_default();
    if let Some(e) = c.exists { if e == vals.is_empty() { return Ok(false); } }
    if let Some(eq) = &c.equals { if !vals.iter().any(|v| v.eq_ignore_ascii_case(eq)) { return Ok(false); } }
    if let Some(r) = &c.matches { let r = re(r, "when")?; if !vals.iter().any(|v| r.is_match(v)) { return Ok(false); } }
    if let Some(r) = &c.not_matches { let r = re(r, "when")?; if vals.iter().any(|v| r.is_match(v)) { return Ok(false); } }
    Ok(true)
}

/// What the steps decided for one email, gathered into one JMAP patch.
#[derive(Default)]
pub struct Edit {
    replace: Option<Vec<String>>,   // move/archive: the email ends up only here (plus later adds)
    add: Vec<String>,
    remove: Vec<String>,
    keywords: Vec<(String, bool)>,
    pub labels: Vec<String>,        // human-readable list for logs and dry runs
}

impl Edit {
    pub fn is_empty(&self) -> bool { self.replace.is_none() && self.add.is_empty() && self.remove.is_empty() && self.keywords.is_empty() }
    pub fn patch(&self) -> Value {
        let mut p = Map::new();
        if let Some(r) = &self.replace {
            let mut set = Map::new();
            for id in r.iter().chain(self.add.iter()) { if !self.remove.contains(id) { set.insert(id.clone(), Value::Bool(true)); } }
            p.insert("mailboxIds".into(), Value::Object(set));
        } else {
            for id in &self.add { if !self.remove.contains(id) { p.insert(format!("mailboxIds/{id}"), Value::Bool(true)); } }
            for id in &self.remove { p.insert(format!("mailboxIds/{id}"), Value::Null); }
        }
        for (k, on) in &self.keywords { p.insert(format!("keywords/{k}"), if *on { Value::Bool(true) } else { Value::Null }); }
        Value::Object(p)
    }
    fn kw(&mut self, k: &str, on: bool) { let k = k.to_lowercase(); self.keywords.retain(|x| x.0 != k); self.keywords.push((k, on)); }
    fn act(&mut self, a: &Action, mb: &mut dyn FnMut(&str) -> Result<String, String>) -> Result<(), String> {
        match a.kind.as_str() {
            "mark_read" => self.kw("$seen", true),
            "mark_unread" => self.kw("$seen", false),
            "flag" => self.kw("$flagged", true),
            "unflag" => self.kw("$flagged", false),
            "add_keyword" => self.kw(a.keyword.as_deref().unwrap_or(""), true),
            "remove_keyword" => self.kw(a.keyword.as_deref().unwrap_or(""), false),
            "move" | "archive" => {
                let id = mb(if a.kind == "archive" { "archive" } else { a.mailbox.as_deref().unwrap_or("") })?;
                self.replace = Some(vec![id]); self.add.clear(); self.remove.clear();
            }
            "add_mailbox" => { let id = mb(a.mailbox.as_deref().unwrap_or(""))?; self.remove.retain(|x| x != &id); if !self.add.contains(&id) { self.add.push(id); } }
            "remove_mailbox" => { let id = mb(a.mailbox.as_deref().unwrap_or(""))?; self.add.retain(|x| x != &id); if !self.remove.contains(&id) { self.remove.push(id); } }
            k => return Err(format!("unknown action '{k}'")),
        }
        self.labels.push(match (&a.mailbox, &a.keyword) {
            (Some(m), _) => format!("{} {m}", a.kind), (_, Some(k)) => format!("{} {k}", a.kind), _ => a.kind.clone() });
        Ok(())
    }
}

/// Runs the steps for one email. `vars` starts with the built-in variables.
/// Returns the edit and the names of the variables the steps set (for the trace).
pub fn run(steps: &[Step], vars: &mut Vars, stores: &mut Stores, mb: &mut dyn FnMut(&str) -> Result<String, String>) -> Result<(Edit, Vec<String>), String> {
    let mut edit = Edit::default();
    let mut touched: Vec<String> = vec![];
    for s in steps {
        let mut ok = true;
        for c in s.when.as_ref().map(|w| w.to_vec()).unwrap_or_default() { if !cond_ok(&c, vars)? { ok = false; break; } }
        if !ok { continue; }
        if let Some(e) = &s.extract {
            let r = re(&e.regex, "extract")?;
            let names: Vec<String> = r.capture_names().flatten().map(String::from).collect();
            if !names.is_empty() {
                // Named groups: one variable per group, values kept in step (the n-th order goes with the n-th person).
                let src = vars.get(&e.from).cloned().unwrap_or_default();
                let mut cols: Vec<Vec<String>> = vec![vec![]; names.len()];
                'named: for text in &src {
                    for cap in r.captures_iter(text) {
                        for (i, n) in names.iter().enumerate() { cols[i].push(cap.name(n).map(|m| m.as_str().trim().to_string()).unwrap_or_default()); }
                        if !e.all { break 'named; }
                    }
                }
                for (n, col) in names.iter().zip(cols) {
                    if col.is_empty() { vars.remove(n); } else { vars.insert(n.clone(), col); }
                    if !touched.contains(n) { touched.push(n.clone()); }
                }
            }
            let g = e.group.unwrap_or(if r.captures_len() > 1 { 1 } else { 0 });
            if names.is_empty() {
            let src = vars.get(&e.from).cloned().unwrap_or_default();
            let mut found: Vec<String> = vec![];
            'outer: for text in &src {
                for cap in r.captures_iter(text) {
                    if let Some(m) = cap.get(g) {
                        let v = m.as_str().trim().to_string();
                        if !v.is_empty() && !found.contains(&v) { found.push(v); }
                        if !e.all && !found.is_empty() { break 'outer; }
                    }
                }
            }
            if found.is_empty() { vars.remove(&e.var); } else { vars.insert(e.var.clone(), found); }
            if !touched.contains(&e.var) { touched.push(e.var.clone()); }
            }
        }
        if let Some(m) = &s.remember {
            let keep = parse_dur(m.keep.as_deref().unwrap_or("180d"))?.num_seconds().max(0) as u64;
            let keys = render_all(&m.key, vars);
            let vals = render_all(&m.value, vars);
            if keys.len() > 1 && vals.len() == keys.len() {
                // "{order}" -> "{person}" with several of each: pair them up in order
                for (k, v) in keys.iter().zip(vals.iter()) { if !v.is_empty() && !k.is_empty() { stores.put(&m.store, k, v, keep); } }
            } else if let Some(val) = vals.first().filter(|v| !v.is_empty()) {
                for k in keys.iter().filter(|k| !k.is_empty()) { stores.put(&m.store, k, val, keep); }
            }
        }
        if let Some(l) = &s.lookup {
            let hit = render_all(&l.key, vars).into_iter().find_map(|k| stores.get(&l.store, &k));
            match hit { Some(v) => { vars.insert(l.var.clone(), vec![v]); } None => { vars.remove(&l.var); } }
            if !touched.contains(&l.var) { touched.push(l.var.clone()); }
        }
        if let Some(v) = &s.set {
            match render(&v.value, vars) { Some(x) if !x.is_empty() => { vars.insert(v.var.clone(), vec![x]); } _ => { vars.remove(&v.var); } }
            if !touched.contains(&v.var) { touched.push(v.var.clone()); }
        }
        for a in s.action.iter().chain(s.actions.iter()) { edit.act(a, mb)?; }
        if s.stop { edit.labels.push("stop".into()); break; }
    }
    Ok((edit, touched))
}

/// Plain text from an HTML body: drops style/script, turns block ends into line breaks, decodes common entities.
pub fn html_to_text(h: &str) -> String {
    let drop = Regex::new(r"(?is)<(style|script|head)\b.*?</(style|script|head)\s*>").unwrap();
    let br = Regex::new(r"(?i)<br\s*/?>|</(p|div|tr|li|h[1-6]|table|td|th)\s*>").unwrap();
    let tags = Regex::new(r"(?s)<[^>]*>").unwrap();
    let s = drop.replace_all(h, "");
    let s = br.replace_all(&s, "\n");
    let s = tags.replace_all(&s, "");
    let mut s = s.replace("&nbsp;", " ").replace("&#160;", " ").replace("&quot;", "\"").replace("&#39;", "'")
        .replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&#35;", "#").replace("&num;", "#");
    let num = Regex::new(r"&#(\d{1,6});").unwrap();
    s = num.replace_all(&s, |c: &regex::Captures| c[1].parse::<u32>().ok().and_then(char::from_u32).map(String::from).unwrap_or_default()).into_owned();
    s = s.replace("&amp;", "&");
    s.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(t: &str) -> Vec<Step> {
        #[derive(Deserialize)] struct W { step: Vec<Step> }
        let w: W = toml::from_str(t).unwrap();
        validate(&w.step, "t").unwrap();
        w.step
    }

    #[test]
    fn html_strip() {
        let t = html_to_text("<html><head><style>x{}</style></head><body><p>Travis - ROWLETT, TX</p><div>Order&nbsp;&#35;<br>114-0055848-9955428</div></body>");
        assert_eq!(t, "Travis - ROWLETT, TX\nOrder #\n114-0055848-9955428");
    }

    #[test]
    fn extract_remember_lookup() {
        let dir = std::env::temp_dir().join(format!("mailbot-test-{}", state::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("rules.toml");
        let mut st = Stores::new(cfg.to_str().unwrap());
        let learn = steps(r#"
[[step]]
extract = { var = "order", regex = '(\d{3}-\d{7}-\d{7})', all = true }
[[step]]
extract = { var = "person", from = "body", regex = '(?m)^\s*([A-Za-z][A-Za-z.-]*)\s+-\s+[A-Za-z .-]+,\s*[A-Za-z]{2}\s*$' }
[[step]]
when = [{ var = "order", exists = true }, { var = "person", exists = true }]
remember = { store = "amazon-orders", key = "{order}", value = "{person}", keep = "120d" }
"#);
        let body = "Your package was delivered\nTravis - ROWLETT, TX\nOrder #\n114-0055848-9955428\n";
        let mut v: Vars = HashMap::new();
        v.insert("body".into(), vec![body.into()]);
        v.insert("text".into(), vec![format!("Delivered: blanket\n{body}")]);
        let mut mb = |k: &str| -> Result<String, String> { Ok(format!("id-{k}")) };
        let (e, touched) = run(&learn, &mut v, &mut st, &mut mb).unwrap();
        assert!(e.is_empty());
        assert_eq!(touched, vec!["order", "person"]);
        assert_eq!(st.get("amazon-orders", "114-0055848-9955428").as_deref(), Some("Travis"));

        let route = steps(r#"
[[step]]
extract = { var = "order", regex = '(\d{3}-\d{7}-\d{7})', all = true }
[[step]]
lookup = { store = "amazon-orders", key = "{order}", var = "person" }
[[step]]
when = { var = "person", matches = '^(Travis|Morgan)' }
actions = [{ type = "add_mailbox", mailbox = "Amazon" }, { type = "add_mailbox", mailbox = "inbox" }, { type = "flag" }]
stop = true
[[step]]
action = { type = "mark_read" }
"#);
        let mut v: Vars = HashMap::new();
        v.insert("text".into(), vec!["Refund on order 114-0055848-9955428\nHello Sue".into()]);
        let (e, _) = run(&route, &mut v, &mut st, &mut mb).unwrap();
        assert_eq!(e.labels, vec!["add_mailbox Amazon", "add_mailbox inbox", "flag", "stop"]);
        assert_eq!(e.patch(), serde_json::json!({"mailboxIds/id-Amazon": true, "mailboxIds/id-inbox": true, "keywords/$flagged": true}));

        // unknown order: falls through to the last step
        let mut v: Vars = HashMap::new();
        v.insert("text".into(), vec!["Refund on order 111-0000000-0000000".into()]);
        let (e, _) = run(&route, &mut v, &mut st, &mut mb).unwrap();
        assert_eq!(e.labels, vec!["mark_read"]);

        // persisted only after commit
        let mut fresh = Stores::new(cfg.to_str().unwrap());
        assert!(fresh.get("amazon-orders", "114-0055848-9955428").is_none());
        st.commit().unwrap();
        let mut fresh = Stores::new(cfg.to_str().unwrap());
        assert_eq!(fresh.get("amazon-orders", "114-0055848-9955428").as_deref(), Some("Travis"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn named_pairs() {
        let s = steps(r#"
[[step]]
extract = { from = "body", all = true, regex = '(?m)^\s*(?P<person>[A-Za-z][A-Za-z.-]*(?: [A-Za-z][A-Za-z.-]*){0,3})\s+-\s+[A-Za-z .-]+,\s*[A-Za-z]{2}\s*\n\s*Order\s*#\s*:?\s*(?P<order>\d{3}-\d{7}-\d{7})' }
[[step]]
remember = { store = "o", key = "{order}", value = "{person}" }
"#);
        let body = "Arriving\n\n\n\nTravis - ROWLETT, TX\n\nOrder #\n114-5531034-5465034\n\nGrand Total\n\nLandon - PORTER, TX\n\nOrder #\n112-7892230-2365030\n";
        let mut v: Vars = HashMap::new();
        v.insert("body".into(), vec![body.into()]);
        let mut st = Stores::new("/nonexistent/rules.toml");
        let mut mb = |k: &str| -> Result<String, String> { Ok(k.to_string()) };
        run(&s, &mut v, &mut st, &mut mb).unwrap();
        assert_eq!(st.get("o", "114-5531034-5465034").as_deref(), Some("Travis"));
        assert_eq!(st.get("o", "112-7892230-2365030").as_deref(), Some("Landon"));
    }

    #[test]
    fn move_then_add() {
        let s = steps(r#"
[[step]]
actions = [{ type = "archive" }, { type = "add_mailbox", mailbox = "Amazon" }, { type = "add_keyword", keyword = "$Routed" }]
"#);
        let mut st = Stores::new("/nonexistent/rules.toml");
        let mut mb = |k: &str| -> Result<String, String> { Ok(format!("id-{k}")) };
        let (e, _) = run(&s, &mut HashMap::new(), &mut st, &mut mb).unwrap();
        assert_eq!(e.patch(), serde_json::json!({"mailboxIds": {"id-archive": true, "id-Amazon": true}, "keywords/$routed": true}));
    }

    #[test]
    fn rejects_bad_steps() {
        #[derive(Deserialize)] struct W { step: Vec<Step> }
        let bad = |t: &str| { let w: W = toml::from_str(t).unwrap(); validate(&w.step, "t").unwrap_err() };
        assert!(bad("[[step]]\nextract = { var = \"x\", regex = \"(\" }").contains("bad regex"));
        assert!(bad("[[step]]\naction = { type = \"add_mailbox\" }").contains("needs mailbox"));
        assert!(bad("[[step]]\nlookup = { store = \"a b\", key = \"{x}\", var = \"y\" }").contains("store name"));
        assert!(bad("[[step]]\nset = { var = \"a\", value = \"b\" }\naction = { type = \"flag\" }").contains("one thing"));
    }
}
