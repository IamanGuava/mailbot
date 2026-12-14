# mailbot

A tiny self-hosted mail janitor written in Rust. It runs **schedule- and age-based rules** on your mailbox, such as "mark Inbox mail as read after 7 days" or "archive read newsletters after 30 days", the things mail-server filters can't do because they only act when a message arrives. With **steps**, a rule can also read each email, pull values out of it, remember them between runs and act on what it finds, such as "learn which person each order number belongs to, then file later refund emails for that order by person". All of it is configured in `rules.toml`, no code changes.

- Static musl binary (~4 MB), `FROM scratch` image, a few MB of RAM while idle
- Providers: **Fastmail (JMAP)** and **any IMAP server** with an app password (Gmail, Yahoo, iCloud, Outlook/Hotmail, generic)
- Rules in one TOML file with a cron schedule per rule and a `dry_run` switch
- Hot reload: edit the file (or use the web UI) and it applies within ~10 s
- Built-in web UI: syntax-highlighted editor, Validate, Dry run (counts and sample subjects), Format, Save (keeps a `.bak`), and **Run now**
- Self-maintaining: heartbeat healthcheck, restart policy, small rotating logs
- Per-email **steps** (Fastmail/JMAP): extract with regex, remember/lookup in small persistent stores, `when` conditions, several actions per email, `once` so each email is handled one time
- One log line per run: `run rule=... action=... matched=N changed=M dry_run=bool ms=...`

## Docker Compose quick start
1. Clone and enter the repo:
```
git clone https://github.com/IamanGuava/mailbot.git && cd mailbot
mkdir config && cp rules.example.toml config/rules.toml
cp .env.example .env && chmod 600 .env     # then edit .env (see "Providers")
```
2. Edit `config/rules.toml`. Keep `dry_run = true` on the first run.
3. Start it (the container user needs write access to `./config`; set `PUID`/`PGID` in `.env` if yours aren't 1000):
```
docker compose up -d
docker compose logs -f mailbot             # shows "next run ..." per rule
docker compose run --rm mailbot /mailbot --config /config/rules.toml --once --dry-run   # try it now
```
4. Open http://localhost:8946/ for the web UI.

The included [`compose.yaml`](compose.yaml) is the template. It pulls the prebuilt image `ghcr.io/iamanguava/mailbot:latest` (built by GitHub Actions on every push to `main`) and runs a small Watchtower container that checks for a new `:latest` every 6 hours and restarts mailbot on it, so updates arrive on their own. It also sets a `.env` file, a `./config` volume, a healthcheck, `restart: unless-stopped`, and binds the UI port to localhost. Prefer to build it yourself? Replace the `image:` line with `build: https://github.com/IamanGuava/mailbot.git` and drop the Watchtower service. `Dockerfile.prebuilt` wraps an already-built static binary (`bin/mailbot`).

## Providers
Select with `PROVIDER` in `.env`.

| `PROVIDER` | Protocol | Needs |
|---|---|---|
| `fastmail` (default) | JMAP | `FASTMAIL_API_TOKEN` |
| `imap` | IMAP (TLS, port 993) | `IMAP_HOST`, `IMAP_USER`, `IMAP_PASSWORD`, optional `IMAP_PORT` |
| `gmail`, `yahoo`, `icloud`, `outlook` | IMAP presets | `IMAP_USER`, `IMAP_PASSWORD` (host preset; `IMAP_HOST` overrides) |

Presets: Gmail `imap.gmail.com`, Yahoo `imap.mail.yahoo.com`, iCloud `imap.mail.me.com`, Outlook/Hotmail `outlook.office365.com`. Always use an **app password**, never your normal password, and never commit `.env`.

### App-password setup
- **Fastmail (JMAP):** [Settings > Privacy & Security > Integrations > API tokens](https://app.fastmail.com/settings/security/tokens) > New API token with **Mail** access (read/write). Put it in `FASTMAIL_API_TOKEN`. (Alternatively an app password from [Fastmail's app passwords page](https://app.fastmail.com/settings/security/devicekeys/new) with `PROVIDER=imap` and `IMAP_HOST=imap.fastmail.com`.)
- **Gmail:** turn on 2-Step Verification, then create an app password at [myaccount.google.com/apppasswords](https://myaccount.google.com/apppasswords). `IMAP_USER` is your full address. [Google's help](https://support.google.com/accounts/answer/185833).
- **Yahoo:** [Account security](https://login.yahoo.com/account/security) > Generate app password. [Yahoo's help](https://help.yahoo.com/kb/SLN15241.html).
- **iCloud:** [account.apple.com](https://account.apple.com/) > Sign-In and Security > App-Specific Passwords. `IMAP_USER` is your Apple ID email (iCloud may require just the part before @icloud.com). [Apple's help](https://support.apple.com/102654).
- **Outlook / Hotmail:** [account.live.com/proofs/AppPassword](https://account.live.com/proofs/AppPassword) (needs two-step verification). Microsoft has been retiring password-based IMAP for personal accounts and doesn't support it for most work/school accounts, so this may not work for you; OAuth is not implemented.
- **Other IMAP:** set `PROVIDER=imap` with your host, user and an app/specific password if the provider offers one.

IMAP notes: only implicit TLS (port 993) is supported, not STARTTLS. `older_than`/`newer_than` use IMAP's date-only `BEFORE`/`SINCE` (day granularity, based on the message's internal date). `from`, `to` and `subject_contains` must be ASCII and use IMAP SEARCH substring matching. Mailbox names are matched case-insensitively; roles (`archive`, `trash`, `sent`, `junk`, `drafts`) use the server's special-use flags, and `archive` falls back to Gmail's "All Mail". Moves use `MOVE`, or `COPY` + `\Deleted` + `UID EXPUNGE` when the server has `UIDPLUS`. **The IMAP backend has only been tested for connection and login-failure handling, not against live accounts. Always start with `dry_run = true`.**

## Config reference (`rules.toml`)
```toml
timezone   = "America/Chicago"   # IANA zone for the cron schedules
chunk_size = 500                 # messages per change batch

[[rule]]
name     = "inbox-unread-older-than-7d-mark-read"   # unique
schedule = "0 4 * * *"           # 5-field cron: minute hour day-of-month month day-of-week
dry_run  = false                 # true = report only
# enabled = false                # switch off without deleting
# limit   = 5000                 # max messages touched per run

[rule.filter]                    # all optional, ANDed
mailbox  = "Inbox"               # name, role (inbox, archive, trash...) or provider mailbox id
unread   = true                  # true = unread only, false = read only
older_than = "7d"                # m / h / d / w
# newer_than = "30d"
# flagged  = false
# from = "news@example.com"
# to = "me+shopping@example.com"
# subject_contains = "receipt"

[rule.action]
type = "mark_read"               # mark_read | mark_unread | flag | unflag | move | archive | add_mailbox | remove_mailbox | add_keyword | remove_keyword
# mailbox = "Receipts"           # required for move
```
Per-email logic (extract, remember, lookup, conditions): see [Steps](#steps-per-email-logic). Unknown keys are rejected, so typos are caught on Validate/Save. If the file is invalid at runtime, the last good rules keep running and the error is logged.

| Action | Fastmail (JMAP) | IMAP |
|---|---|---|
| `mark_read` / `mark_unread` | `$seen` keyword | `\Seen` flag |
| `flag` / `unflag` | `$flagged` keyword | `\Flagged` flag |
| `move` | change mailbox membership | `MOVE` (or COPY + delete) |
| `archive` | move to the Archive mailbox | move to the Archive / All Mail folder |

More examples:
```toml
[[rule]]                         # archive read newsletters after 30 days
name = "archive-old-read-newsletters"
schedule = "30 4 * * *"
[rule.filter]
mailbox = "Inbox"
unread = false
older_than = "30d"
from = "newsletter"
[rule.action]
type = "archive"

[[rule]]                         # weekly: file old receipts into a folder (Sundays 05:00)
name = "receipts-to-folder"
schedule = "0 5 * * 0"
[rule.filter]
mailbox = "Inbox"
subject_contains = "receipt"
older_than = "14d"
flagged = false
[rule.action]
type = "move"
mailbox = "Receipts"
```

## Steps (per-email logic)
A rule with `[[rule.step]]` blocks reads every matched email and runs its steps in order, top to bottom, for that email. Steps need the Fastmail (JMAP) provider. A rule with steps has no `[rule.action]`; actions go inside steps.

Each step does one thing, optionally only `when` its conditions hold:

| Step | What it does |
|---|---|
| `extract = { var = "order", regex = '...' }` | first regex match (group 1 if the regex has one) into a variable; `all = true` keeps every match; `from` picks the text to search (default `text`) |
| `extract = { regex = '(?P<person>...)...(?P<order>...)', all = true }` | named groups: one variable per group, matches kept in step (the n-th order goes with the n-th person) |
| `remember = { store = "orders", key = "{order}", value = "{person}", keep = "180d" }` | saves key → value in `state/<store>.json` next to `rules.toml`; with several keys and the same number of values they are paired up |
| `lookup = { store = "orders", key = "{order}", var = "person" }` | reads a remembered value into a variable (tries every value of `{order}`) |
| `set = { var = "label", value = "Order {order}" }` | sets a variable from a template |
| `map = { var = "person", to = "who", default = "Pat", cases = [{ matches = '^(Sam\|Samantha)', value = "Sam" }] }` | turns each value into another: first matching case wins; no match (or no value at all) gives `default`, or keeps the value when there is no default; a case with `value = ""` drops it |
| `action = { type = "flag" }` or `actions = [ ... ]` | changes this email; several actions are merged into one change |
| `stop = true` | ends the steps for this email (can sit next to `action(s)`) |

Built-in variables: `text` (subject + body), `subject`, `body` (plain text; HTML is converted), `from` (address), `from_name`, `to` (To and Cc addresses), `received` (time received, RFC 3339). Any header can be read as `header:Name` (for example `extract = { from = "header:X-Forwarded-To", ... }`); only the headers your steps name are fetched, one value per occurrence.

A variable can hold several values (an email with two orders). `{var}` in a template joins them with `/`, except in `add_mailbox`, `remove_mailbox` and `forward`, which act once per value: `mailbox = "Shop/{who}"` with `who` = Ann and Sam adds both `Shop/Ann` and `Shop/Sam`.

Conditions: `when = { var = "person", matches = '^(Ann|Bob)' }`, or a list `when = [ {...}, {...} ]` (all must hold). Each condition takes one or more of `exists = true|false`, `equals = "..."` (case-insensitive), `matches = 'regex'`, `not_matches = 'regex'`. Regexes are case-insensitive; write them in single quotes so backslashes stay as typed.

Actions (rules and steps): `mark_read`, `mark_unread`, `flag`, `unflag`, `move`, `archive`, `add_mailbox` / `remove_mailbox` (keep other folders; `mailbox =` name, role or id), `add_keyword` / `remove_keyword` (`keyword =`). A plain rule can list several with `actions = [ ... ]`.

Mailbox paths: `mailbox = "Shop/Ann"` walks folders by name (the first part may also be a role or an id). In steps, `create = true` on `move` / `add_mailbox` creates missing folders on a real run; a dry run only shows `new:Shop/Ann`.

Forwarding (steps only, Fastmail): `action = { type = "forward", to = "{fwd}", from = "me@example.com" }` sends a copy of the email (as "Fwd: …", original text and HTML included) to each address in `to`; an empty `to` sends nothing. `except = "{already}"` leaves out addresses that something else (a Sieve `redirect` that adds a header, say) has already sent it to. `from` must be one of your Fastmail sending identities (an exact address or a `*@domain` identity), and the API token needs the Email submission permission. A rule that forwards must have `once = true`; each address is recorded the moment it is sent, so an email is never forwarded twice to the same address, and a failed send is retried on the next run. Pair it with `received_after` so turning it on doesn't forward old mail.

Rule options: `once = true` handles each email only one time (ids kept in `state/_seen-<rule>.json` for 400 days), so a frequent schedule with a wide `newer_than` never repeats work. Extra filters: `from_any`, `to_any`, `subject_any` (lists, any may match), `body_contains`, `has_keyword`, `not_keyword`, `received_after` / `received_before` (`"2026-01-31"` = midnight in `timezone`, or a full RFC 3339 time).

Backlogs: with `once = true` and `limit`, each run takes the next `limit` unhandled emails, oldest first, so a rule with no date filter works through all old mail over several runs. Progress is saved every 20 emails.

Dry runs (UI or `--dry-run`) run the steps and show, per email, the variables and the actions they would take; nothing is changed or saved. Rules run in file order, and a later rule sees what an earlier rule remembered in the same run, also in a dry run.

Example: route name-less emails (refunds, payment notices) by the person their order number was shipped to.
```toml
[[rule]]                          # 1. learn: "Ann - SPRINGFIELD, IL" + "Order # 111-...": remember order -> Ann
name = "orders-learn"
schedule = "*/10 * * * *"
once = true
[rule.filter]
newer_than = "120d"               # first run learns from the last 120 days
to_any = ["shop@example.com"]
from_any = ["auto-confirm@amazon.com", "shipment-tracking@amazon.com", "order-update@amazon.com"]
[[rule.step]]
extract = { from = "body", all = true, regex = '(?m)^\s*(?P<person>[A-Za-z][A-Za-z.-]*(?: [A-Za-z][A-Za-z.-]*){0,3})\s+-\s+[A-Za-z .-]+,\s*[A-Za-z]{2}\s*\n\s*Order\s*#\s*:?\s*(?P<order>\d{3}-\d{7}-\d{7})' }
[[rule.step]]
when = { var = "order", exists = true }
remember = { store = "orders", key = "{order}", value = "{person}", keep = "180d" }

[[rule]]                          # 2. route: a refund for Ann's order goes to her folder, Inbox, flagged
name = "orders-route"
schedule = "*/10 * * * *"
once = true
[rule.filter]
newer_than = "2d"
to_any = ["shop@example.com"]
from_any = ["return@amazon.com", "payments-messages@amazon.com"]
[[rule.step]]
extract = { var = "order", all = true, regex = '\b(\d{3}-\d{7}-\d{7})\b' }
[[rule.step]]
lookup = { store = "orders", key = "{order}", var = "person" }
[[rule.step]]
when = { var = "person", matches = '^Ann\b' }
actions = [{ type = "add_mailbox", mailbox = "Ann" }, { type = "add_mailbox", mailbox = "inbox" }, { type = "flag" }]
```
Example: file every shop email into a folder per person and forward new ones to that person.
```toml
[[rule]]                          # every email ever: Shop/<name>, folders made as needed
name = "shop-sort"
schedule = "*/10 * * * *"
once = true
limit = 300
[rule.filter]
to_any = ["shop@example.com"]
[[rule.step]]
extract = { var = "order", all = true, regex = '\b(\d{3}-\d{7}-\d{7})\b' }
[[rule.step]]
lookup = { store = "orders", key = "{order}", var = "person" }
[[rule.step]]
map = { var = "person", to = "who", default = "Pat", cases = [{ matches = '^Ann\b', value = "Ann" }, { matches = '^Sam', value = "Sam" }] }
[[rule.step]]
action = { type = "add_mailbox", mailbox = "Shop/{who}", create = true }

[[rule]]                          # from Jan 31 on: forward to the person, keep mine in the Inbox
name = "shop-forward"
schedule = "*/10 * * * *"
once = true
dry_run = true                    # check the dry run first
[rule.filter]
to_any = ["shop@example.com"]
received_after = "2026-01-31"
[[rule.step]]
extract = { var = "order", all = true, regex = '\b(\d{3}-\d{7}-\d{7})\b' }
[[rule.step]]
lookup = { store = "orders", key = "{order}", var = "person" }
[[rule.step]]
map = { var = "person", to = "fwd", default = "pat@example.net", cases = [{ matches = '^Me\b', value = "" }, { matches = '^Sam', value = "sam@example.net" }] }
[[rule.step]]
action = { type = "forward", to = "{fwd}", from = "me@example.com" }
```

The web UI's `GET /memory` lists the stores and how many entries each holds.

## Web UI
`http://localhost:8946/` (env `MAILBOT_UI_PORT`, `0` disables).
- Editor with TOML syntax highlighting, line numbers, Tab indent.
- **Validate** (error shown with its line), **Dry run** (counts per rule plus 5 oldest sample subjects, changes nothing), **Format** (tidies spacing, keeps comments, editor only), **Save** (validates, writes atomically, keeps `rules.toml.bak`).
- **Run now** per saved rule and **Run all now**: a real run of the *saved* rules after a confirm dialog, with matched/changed counts. Runs never overlap scheduled runs.
- **There is no authentication.** It can change your mail. Keep it on localhost or a trusted LAN, or put it behind a reverse proxy with auth. Never expose it to the internet.

## CLI
```
mailbot --config rules.toml --once --dry-run   # report only
mailbot --config rules.toml --once             # run all rules once and exit
mailbot --config rules.toml --once --rule NAME # one rule
mailbot --config rules.toml                    # daemon: scheduler + web UI
mailbot --health                               # exit 0 if the heartbeat is < 120 s old (Docker healthcheck)
```
Environment variables: see [`.env.example`](.env.example).

## Build from source
```
cargo build --release --target x86_64-unknown-linux-musl   # set CC_x86_64_unknown_linux_musl=gcc if there is no musl-gcc
```
rustls with the ring provider, no OpenSSL.

---
Made with the use of AI agents
