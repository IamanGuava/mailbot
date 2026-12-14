# mailbot

A tiny self-hosted mail janitor written in Rust. It runs **schedule- and age-based rules** on your mailbox, such as "mark Inbox mail as read after 7 days" or "archive read newsletters after 30 days", the things mail-server filters can't do because they only act when a message arrives.

- Static musl binary (~4 MB), `FROM scratch` image, a few MB of RAM while idle
- Providers: **Fastmail (JMAP)** and **any IMAP server** with an app password (Gmail, Yahoo, iCloud, Outlook/Hotmail, generic)
- Rules in one TOML file with a cron schedule per rule and a `dry_run` switch
- Hot reload: edit the file (or use the web UI) and it applies within ~10 s
- Built-in web UI: syntax-highlighted editor, Validate, Dry run (counts and sample subjects), Format, Save (keeps a `.bak`), and **Run now**
- Self-maintaining: heartbeat healthcheck, restart policy, small rotating logs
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
type = "mark_read"               # mark_read | mark_unread | flag | unflag | move | archive
# mailbox = "Receipts"           # required for move
```
Unknown keys are rejected, so typos are caught on Validate/Save. If the file is invalid at runtime, the last good rules keep running and the error is logged.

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
