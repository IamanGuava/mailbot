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
pub struct Case {
    pub matches: String,           // regex tested against each value
    pub value: String,             // what that value becomes ("" drops it)
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct MapVar {
    pub var: String,               // source variable
    pub to: String,                // result variable (may be the same)
    #[serde(default)]
    pub cases: Vec<Case>,          // first matching case wins, per value
    pub default: Option<String>,   // for values no case matches, and when var has no value; unset = keep the value
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub when: Option<OneOrMany<Cond>>,
    pub extract: Option<Extract>,
    pub remember: Option<Remember>,
    pub lookup: Option<Lookup>,
    pub set: Option<SetVar>,
    pub map: Option<MapVar>,
    pub action: Option<Action>,
    #[serde(default)]
    pub actions: Vec<Action>,
    #[serde(default)]
    pub stop: bool,
}

pub const STEP_KINDS: [&str; 11] = ["mark_read", "mark_unread", "flag", "unflag", "move", "archive",
    "add_mailbox", "remove_mailbox", "add_keyword", "remove_keyword", "forward"];
/// Actions a rule can apply in bulk without steps (no per-email templates, no forwarding).
pub const RULE_KINDS: [&str; 10] = ["mark_read", "mark_unread", "flag", "unflag", "move", "archive",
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
        _ if a.except.is_some() && a.kind != "forward" => Err(format!("{ctx}: except only works with forward")),
        _ if a.create && !matches!(a.kind.as_str(), "move" | "add_mailbox") => Err(format!("{ctx}: create only works with move or add_mailbox")),
        "move" | "add_mailbox" | "remove_mailbox" if a.mailbox.is_none() => Err(format!("{ctx}: {} needs mailbox", a.kind)),
        "forward" => {
            if a.to.as_deref().map_or(true, |t| t.trim().is_empty()) { return Err(format!("{ctx}: forward needs to (an address or a variable like \"{{fwd}}\")")); }
            if a.from.as_deref().map_or(true, |t| t.trim().is_empty()) { return Err(format!("{ctx}: forward needs from (one of your Fastmail sending addresses)")); }
            Ok(())
        }
        "add_keyword" | "remove_keyword" => match &a.keyword {
            Some(k) if valid_keyword(k) => Ok(()),
            _ => Err(format!("{ctx}: {} needs keyword (letters, digits, $ _ - .)", a.kind)),
        },
        _ => Ok(()),
    }
}

/// Checks a rule's steps when the file is validated or saved, so mistakes never reach a run.
/// Header names the steps read as variables ("header:X-Forwarded-To"), so only those are fetched.
pub fn header_names(steps: &[Step]) -> Vec<String> {
    let mut texts: Vec<String> = vec![];
    for s in steps {
        if let Some(w) = &s.when { for c in w.to_vec() { texts.push(c.var.clone()); } }
        if let Some(e) = &s.extract { texts.push(e.from.clone()); }
        if let Some(r) = &s.remember { texts.push(r.key.clone()); texts.push(r.value.clone()); }
        if let Some(l) = &s.lookup { texts.push(l.key.clone()); }
        if let Some(v) = &s.set { texts.push(v.value.clone()); }
        if let Some(m) = &s.map { texts.push(m.var.clone()); }
        for a in s.action.iter().chain(s.actions.iter()) {
            for t in [&a.mailbox, &a.to, &a.from, &a.except].into_iter().flatten() { texts.push(t.clone()); }
        }
    }
    let mut out: Vec<String> = vec![];
    for t in texts {
        let names: Vec<String> = if t.contains('{') { tpl_vars(&t) } else { vec![t] };
        for n in names {
            if let Some(h) = n.strip_prefix("header:") {
                let h = h.trim().to_string();   // kept as written: the variable is named exactly like this
                if !h.is_empty() && !out.contains(&h) { out.push(h); }
            }
        }
    }
    out
}

pub fn has_forward(steps: &[Step]) -> bool {
    steps.iter().any(|s| s.action.iter().chain(s.actions.iter()).any(|a| a.kind == "forward"))
}

pub fn validate(steps: &[Step], rule: &str) -> Result<(), String> {
    for (i, s) in steps.iter().enumerate() {
        let ctx = format!("rule {rule}: step {}", i + 1);
        let ops = [s.extract.is_some(), s.remember.is_some(), s.lookup.is_some(), s.set.is_some(), s.map.is_some(),
            s.action.is_some() || !s.actions.is_empty()].iter().filter(|b| **b).count();
        if ops > 1 { return Err(format!("{ctx}: a step does one thing (extract, remember, lookup, set, map or action/actions)")); }
        if ops == 0 && !s.stop { return Err(format!("{ctx}: empty step (add extract, remember, lookup, set, map, action(s) or stop = true)")); }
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
        if let Some(m) = &s.map {
            if m.var.is_empty() || m.to.is_empty() { return Err(format!("{ctx}: map needs var and to")); }
            for c in &m.cases { re(&c.matches, &ctx)?; }
        }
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

/// Every value a template gives: one result per value of its first multi-valued variable, the rest
/// filled with first values. "Shop/{who}" with who = [Ann, Sam] gives both paths.
pub fn render_each(t: &str, vars: &Vars) -> Vec<String> {
    let names = tpl_vars(t);
    if names.is_empty() { return vec![t.to_string()]; }
    let multi = names.iter().find(|n| vars.get(*n).map_or(false, |v| v.len() > 1)).cloned();
    let Some(m) = multi else { return render(t, vars).into_iter().collect() };
    let mut out = vec![];
    for val in vars.get(&m).cloned().unwrap_or_default() {
        let mut v2 = vars.clone();
        v2.insert(m.clone(), vec![val]);
        if let Some(r) = render(t, &v2) { if !out.contains(&r) { out.push(r); } }
    }
    out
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
    pub forwards: Vec<(String, String)>, // (to, from), sent after the patch
    pub labels: Vec<String>,        // human-readable list for logs and dry runs
}

/// Resolves a mailbox name, id, role or path ("Shop/Ann", "P0abc/Ann"); `create` makes missing path parts.
pub type MbFn<'a> = dyn FnMut(&str, bool) -> Result<String, String> + 'a;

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
    fn act(&mut self, a: &Action, vars: &Vars, mb: &mut MbFn) -> Result<(), String> {
        match a.kind.as_str() {
            "mark_read" => self.kw("$seen", true),
            "mark_unread" => self.kw("$seen", false),
            "flag" => self.kw("$flagged", true),
            "unflag" => self.kw("$flagged", false),
            "add_keyword" => self.kw(a.keyword.as_deref().unwrap_or(""), true),
            "remove_keyword" => self.kw(a.keyword.as_deref().unwrap_or(""), false),
            "move" | "archive" => {
                let target = if a.kind == "archive" { "archive".to_string() } else {
                    match render(a.mailbox.as_deref().unwrap_or(""), vars) { Some(t) => t, None => return Ok(()) } };
                let id = mb(&target, a.create)?;
                self.replace = Some(vec![id]); self.add.clear(); self.remove.clear();
                self.labels.push(if a.kind == "archive" { "archive".into() } else { format!("move {target}") });
            }
            "add_mailbox" | "remove_mailbox" => {
                for target in render_each(a.mailbox.as_deref().unwrap_or(""), vars) {
                    let id = mb(&target, a.create)?;
                    if a.kind == "add_mailbox" { self.remove.retain(|x| x != &id); if !self.add.contains(&id) { self.add.push(id); } }
                    else { self.add.retain(|x| x != &id); if !self.remove.contains(&id) { self.remove.push(id); } }
                    self.labels.push(format!("{} {target}", a.kind));
                }
            }
            "forward" => {
                let from = render(a.from.as_deref().unwrap_or(""), vars).unwrap_or_default();
                let skip: Vec<String> = a.except.as_deref().map(|t| render_each(t, vars)).unwrap_or_default().iter()
                    .flat_map(|x| x.split([',', ' ', ';']).map(|y| y.trim().trim_matches(|c| c == '<' || c == '>').to_ascii_lowercase()).collect::<Vec<_>>())
                    .filter(|x| x.contains('@')).collect();
                for to in render_each(a.to.as_deref().unwrap_or(""), vars) {
                    for addr in to.split(',').map(|x| x.trim()).filter(|x| !x.is_empty()) {
                        if !addr.contains('@') { return Err(format!("forward: '{addr}' is not an email address")); }
                        if from.is_empty() { return Err("forward: from is empty".into()); }
                        if skip.iter().any(|x| x.eq_ignore_ascii_case(addr)) { self.labels.push(format!("skip {addr} (already sent)")); continue; }
                        if !self.forwards.iter().any(|f| f.0.eq_ignore_ascii_case(addr)) {
                            self.forwards.push((addr.to_string(), from.clone()));
                            self.labels.push(format!("forward to {addr}"));
                        }
                    }
                }
            }
            k => return Err(format!("unknown action '{k}'")),
        }
        if matches!(a.kind.as_str(), "mark_read" | "mark_unread" | "flag" | "unflag" | "add_keyword" | "remove_keyword") {
            self.labels.push(match &a.keyword { Some(k) => format!("{} {k}", a.kind), None => a.kind.clone() });
        }
        Ok(())
    }
}

/// Runs the steps for one email. `vars` starts with the built-in variables.
/// Returns the edit and the names of the variables the steps set (for the trace).
pub fn run(steps: &[Step], vars: &mut Vars, stores: &mut Stores, mb: &mut MbFn) -> Result<(Edit, Vec<String>), String> {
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
            // every key is tried; all distinct hits are kept (a refund for two orders can belong to two people)
            let mut hits: Vec<String> = vec![];
            for k in render_all(&l.key, vars) { if let Some(v) = stores.get(&l.store, &k) { if !hits.contains(&v) { hits.push(v); } } }
            if hits.is_empty() { vars.remove(&l.var); } else { vars.insert(l.var.clone(), hits); }
            if !touched.contains(&l.var) { touched.push(l.var.clone()); }
        }
        if let Some(v) = &s.set {
            match render(&v.value, vars) { Some(x) if !x.is_empty() => { vars.insert(v.var.clone(), vec![x]); } _ => { vars.remove(&v.var); } }
            if !touched.contains(&v.var) { touched.push(v.var.clone()); }
        }
        if let Some(m) = &s.map {
            let src = vars.get(&m.var).cloned().unwrap_or_default();
            let mut out: Vec<String> = vec![];
            let mut push = |v: String| { if !v.is_empty() && !out.contains(&v) { out.push(v); } };
            if src.is_empty() { if let Some(d) = &m.default { push(d.clone()); } }
            for v in src {
                let mut hit = None;
                for c in &m.cases { if re(&c.matches, "map")?.is_match(&v) { hit = Some(c.value.clone()); break; } }
                push(hit.or_else(|| m.default.clone()).unwrap_or(v));
            }
            if out.is_empty() { vars.remove(&m.to); } else { vars.insert(m.to.clone(), out); }
            if !touched.contains(&m.to) { touched.push(m.to.clone()); }
        }
        for a in s.action.iter().chain(s.actions.iter()) { edit.act(a, vars, mb)?; }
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
        let t = html_to_text("<html><head><style>x{}</style></head><body><p>Alex - SPRINGFIELD, IL</p><div>Order&nbsp;&#35;<br>100-0000001-0000001</div></body>");
        assert_eq!(t, "Alex - SPRINGFIELD, IL\nOrder #\n100-0000001-0000001");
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
        let body = "Your package was delivered\nAlex - SPRINGFIELD, IL\nOrder #\n100-0000001-0000001\n";
        let mut v: Vars = HashMap::new();
        v.insert("body".into(), vec![body.into()]);
        v.insert("text".into(), vec![format!("Delivered: blanket\n{body}")]);
        let mut mb = |k: &str, _c: bool| -> Result<String, String> { Ok(format!("id-{k}")) };
        let (e, touched) = run(&learn, &mut v, &mut st, &mut mb).unwrap();
        assert!(e.is_empty());
        assert_eq!(touched, vec!["order", "person"]);
        assert_eq!(st.get("amazon-orders", "100-0000001-0000001").as_deref(), Some("Alex"));

        let route = steps(r#"
[[step]]
extract = { var = "order", regex = '(\d{3}-\d{7}-\d{7})', all = true }
[[step]]
lookup = { store = "amazon-orders", key = "{order}", var = "person" }
[[step]]
when = { var = "person", matches = '^(Alex|Jo)' }
actions = [{ type = "add_mailbox", mailbox = "Amazon" }, { type = "add_mailbox", mailbox = "inbox" }, { type = "flag" }]
stop = true
[[step]]
action = { type = "mark_read" }
"#);
        let mut v: Vars = HashMap::new();
        v.insert("text".into(), vec!["Refund on order 100-0000001-0000001\nHello Pat".into()]);
        let (e, _) = run(&route, &mut v, &mut st, &mut mb).unwrap();
        assert_eq!(e.labels, vec!["add_mailbox Amazon", "add_mailbox inbox", "flag", "stop"]);
        assert_eq!(e.patch(), serde_json::json!({"mailboxIds/id-Amazon": true, "mailboxIds/id-inbox": true, "keywords/$flagged": true}));

        // unknown order: falls through to the last step
        let mut v: Vars = HashMap::new();
        v.insert("text".into(), vec!["Refund on order 100-9999999-9999999".into()]);
        let (e, _) = run(&route, &mut v, &mut st, &mut mb).unwrap();
        assert_eq!(e.labels, vec!["mark_read"]);

        // persisted only after commit
        let mut fresh = Stores::new(cfg.to_str().unwrap());
        assert!(fresh.get("amazon-orders", "100-0000001-0000001").is_none());
        st.commit().unwrap();
        let mut fresh = Stores::new(cfg.to_str().unwrap());
        assert_eq!(fresh.get("amazon-orders", "100-0000001-0000001").as_deref(), Some("Alex"));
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
        let body = "Arriving\n\n\n\nAlex - SPRINGFIELD, IL\n\nOrder #\n100-0000002-0000002\n\nGrand Total\n\nSam - SHELBYVILLE, IL\n\nOrder #\n100-0000003-0000003\n";
        let mut v: Vars = HashMap::new();
        v.insert("body".into(), vec![body.into()]);
        let mut st = Stores::new("/nonexistent/rules.toml");
        let mut mb = |k: &str, _c: bool| -> Result<String, String> { Ok(k.to_string()) };
        run(&s, &mut v, &mut st, &mut mb).unwrap();
        assert_eq!(st.get("o", "100-0000002-0000002").as_deref(), Some("Alex"));
        assert_eq!(st.get("o", "100-0000003-0000003").as_deref(), Some("Sam"));
    }

    #[test]
    fn move_then_add() {
        let s = steps(r#"
[[step]]
actions = [{ type = "archive" }, { type = "add_mailbox", mailbox = "Amazon" }, { type = "add_keyword", keyword = "$Routed" }]
"#);
        let mut st = Stores::new("/nonexistent/rules.toml");
        let mut mb = |k: &str, _c: bool| -> Result<String, String> { Ok(format!("id-{k}")) };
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

    #[test]
    fn map_cases_and_default() {
        let s = steps(r#"
[[step]]
map = { var = "person", to = "who", default = "Pat", cases = [
  { matches = '^Alex\b', value = "Alex" },
  { matches = '^(Sam|Samantha)\b', value = "Sam" },
  { matches = '^Skip', value = "" } ] }
"#);
        let mut st = Stores::new("/nonexistent/rules.toml");
        let mut mb = |k: &str, _c: bool| -> Result<String, String> { Ok(k.to_string()) };
        let mut v: Vars = HashMap::new();
        v.insert("person".into(), vec!["Alex Smith".into(), "Samantha Q".into(), "Alex".into(), "Chris".into(), "Skipper".into()]);
        run(&s, &mut v, &mut st, &mut mb).unwrap();
        assert_eq!(v["who"], vec!["Alex", "Sam", "Pat"]);
        let mut v: Vars = HashMap::new();
        run(&s, &mut v, &mut st, &mut mb).unwrap();
        assert_eq!(v["who"], vec!["Pat"]);
    }

    #[test]
    fn folders_per_value_and_forward() {
        let s = steps(r#"
[[step]]
action = { type = "add_mailbox", mailbox = "Shop/{who}", create = true }
[[step]]
action = { type = "forward", to = "{fwd}", from = "me@example.com" }
"#);
        let mut st = Stores::new("/nonexistent/rules.toml");
        let asked = std::cell::RefCell::new(vec![]);
        let mut mb = |k: &str, c: bool| -> Result<String, String> { asked.borrow_mut().push((k.to_string(), c)); Ok(format!("id-{k}")) };
        let mut v: Vars = HashMap::new();
        v.insert("who".into(), vec!["Alex".into(), "Sam".into()]);
        v.insert("fwd".into(), vec!["a@example.com".into(), "b@example.com, a@example.com".into()]);
        let (e, _) = run(&s, &mut v, &mut st, &mut mb).unwrap();
        assert_eq!(*asked.borrow(), vec![("Shop/Alex".to_string(), true), ("Shop/Sam".to_string(), true)]);
        assert_eq!(e.forwards, vec![("a@example.com".to_string(), "me@example.com".to_string()), ("b@example.com".to_string(), "me@example.com".to_string())]);
        assert!(e.labels.contains(&"forward to b@example.com".to_string()));
        // nothing to forward to: no forward
        let mut v: Vars = HashMap::new();
        v.insert("who".into(), vec!["Alex".into()]);
        let (e, _) = run(&s, &mut v, &mut st, &mut mb).unwrap();
        assert!(e.forwards.is_empty());
    }

    #[test]
    fn lookup_collects_every_hit() {
        let s = steps(r#"
[[step]]
lookup = { store = "o", key = "{order}", var = "person" }
"#);
        let mut st = Stores::new("/nonexistent/rules.toml");
        st.put("o", "1", "Alex", 3600);
        st.put("o", "2", "Sam", 3600);
        st.put("o", "3", "Alex", 3600);
        let mut mb = |k: &str, _c: bool| -> Result<String, String> { Ok(k.to_string()) };
        let mut v: Vars = HashMap::new();
        v.insert("order".into(), vec!["1".into(), "2".into(), "3".into(), "4".into()]);
        run(&s, &mut v, &mut st, &mut mb).unwrap();
        assert_eq!(v["person"], vec!["Alex", "Sam"]);
    }

    #[test]
    fn forward_except_and_headers() {
        let s = steps(r#"
[[step]]
extract = { var = "already", from = "header:X-Forwarded-To", all = true, regex = '([^\s,<>;]+@[^\s,<>;]+)' }
[[step]]
action = { type = "forward", to = "{fwd}", except = "{already}", from = "me@example.com" }
"#);
        assert_eq!(header_names(&s), vec!["X-Forwarded-To"]);
        let mut st = Stores::new("/nonexistent/rules.toml");
        let mut mb = |k: &str, _c: bool| -> Result<String, String> { Ok(k.to_string()) };
        let mut v: Vars = HashMap::new();
        v.insert("fwd".into(), vec!["a@example.com".into(), "B@example.com".into()]);
        v.insert("header:X-Forwarded-To".into(), vec!["<b@example.com>".into()]);
        let (e, _) = run(&s, &mut v, &mut st, &mut mb).unwrap();
        assert_eq!(e.forwards, vec![("a@example.com".to_string(), "me@example.com".to_string())]);
        assert!(e.labels.contains(&"skip B@example.com (already sent)".to_string()));
    }
}
