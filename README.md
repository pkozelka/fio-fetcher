# fio-fetcher

CLI to fetch Czech FIO banka transactions via their REST API and store them locally or in Google Sheets. Designed for cron-based automated transaction retrieval.

## Features

- Fetches account transactions from FIO Banka REST API
- Supports date range queries (`--from-date` / `--to-date`) and auto-resume from last known transaction
- Stores transactions as JSONL files organized by year/month
- Incremental runs — only downloads new transactions (`--from-date auto`)
- Plain text or JSON output (`--json` flag)
- Environment variable support for tokens (cron-friendly)
- Multi-account support via config file (`list-accounts` subcommand)
- **Google Sheets storage** (feature-gated) — stores transactions in a Google Sheets spreadsheet with year tabs

## Reliable local history sync

Use a **read-only** token in a private file, never pass it as a CLI value or put
it in this repository. For the persistent local archive use:

```sh
umask 077
mkdir -p .data
fio-fetcher sync --account "$FIO_ACCOUNT" \
  --token-file "$FIO_TOKEN_FILE" --data-dir .data --jsonl
```

By default the first sync requests the latest 90 calendar dates including today,
using Prague time. Later runs use recorded **successful date ranges**, not the
date of the last transaction, and re-read the most recent 7 dates. An empty
successful range still counts as covered. Malformed or rejected responses do
not advance coverage, and overlapping transaction IDs are not duplicated.
SQLite stores the exact response and movement rows together; the optional
JSONL file is derived and is rewritten atomically. Use a single private archive
directory per account, and do not run another client on the same token in
parallel. Progress output contains only counts and date ranges.

To request older data, wait until the owner unlocks history in Fio, then use
`--historical --from-date YYYY-MM-DD` (see the
[Fio API manual](https://www.fio.cz/docs/cz/API_Bankovnictvi.pdf#page=4)).
The archive records each covered window separately; after the unlock expires,
repeat with the same date range and it will resume without assuming success.
Exit 4 means part of the requested date range was outside the accessible
window and has not been covered. No banking write endpoints are used.

```sh
cargo test --locked --test cli
```

## Importing an Internetbanking CSV

Keep the original file under the private data directory, with its bank-exported
filename. Run:

```sh
fio-fetcher import-csv --data-dir .data --csv "$FIO_CSV" \
  --account "$FIO_ACCOUNT" --label "$FIO_LABEL"
```

Rows live in `csv_movements` and retain their original fields and row numbers;
`csv_sources` tracks their file checksum. `csv_originals` retains exact source bytes for new imports and matching re-imports. Re-importing the same bytes adds no
rows. Visually identical rows are preserved within an export. CSV rows are not
treated as bank-identified API transactions, cannot prove date range coverage,
and are not merged or deduplicated across separate CSV sources. Keep multiple
potentially overlapping sources separate until they can be reconciled.

## Private archive commands

Use one directory and the original account spelling per account. A second
zero-padded spelling in that directory is rejected. The private
commands need no optional Cargo feature. The empty `filesystem` feature is
retained for compatibility. Only Google storage needs `gdrive`. Local commands require Unix file permissions, system Europe/Prague zoneinfo and
Rust 1.89 or newer to build. Each writer takes the same nonblocking
`ACCOUNT.lock`. Sync and statement requests share the persistent 31-second
interval. Run them sequentially. The legacy `fetch-account` storage backends
have independent state and should never run concurrently on the same token.

```sh
fio-fetcher migrate --account "$FIO_ACCOUNT" --data-dir .data
fio-fetcher export-jsonl --account "$FIO_ACCOUNT" --data-dir .data
```

Both commands work offline against an existing SQLite file. Opening an archive
also migrates it automatically. Schema version 1 adds text columns for exact
amount, currency, VS, SS, counter_account, counter_account_name, bank_code,
message, comment and booking_date. The API table also has instruction_id.
Missing data remains NULL. Use decimal arithmetic on amount strings.
Movement IDs (22) are unique within each account. Instruction IDs (17) may
repeat. The date comes from column 0 or CSV Datum. Currency comes only from
14, even for old events whose envelope mistakenly copied 2. Columns 2, 3 and
10 describe the counterparty, 5 and 6 are VS and SS, 16 and 25 remain
separate. See the [Fio JSON example](https://www.fio.cz/docs/cz/API_Bankovnictvi.pdf#page=27).

Migration checks the account and bank in stored API period headers before
binding a legacy database to its account. Migration retains event JSON, CSV fields, coverage and original response bytes.
Changed windows retain their earlier bytes in `period_revisions`. JSONL
contains API events ordered by date and movement ID, with corrected currency
and string amounts. Archive commands never need the legacy TOML config.

## Monthly statements

Run `fio-fetcher statements --account "$FIO_ACCOUNT" --data-dir .data
--catalog "$FIO_CATALOG" --token-file "$FIO_TOKEN_FILE"` once per monitored
account. Install Poppler at `/usr/bin/pdftotext`. Supply a private JSON catalog
(mode 0600) based on the issuer's list of statements. See the
[synthetic example](examples/statement-catalog.json). Maintain this list
as statements are issued. The [by-id endpoint](https://www.fio.cz/docs/cz/API_Bankovnictvi.pdf#page=7)
uses the annual statement number. Omit unknown months. Enter an
`unavailable` reference only for explicit issuer confirmation of absence.
Supply the issuer reference and confirmation date in the `unavailable` object.
The operator verifies the evidence against the issuer. Free-form errors and
HTTP statuses are rejected as absence entries. A subsequent issued number
supersedes the absence. An empty transaction month, including December,
says nothing about whether an official statement exists.

The newest missing catalog entry is eligible from day 3 of the following
month in Prague. A durable reservation limits attempts to one per account
per local date, including crashes and errors. The parser checks PDF structure
and requires a unique labeled account with /2010 and full calendar date range
on page one. Unrecognized layouts fail closed. Original bytes are in
`statements.original`. Inspect `statement_attempts` for retries and
`statement_unavailable` for confirmed gaps. HTTP failures, including 404,
never prove absence. See the [Fio error descriptions](https://www.fio.cz/docs/cz/API_Bankovnictvi.pdf#page=54).
A failed newest entry remains pending for the next day.

For isolated testing, replace `--token-file` with `--response-file PATH` on
sync or statements. This disables networking and consumes one local response.
Use only a disposable private directory. Successful replays write real coverage
or statement state there.

## Cutover and rollback

1. Build with `cargo build --release --locked` and run `cargo test --locked`.
   Test the optional backend separately with `cargo test --locked --features gdrive`.
2. With writers stopped, keep a consistent private backup of each archive
   and its derived files. Rehearse migration twice on a copy. Check
   `PRAGMA integrity_check`, row counts, date coverage, IDs, raw payloads,
   and export ordering before authorizing any live runs.
3. Compare the approved transaction and statement smoke tests with the bank
   records, including the PDF header and exact original bytes. Only then change
   the scheduled command. The new sync and CSV commands accept the old flags.
4. For rollback, stop new writers, preserve any post-cutover data separately,
   and restore the complete pre-migration snapshot with the prior executable
   and schedule. The old positional inserts are incompatible with added columns.
   Reconcile newer data before resuming.

## Installation

### From source

```bash
git clone https://github.com/pkozelka/fio-fetcher.git
cd fio-fetcher
make install
```

### Using Cargo

```bash
cargo install --git https://github.com/pkozelka/fio-fetcher.git
```

### With Google Sheets support

```bash
cargo install --git https://github.com/pkozelka/fio-fetcher.git --features gdrive
```

## Prerequisites

- For live access, a FIO Banka API token (available in your FIO internet banking under Settings → API)
- For Google Sheets storage: a Google Workspace service account JSON key file

## Configuration

### Single account (CLI flags)

Prefer a private config entry or the environment. Avoid credentials in process arguments.

```bash
fio-fetcher fetch-account 2301234567 --from-date 2024-01-01
```

### Multi-account config file

Create `~/.config/fio-fetcher/config.toml`:

```toml
[[accounts]]
name = "Personal"
account_id = "2301234567"
token = "your-fio-api-token-here"

[[accounts]]
name = "Business"
account_id = "2309876543"
token = "another-fio-api-token-here"
```

Then use `list-accounts` or pass the account ID:

```bash
fio-fetcher list-accounts
fio-fetcher fetch-account 2301234567 --from-date auto
```

When using the config file, the token is read from the config (no `--token` needed).

### Environment variables

```bash
export FIO_TOKEN=your-fio-api-token
export FIO_FROM_DATE=2024-01-01
export FIO_TO_DATE=2024-12-31
fio-fetcher fetch-account 2301234567
```

## Usage

### Fetch transactions (filesystem storage)

```bash
fio-fetcher fetch-account 2301234567 \
  --from-date 2024-01-01 \
  --to-date 2024-12-31 \
  --message-dir ./transactions
```

### Fetch only new transactions (incremental)

```bash
fio-fetcher fetch-account 2301234567 \
  --from-date auto
```

The `auto` start date includes the latest stored date and skips known movement IDs.

### Fetch with Google Sheets storage

```bash
fio-fetcher fetch-account 2301234567 \
  --from-date auto \
  --storage gdrive \
  --gdrive-credentials ./google-credentials.json \
  --gdrive-folder "Fio/2301234567"
```

### JSON output

```bash
fio-fetcher fetch-account 2301234567 --json
```

### List configured accounts

```bash
fio-fetcher list-accounts
```

## CLI Reference

### `fetch-account <ACCOUNT-ID> [options]`

| Flag | Env var | Default | Description |
|------|---------|---------|-------------|
| `--token` | `FIO_TOKEN` | from config | FIO Banka API token |
| `--from-date` | `FIO_FROM_DATE` | `auto` | Start date (YYYY-MM-DD) or `auto` to resume |
| `--to-date` | `FIO_TO_DATE` | today | End date (YYYY-MM-DD) |
| `--limit` | — | `0` | Max transactions to process (0 = unlimited) |
| `--storage` | `FIO_STORAGE` | `filesystem` | Storage backend: `filesystem` or `gdrive` |
| `--message-dir` | `FIO_MESSAGE_DIR` | XDG data dir | Local storage directory |
| `--gdrive-credentials` | `FIO_GDRIVE_CREDENTIALS` | `./google-credentials.json` | Service account JSON path |
| `--gdrive-folder` | `FIO_GDRIVE_FOLDER` | `Fio/{ACCOUNT_ID}` | Google Drive folder spec |
| `--gdrive-impersonate` | `FIO_GDRIVE_IMPERSONATE` | — | Domain-wide delegation user |
| `--json` | — | `false` | Output as JSON |
| `-v` / `-vv` | — | warn | Verbosity level |

### `list-accounts [options]`

Lists all accounts from `~/.config/fio-fetcher/config.toml`.

## Storage Layout

### Filesystem

```
transactions/
└── 2301234567/                  # Account ID
    ├── index.json                # Account metadata
    ├── 2024/
    │   ├── 2024-01.jsonl         # One JSON line per transaction
    │   ├── 2024-02.jsonl
    │   └── ...
    └── 2025/
        └── 2025-01.jsonl
```

Each line in the JSONL file is a JSON object with all transaction fields.

### Google Sheets

- **Overview tab**: Account info header, balance, last sync date
- **Year tabs** (e.g. "2024"): columns A-I = Date, Amount, Currency, Counter Account, Counter Account Name, VS, KS, SS, Comment

## FIO Banka API

The FIO Banka REST API (v1) provides read-only access to account transactions.

| Endpoint | Purpose |
|----------|---------|
| `periods/{token}/{from}/{to}/transactions.json` | Transactions by date range |
| `by-id/{token}/{year}/{id}/transactions.pdf` | Original official statement |

- **Base URL**: `https://fioapi.fio.cz/v1/rest/`
- **Token**: 64-character string, per-account, available in FIO internet banking
- **Rate limit**: Minimum 30 seconds between requests per token

## Development

```bash
make build           # Build release binary
make test            # Run local tests
make check           # Run clippy
make clean           # Clean build artifacts
make install         # Install to ~/.local/bin/
cargo build --features gdrive
```

## License

MIT