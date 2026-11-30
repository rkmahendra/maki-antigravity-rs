default:
    @just --list

# Build the proxy, put it and the accounts where the plugin looks for them.
install: build
    #!/usr/bin/env bash
    set -euo pipefail
    dest="$HOME/.config/maki/plugins/antigravity"
    mkdir -p "$dest/accounts"
    install -m 755 target/release/antigravity-proxy "$dest/antigravity-proxy"
    # Accounts used to live in the package. Move any still there, keeping the
    # copy already in the config dir if a name exists in both.
    if [ -d accounts ]; then
        for f in accounts/*.json; do
            [ -e "$f" ] || continue
            if [ -e "$dest/accounts/$(basename "$f")" ]; then
                echo "kept $dest/accounts/$(basename "$f") (already there)"
            else
                mv "$f" "$dest/accounts/"
                echo "moved $f"
            fi
        done
        rmdir accounts 2>/dev/null || true
    fi
    chmod 700 "$dest/accounts"
    echo "installed: $dest/antigravity-proxy"
    echo "accounts:  $(ls "$dest/accounts" | grep -c '\.json$') in $dest/accounts"
    if lsof -nP -t -iTCP:51123 -sTCP:LISTEN >/dev/null 2>&1; then
        echo "note: a proxy from a running maki still holds port 51123. Restart maki to load this build."
    fi

check:
    cargo check --tests

lint:
    cargo clippy --tests -- -D warnings

# Each test needs a process of its own: the provider registry is global.
test:
    for t in $(grep -B1 -E '^fn [a-z_0-9]+\(\) \{' tests/plugin.rs | grep -oE '^fn [a-z_0-9]+' | sed 's/fn //' | sort -u); do \
        grep -B2 -E "^fn $$t\(\)" tests/plugin.rs | grep -q '#\[ignore\]' && continue; \
        cargo test --test plugin "$$t" -- --exact >/dev/null || { echo "FAIL $$t"; exit 1; }; \
    done; echo "all tests passed"

# The live quota check, against real Google. Needs a real agy sign-in.
test-live:
    cargo test --test plugin fetch_usage_reports_the_live_quota_windows -- --ignored --exact --nocapture

build:
    cargo build --release

fmt-lua:
    stylua plugin/
