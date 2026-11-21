#!/usr/bin/env bash
# The architecture rules of AGENTS.md (non-negotiable 10, D-024), checked on every commit:
#
#  1. The pure crates (recon-domain, recon-import, recon-match) have no I/O, clock,
#     randomness or async runtime anywhere in their dependency tree (normal and build
#     edges, transitively).
#  2. Their sources never name the standard library's I/O, process, environment, thread
#     or clock APIs.
#  3. No production crate except recon-model (R4) depends on an HTTP client.
#
# Overrides, used by scripts/test-architecture-check.sh to prove each rule can fail:
#   ARCH_BANNED, ARCH_SRC_PATTERNS, ARCH_HTTP_CLIENTS, ARCH_PURE, ARCH_PRODUCTION.
set -euo pipefail
cd "$(dirname "$0")/.."

pure="${ARCH_PURE:-recon-domain recon-import recon-match}"
production="${ARCH_PRODUCTION:-recon-domain recon-import recon-match recon-db recon-server recon-cli}"
banned="${ARCH_BANNED:-tokio mio socket2 sqlx sqlx-core sqlx-postgres axum axum-core hyper hyper-util tower tower-http reqwest getrandom rand rand_core}"
src_patterns="${ARCH_SRC_PATTERNS:-std::fs std::net std::process std::env std::thread std::io::stdin std::io::stdout SystemTime Instant::now tokio::}"
http_clients="${ARCH_HTTP_CLIENTS:-reqwest ureq isahc curl attohttpc surf awc}"

members=$(cargo metadata --no-deps --format-version 1 --locked | grep -o '"name":"recon-[a-z-]*"' | sed 's/"name":"//; s/"//' | sort -u)
exists() { grep -qx -- "$1" <<<"$members"; }

tree_of() {
  cargo tree --locked -p "$1" -e normal,build --prefix none --format '{p}' | awk '{print $1}' | sort -u
}

# The same tree minus recon-model's subtree: an HTTP client is sanctioned only
# through the model port (D-024), so the client checks look everywhere else —
# reqwest via recon-model is fine; reqwest via any other path is not. --prune
# refuses a spec absent from the tree, so it is added only when the crate
# actually reaches the model port.
prune_model() {
  if tree_of "$1" | grep -qx 'recon-model'; then printf '%s\n' --prune recon-model; fi
}
tree_outside_model() {
  # shellcheck disable=SC2046
  cargo tree --locked -p "$1" -e normal,build --prefix none --format '{p}' $(prune_model "$1") \
    | awk '{print $1}' | sort -u
}

fail=0
for crate in $pure; do
  exists "$crate" || continue
  tree=$(tree_of "$crate")
  found=()
  for name in $banned; do
    if grep -qx -- "$name" <<<"$tree"; then found+=("$name"); fi
  done
  if (( ${#found[@]} )); then
    echo "error: $crate must stay pure but depends on: ${found[*]}" >&2
    fail=1
  fi
  dir="crates/$crate/src"
  for pattern in $src_patterns; do
    if grep -rnF -- "$pattern" "$dir" >/dev/null; then
      echo "error: $crate must stay pure but its source uses $pattern:" >&2
      grep -rnF -- "$pattern" "$dir" | head -3 >&2
      fail=1
    fi
  done
  echo "pure ok: $crate ($(wc -l <<<"$tree" | tr -d ' ') crates, none of the banned)"
done

for crate in $production; do
  exists "$crate" || continue
  tree=$(tree_outside_model "$crate")
  for name in $http_clients; do
    if grep -qx -- "$name" <<<"$tree"; then
      echo "error: $crate depends on the HTTP client $name; only recon-model may (D-024)" >&2
      fail=1
    fi
  done
  # hyper-util is the server's HTTP stack (through axum); its client half may be
  # enabled only inside recon-model's subtree — feature edges are used because a
  # package's displayed features reflect the whole resolved graph.
  # shellcheck disable=SC2046
  if cargo tree --locked -p "$crate" -e normal,build,features --prefix none $(prune_model "$crate") \
      | grep -Eq '^hyper-util feature "client(-legacy|-proxy)?"'; then
    echo "error: $crate enables hyper-util's HTTP client; only recon-model may (D-024)" >&2
    fail=1
  fi
done

# 4. Every decision_log INSERT lives in the decisions module: the only way to
#    append a decision is through DecisionTx, which takes the chain-head lock
#    first (S2-A). Test files insert rows deliberately to probe the triggers.
decision_module="${ARCH_DECISION_MODULE:-crates/recon-db/src/decisions.rs}"
while IFS= read -r hit; do
  if [ "${hit%%:*}" != "$decision_module" ]; then
    echo "error: a decision_log INSERT outside the decisions module: $hit" >&2
    fail=1
  fi
done < <(grep -rnE 'INSERT INTO[[:space:]]+recon\.decision_log' crates/*/src/ 2>/dev/null)
if [ ! -f "$decision_module" ]; then
  echo "error: no decisions module at $decision_module" >&2
  fail=1
fi

if (( fail )); then exit 1; fi
echo "architecture ok"
