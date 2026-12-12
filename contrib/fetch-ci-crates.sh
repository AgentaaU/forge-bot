#!/usr/bin/env bash
set -euo pipefail

# Fetch only the host dependencies used by Clippy and coverage.
host=$(rustc -vV | sed -n 's/^host: //p')
fetch=(cargo fetch --locked --target "$host")
config="${CARGO_HOME:?}/config.toml"

# A mirror may pass both probes but stall on the index or a specific crate.
# Disable only the replacement written by prepare-rust-env.sh for this job.
if [[ -f "$config" ]] && grep -Fxq 'replace-with = "forge-bot-mirror"' "$config"; then
  if timeout 60s "${fetch[@]}"; then
    exit 0
  fi
  echo "Crates mirror fetch failed or timed out; retrying with crates.io."
  mv "$config" "$config.disabled"
fi

"${fetch[@]}"
