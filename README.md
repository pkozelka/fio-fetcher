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

## Domestic CZK payments for signature

**Both commands upload to Fio by default. Add `--dry` for offline preview.**
Neither command prompts. An upload requires a named CZK profile and a
dedicated private token with payment import permission. Pass the file via
`--payment-token-file` or configure it in a separate owner-only
`payments.toml` alongside `archive.toml` (also when using `--config`).

```toml
[accounts.example]
account_id = "1000000005"
payment_token_file = "tokens/example-payments.token"
```

The account ID must match the named archive profile exactly. Relative token
paths resolve beside the configuration file. An explicit CLI path takes
precedence. Dry runs skip payment settings and credentials.
Keep it outside Git. There is no fallback to the sync token or `FIO_TOKEN`.
The bank still requires a separate signature under **Přehledy → Příkazy
k podpisu**. Review the recipient, account and due date before signing.
See [Fio API section 6](https://www.fio.cz/docs/cz/API_Bankovnictvi.pdf#page=40).
Scheduled sync never invokes these commands.

### One payment from flags

```sh
fio-fetcher payment --dry --profile example --to 107-1000000013/0800 \
  --amount 250.50 --date 2099-12-01 --vs 00012 --external-id INV-42 --comment "Test"
```

Supply `--to` and `--amount` (decimal comma or point). The optional `--date`
defaults to today in Prague. Other optional flags are `--vs`, `--ks`, `--ss`,
`--message`, `--external-id` and `--comment`. Arguments can appear in process lists and
shell history. For sensitive fields prefer JSON and disable shell tracing.

### One payment or a batch from JSON

`payment-json` reads one UTF-8 JSON document from stdin until EOF
(default or `--input -`) or from an owner-only regular file (`--input FILE`,
mode 600). The input and generated XML are each limited to 2,000,000 bytes.
An interactive terminal is rejected as input. Use a pipe or redirection.

```sh
fio-fetcher payment-json --dry --profile example < examples/payment.json
fio-fetcher payment-json --dry --profile example --input orders.json --export-xml review.xml
```

The [single order](examples/payment.json) and [batch](examples/payment-batch.json)
are synthetic. Use a matching test profile for local validation.
Only `orders` is required at the root. Supply one object or a nonempty array.
The selected profile supplies the mandatory XML `accountFrom` for every order.
For scripts using multiple accounts, optionally set `account_from` to the
expected account number as a string without /2010. A mismatch fails before
upload. The token is never used to discover the source account. Unknown fields and duplicate
orders fail the entire request. Use strings for all fields inside an order.

| Field | Required | Format |
| --- | --- | --- |
| `account_to` | yes | Czech account number, optional prefix of 1–6 digits and hyphen, then 1–10 digits. Both parts must pass the checksum. |
| `bank_code` | yes | Four digits, including leading zeros |
| `currency` | yes | `CZK` |
| `amount` | yes | Positive decimal with up to 16 integer digits and 0–2 fractional digits, e.g. `"250.50"` |
| `date` | yes | `YYYY-MM-DD`, today or later in Prague |
| `vs`, `ss` | no | 1–10 digits each |
| `ks` | no | 1–4 digits |
| `message` | no | Message for the recipient, 1–140 characters |
| `external_id` | no | Case-sensitive per-order reference, unique per source account |
| `comment` | no | Sender’s own note, truncated to fit when an external ID is present |

Both text fields reject control characters. The [Fio XML type schema](https://www.fio.cz/schema/fio_xml_type.xsd)
limits comments to 140 characters even though the manual lists 255.

### Script execution

For either command, `--dry` skips credential access and network requests.
It prints one JSON object with `status: "preview"`, `count`, `total_czk` and
`xml_sha256`. Optional `--export-xml` creates a new private file only in
dry mode. Scripts should check the exit code before parsing stdout.

**Live examples** (use only with authorized orders):

```sh
fio-fetcher payment --profile example --to "$RECIPIENT" --amount "$AMOUNT" \
  --date "$DUE_DATE" --payment-token-file "$PAYMENT_TOKEN_FILE"
fio-fetcher payment-json --profile example --payment-token-file "$PAYMENT_TOKEN_FILE" \
  --confirm-sha256 "$REVIEWED_XML_SHA256" < orders.json
```

Optional `--confirm-sha256` binds either upload to the exact XML reviewed
during preview. Mismatches fail before upload. Accepted submissions return
JSON with `status`, bank `code` and `instruction_ids`. Validation errors,
rejections and uncertain outcomes exit nonzero. Never retry automatically.

### Optional external ID

Use `--external-id INV-42` or set `"external_id": "INV-42"` on individual
JSON orders. The ID is tracked in the account’s local SQLite journal.
Fio receives it only as part of the sender comment. With no note the comment
is `INV-42`. With a note it becomes `INV-42 :: Test`. The recipient message
stays separate. Avoid sensitive identifiers. The ID must be nonempty with
no surrounding whitespace. It is never shortened. The combined comment
is limited to 140 Unicode characters. With a nonblank note, leave room for
the separator and at least one note character (ID up to 135 characters).

A repeated accepted request with an ID on every order and the same set of
rendered orders returns the stored import receipt with `replayed: true`,
without submitting again. This is the original receipt, not a current
payment status query. A changed order under the same ID, an uncertain
outcome or a partial overlap blocks the entire submission. A definitive
rejection releases the reservation and preserves the previous record.
Use an explicit date for reproducible requests. Dry runs never reserve IDs.

### Results and duplicate protection

- `awaiting_signature` and `awaiting_signature_with_warning` both mean
  accepted. Review warnings in Fio. Never resend an accepted import.
- `rejected` means the bank explicitly refused the batch. Correct the
  input and preview again. Wait at least 31 seconds between submissions.
- A timeout, interruption or unclear reply leaves an unconfirmed reservation.
  Check the bank before taking further action. No automatic retry is made.

Use one private data directory per source account. Back up the separate
`ACCOUNT.payments.sqlite` journal there. It stores request fingerprints,
source provenance, times, states and returned instruction IDs. Exact orders
are reserved before sending, including across reordered or overlapping
batches. This protection is local to that journal. Modified orders and
submissions through other tools are outside its scope. There is no automatic
release after a cancellation in online banking or an ambiguous result.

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
window and has not been covered. On HTTP 422, historical sync reports
`waiting_for_unlock` and the uncovered periods with that same exit code.
No banking write endpoints are used.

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

## Named archive accounts

The private archive commands also accept `--profile NAME` instead of
`--account NUMBER --data-dir PATH`. Use `~/.config/fio-fetcher/archive.toml`
(on Linux under `$XDG_CONFIG_HOME` if set), or pass `--config PATH`.

```toml
[accounts.example]
account_id = "123"
data_dir = "/path/to/private/archive"
token_file = "tokens/example-read"
pdf_dir = "/path/to/private/statements"
```

Keep this file owner-only (`chmod 600`), since paths and account IDs are private.
Relative paths are relative to the TOML file, with no shell expansion.
`token_file` and `pdf_dir` are optional; store only paths, never token values.
Explicit `--token-file` or `--pdf-dir` overrides the corresponding setting.
`--response-file` selects offline replay and ignores the configured token file.
The older `fetch-account` and `list-accounts` commands still use their separate
legacy `config.toml`. No cron entries are installed automatically.

```sh
fio-fetcher sync --profile example --jsonl
fio-fetcher statements --profile example --from-month YYYY-MM
fio-fetcher status --profile example
fio-fetcher doctor --profile example --max-age-days 2
```

`status` reports merged coverage windows, transaction count and most recent
recorded observation. Legacy archives without saved identity report
`account_identity: unknown_legacy`. `doctor` also performs SQLite's quick integrity check
and checks a configured or explicit credential file for safe accessibility,
not its contents, validity or bank authorization. It exits nonzero for failed
checks, missing coverage or stale data. Both commands are offline, do not migrate
the database, and can also use explicit `--account` and `--data-dir`.

## Statements

Run once per monitored account with the same private data directory used by
sync. No manually maintained list is needed.

```sh
fio-fetcher statements --account "$FIO_ACCOUNT" --data-dir .data \
  --token-file "$FIO_TOKEN_FILE" --from-month YYYY-MM
```

Set `--from-month` to the earliest desired month (inclusive, default 1990-01).
The default PDF directory is `DATA_DIR/ACCOUNT/`. For a pre-existing archive,
supply `--pdf-dir PATH` pointing directly at the owner-only directory for
that account. Keep both paths consistent between runs. Poppler must be
available at `/usr/bin/pdftotext`.

### Offline coverage and balances

Run `fio-fetcher coverage --profile example --from-month 2025-01` on a
bound v1 archive. This read-only JSON report excludes the open Prague month.
It does not contact Fio, publish files or change the sync cursor.

- `api_days` counts distinct days from revalidated original API responses.
  `movements: zero` requires every day, no observed rows (including CSV and
  historical imports) and no conflicting flow evidence. A gap without rows
  stays unknown. Imported rows cannot fill gaps in API coverage.
- `pdf_covered` uses verified originals independently of transaction counts.
  `pdf_flows: zero` requires zero gross credits and debits with matching
  arithmetic. A nonzero multi-month total cannot be allocated to one month.
  An empty statement still counts as a PDF. Neither equal balances nor zero
  movements establish that a statement was never issued.
- `balances` checks opening plus credits plus signed debits against closing
  in exact hundredths. Missing totals leave arithmetic unknown. Continuity
  compares only unique immediately adjacent statements for the same account
  and currency. No amount is printed. Review mismatches, conflicts and
  `rejected_files` before relying on the inventory.

### Monthly coverage and recovery

The PDF directory is the inventory. Only direct, regular, owner-held,
single-link files named `YYYY-MM-*.pdf` are considered. Files writable by
others and symlinks are ignored. The PDF parser must find a unique labeled
account with bank code 2010 and the exact first and last days of the month
on page one. Unrecognized layouts cannot establish coverage. Existing
verified files count without a database row and are never renamed.

The scan starts with the newest eligible month. December becomes eligible
on January 3 in Europe/Prague even if there were no transactions. On days
1 and 2, the latest eligible month is two months back. A missing file is
a candidate. Only previously documented, dated issuer confirmations in
`statement_unavailable` can skip a missing month. A verified file supersedes
a conflicting absence. No HTTP status, empty period, invalid document,
discovery failure or skipped statement number establishes absence.

The account lock covers scanning, requests and publication. A reservation in
`statement_attempts` precedes the PDF GET. Even a failed request or crash
uses that Prague day's one PDF attempt. Metadata reads do not consume it.
All live requests share sync's persistent 31-second spacing. Use a single
archive per token.

HTTP 422 returns `waiting_for_unlock` (exit 0 for statements) with the
request kind, `cached` and `attempted`. This is pending work. The archive
remembers blocked by-ID requests separately for each source and identity.
The moving latest pointer can be checked again next Prague day, and a new
issue takes priority. After manually unlocking history in Fio, run the
same statements command with `--retry-locked` during the ten-minute window.
Add `--metadata-only` to avoid a PDF GET. Neither flag resets the daily cap.
Other errors still fail the command.

After validation, SQLite retains the original response bytes as a recovery
copy in `statements.original`. The writer syncs a private temporary file and
publishes it without replacement as `YYYY-MM-fio-N.pdf`, adding a numeric
suffix on collision. After interruption or loss of the file, the next scan
revalidates and restores the saved bytes locally, including pre-upgrade
originals. A file already published resolves an interrupted reservation.
An invalid recovery copy stops the run for review. Keep both the database
and the per-account directory in backups.

### Optional multi-month originals

Add `--multi-month` only to the per-account invocation that should archive
longer originals. The default remains monthly. Use `--metadata-only` first
to inspect the verified start and end dates without requesting a PDF.

For an explicit latest year and number the opt-in accepts 2–12 complete
consecutive calendar months. The official year must occur in the range.
By-id metadata must confirm the same year, number, account and bank. The
first page must also show the exact account, bank and period. A printed
statement identity must be a single matching labeled number/year pair
on the first page (for example `Výpis č. 17/2024`). Repeated, conflicting,
malformed or ambiguous recognized markers anywhere in the PDF stop publication.

When no identity is printed, the CLI accepts the original only from the
exact verified by-id PDF request. The live client requires HTTPS and HTTP
200 from the fixed Fio host and follows no redirects. A detached file
requires a matching printed identity even after metadata verification.
Once the response is verified, an existing byte-for-byte match avoids
duplicate publication. Offline responses carry separate fixture provenance.

The original and a `statement_range_receipts` row are saved atomically for
by-id responses. The SHA-256 digest binds the bytes to the account, bank,
dates, official year and number, and source. Recovery checks the receipt
and parses the saved PDF again. Locally adopted and legacy originals have
no receipt and must pass the printed identity check. The private SQLite
database is trusted. The digest detects corruption and does not protect
against someone rewriting both the original and its receipt.

The final month must meet the same Prague day-3 cutoff. A range ending
before `--from-month` is skipped. An overlapping range is kept intact.

A synthetic five-month filename is
`range-2024-01-01_2024-05-31_fio-2024-17.pdf`. Keep the generated name,
including any collision suffix. The writer never splits an original.
Both modes skip months covered by a revalidated range, including the
required by-ID receipt for a numberless original. Existing overlapping
monthly originals are preserved. No absence records are inferred.
Even a complete monthly inventory permits checking for a latest range.

The additive `statement_ranges` table stores verified identities, dates,
source, the last Prague observation day and original bytes. A verified
latest range is reused that day, including after restart. A subsequent
day needs fresh discovery to establish the latest identity. If the explicit
latest year and number match a verified original ending at least 90 days
ago, multi-month mode can reuse it without another historical metadata
request. Use `--retry-locked` to request fresh verification. A failed
lookup leaves historical availability unresolved. There is no sweep
through older IDs or inference about intervening monthly statements.
`range_present` refers only to the identified original. `prague_cutoff`
and `outside_range` spend no PDF attempt.

Both modes use the same lock, rate limiter and daily attempt row. The
range filename stem identifies a range attempt in the existing text
column. The previous monthly writer ignores range filenames and the extra
tables. The new writer rejects reuse of a range ID for a monthly original.
Opt-in runs recover missing files from verified bytes before discovery
and can adopt a file with matching printed identity after by-id confirmation.
Conflicting valid bytes require review. Keep the database and directory
together when backing up or rolling back.

### Discovery and isolated live checks

[Fio section 5.2.6](https://www.fio.cz/docs/cz/API_Bankovnictvi.pdf#page=8)
documents the read-only latest-statement request without specifying its
response encoding. The following are supported lookup hints, not a claim
about the bank's wire format.

- A plain positive number with one to three ASCII digits, including leading
  zeros. The year for a single metadata lookup comes from the newest eligible
  missing month. The number itself supplies no year.
- A four-digit year and a one-to-three-digit number in either order. The
  separator can be horizontal whitespace or one of `/`, `-`, `;`, `,`, `.`
  with optional horizontal whitespace. Numeric text is limited to 32 bytes
  after trimming outer ASCII whitespace.
- JSON with explicit `yearList` and `idList` at the top level or inside
  `accountStatement.info`.

Ambiguous layouts, zero and extra components are rejected. Diagnostics omit
response contents. Discovery never reads or changes a transaction cursor.

The [official by-id JSON header](https://www.fio.cz/docs/cz/API_Bankovnictvi.pdf#page=25)
must independently confirm the account, bank, official year and number.
Monthly discovery requires the exact first and last dates of one calendar
month in that year.
A bare number or a local hint can only authorize the exact requested gap.

For a monthly statement, when `lastStatement` explicitly names an earlier
year than the newest gap, the CLI verifies that pair by ID before limiting
the scan to the confirmed latest month. Newer verified files or database history block a conflicting
bound. SQLite records the month, year, number, Prague observation day and
source in `statement_latest`. Live and fixture observations are separate.
Only the same day's observation can narrow the scan. On the next Prague
day a newer gap requires fresh evidence. Historical mappings remain useful
for their exact months. No intervening year is presumed to have statements,
and the bound never creates absence records.

The CLI rescans from the bound down to `--from-month`, skipping verified
originals. `up_to_latest` means this range is covered through the observed
latest month. If the latest year is later than the gap's year, a verified
closed month yields `deferred` with `prague_cutoff` when too new or
`missing_annual_evidence` when the older series is unresolved. Neither
status spends a PDF attempt. Incomplete months and failed bindings stop
discovery. No ineligible PDF is requested.

A run makes at most one latest lookup, two by-id JSON lookups and one
PDF request. The second JSON lookup can check the preceding number in a
verified annual series when the latest is already archived. The dates must
match the newest remaining gap. Discovery never decrements across years
or equates numbers with months. If an older series is unresolved, supply
one private official by-id JSON response for the exact gap using
`--statement-info PATH`. For a gap below an earlier-year bound, first
establish the bound without that option on the same Prague day. The CLI
independently rechecks the supplied identity. No catalog is required.

For two authorized isolated checks, use one disposable private archive and
the same account, paths and month range on both runs.

1. Add `--metadata-only` to the command above. Check for `verified` and the
   intended month. This run can restore legacy files but cannot request a PDF.
   If the layout is unsupported, stop. For a controlled follow-up, report
   only the ordered widths of digit groups, literal separator types, any
   surrounding whitespace or quoting, and whether a four-digit group
   matches the requested year. For JSON, report only relevant field names
   and types. Do not copy response values, account identifiers, URLs,
   credentials or raw bodies. A structure alone cannot verify a statement.
   The one-off `--statement-info` fallback still requires a successful
   by-id check and needs no maintained catalog.
2. Remove `--metadata-only`. Check for `archived`, an owner-only file with
   the expected prefix, and matching account and period in the original.
   A covered range or daily limit needs no additional request.

For offline testing, replace `--token-file` with `--response-file PATH`.
Sync takes one JSON file. Statements takes a fixture directory containing
`lastStatement`, `YEAR-N.json` and `YEAR-N.pdf` as needed, where N is the
official number. Only this offline mode permits `--as-of YYYY-MM-DD` on
statements. Use disposable storage because replays write archive state.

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
| `lastStatement/{token}/statement` | Latest official statement identity hint |
| `by-id/{token}/{year}/{id}/transactions.json` | Official statement header verification |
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
## Scheduled archive runs

Run `fio-fetcher daily --profile NAME` under umask 077. In the private
configuration directory beside archive.toml, create daily.toml (mode 0600)
with one table per profile. Set log to an absolute path and optionally set
multi_month (boolean) and from_month (YYYY-MM string). Use --dry-run to
inspect the plan offline. Sync must succeed before statements starts. Both
append to the same log. A successful pair adds a timestamp with the build
suffix from the installed fio-fetcher-REVISION filename.
