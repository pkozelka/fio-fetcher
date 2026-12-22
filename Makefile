.PHONY: build test check clean install run run-gdrive require-FIO_TOKEN require-FIO_ACCOUNT test-fio

ifneq ($(filter run run-gdrive test-fio,$(MAKECMDGOALS)),)
-include .env
export FIO_TOKEN
export FIO_ACCOUNT
export FIO_FROM_DATE
export FIO_TO_DATE
export FIO_STORAGE
export FIO_MESSAGE_DIR
export FIO_GDRIVE_CREDENTIALS
export FIO_GDRIVE_FOLDER
export FIO_GDRIVE_IMPERSONATE
endif
# Override via: make run FETCHER_ARGS="-vv --limit 1"
FETCHER_ARGS ?= -v

# -- Require targets (validate required env vars) ────────────────────

require-FIO_TOKEN:
	# FIO_TOKEN is required
	@test -n "$$FIO_TOKEN"

require-FIO_ACCOUNT:
	@test -n "$$FIO_ACCOUNT"

# ── Build targets ───────────────────────────────────────────────────

# Local history sync needs no optional features.
CARGO_FEATURES ?=
run-gdrive: CARGO_FEATURES = --features gdrive

build:
	cargo build --locked --release $(CARGO_FEATURES)

test:
	cargo test --locked $(CARGO_FEATURES)

check:
	cargo clippy --locked $(CARGO_FEATURES) --all-targets -- -D warnings

clean:
	cargo clean

install: build
	install -m 755 target/release/fio-fetcher $(HOME)/.local/bin/

# ── Run targets ─────────────────────────────────────────────────────

# Run locally (filesystem storage)
# Requires: FIO_TOKEN, FIO_FROM_DATE (or auto-resume)
run: build require-FIO_TOKEN require-FIO_ACCOUNT
	./target/release/fio-fetcher fetch-account "$$FIO_ACCOUNT" --storage filesystem $(FETCHER_ARGS)

# Run locally with Google Sheets storage
# Requires: FIO_TOKEN, FIO_GDRIVE_CREDENTIALS
# Optional: FIO_GDRIVE_FOLDER (default: Fio/{ACCOUNT_ID})
#   Supports: path "Fio/origis", id "id:FOLDER_ID", shared drive "drive:MyDrive/Sub"
#   FIO_GDRIVE_IMPERSONATE (user email for domain-wide delegation)
run-gdrive: build require-FIO_TOKEN require-FIO_ACCOUNT
	@test -n "$$FIO_GDRIVE_CREDENTIALS"  # FIO_GDRIVE_CREDENTIALS is required for gdrive
	./target/release/fio-fetcher fetch-account "$$FIO_ACCOUNT" --storage gdrive $(FETCHER_ARGS)

# ── Test targets ────────────────────────────────────────────────────

# Integration test against FIO production API
# Requires: FIO_ACCOUNT, FIO_TOKEN, FIO_MESSAGE_DIR
test-fio: build require-FIO_TOKEN require-FIO_ACCOUNT
	@test -n "$$FIO_MESSAGE_DIR"
	./target/release/fio-fetcher fetch-account "$$FIO_ACCOUNT" --storage filesystem --message-dir "$$FIO_MESSAGE_DIR" $(FETCHER_ARGS)
