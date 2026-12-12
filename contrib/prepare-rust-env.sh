#!/usr/bin/env bash
set -eo pipefail

# Each job gets fresh homes, avoiding concurrent writes and stale installs.
rust_home=$(mktemp -d "$RUNNER_TEMP/forge-bot-rust.XXXXXX")
# Scope HOME to the setup action so rustup only edits disposable profiles.
echo "home=$rust_home" >> "$GITHUB_OUTPUT"
export CARGO_HOME="$rust_home/cargo"
export RUSTUP_HOME="$rust_home/rustup"
echo "CARGO_HOME=$CARGO_HOME" >> "$GITHUB_ENV"
echo "RUSTUP_HOME=$RUSTUP_HOME" >> "$GITHUB_ENV"

# Pass the repository pin to the action in every job.
pin=$(python3 - <<'PY'
import tomllib

with open("rust-toolchain.toml", "rb") as source:
    toolchain = tomllib.load(source)["toolchain"]
print(toolchain["channel"], ",".join(toolchain["components"]))
PY
)
read -r channel components <<< "$pin"
echo "channel=$channel" >> "$GITHUB_OUTPUT"
echo "components=$components" >> "$GITHUB_OUTPUT"

# Release jobs must ignore mirror variables inherited from the runner.
if [[ ${1:-} != --use-mirrors ]]; then
  exit 0
fi

# Probe the mirror for the channel named in rust-toolchain.toml.
if [ -n "$RUST_MIRROR" ] && curl -fsSIL --max-time 20 "$RUST_MIRROR/dist/channel-rust-$channel.toml" >/dev/null; then
  echo "Using Rust mirror: $RUST_MIRROR"
  echo "RUSTUP_DIST_SERVER=$RUST_MIRROR" >> "$GITHUB_ENV"
  echo "RUSTUP_UPDATE_ROOT=$RUST_MIRROR/rustup" >> "$GITHUB_ENV"
else
  echo "Rust mirror unavailable or disabled; using official servers."
fi

# Fetch the index config once. Any failure here (unreachable, HTTP
# error, disconnect, unparsable body) falls back to crates.io. The
# fetch sits in an `if` condition so the runner's `bash -e -o pipefail`
# does not abort the setup step.
crates_index="${CRATES_MIRROR%/}"
crates_dl=""
if [ -n "$crates_index" ] && crates_config=$(curl -fsSL --max-time 20 "$crates_index/config.json"); then
  crates_dl=$(printf '%s\n' "$crates_config" | sed -n 's/.*"dl": *"\([^"]*\)".*/\1/p' | head -n1)
fi

# Probe the download host using a crate version that has existed
# since 2015. Only a fully reachable mirror is used.
if [ -n "$crates_dl" ] && curl -fsSIL --max-time 20 "$crates_dl/serde/1.0.0/download" >/dev/null; then
  echo "Using crates mirror: $crates_index"
  mkdir -p "$CARGO_HOME"
  # Cargo ignores CARGO_SOURCE_* env vars for source replacement,
  # so the mirror is written to the per-job CARGO_HOME config.
  printf '[source.crates-io]\nreplace-with = "forge-bot-mirror"\n\n[source.forge-bot-mirror]\nregistry = "sparse+%s/"\n' "$crates_index" > "$CARGO_HOME/config.toml"
else
  echo "Crates mirror unavailable, unparsable, or disabled; using crates.io."
fi
