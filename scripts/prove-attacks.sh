#!/usr/bin/env bash
# Mutation proof for the attack suite (workspace rule, 2026-11-20): every
# attack test must be proved to fail without the protection it asserts.
#
# For each of the mutants `attacks-mutants.py` names, the mutant is applied,
# the test binary must compile under `-D warnings` (a mutant that breaks the
# build is a broken mutant, not a proof), the named test itself must report
# FAILED (any other failure — a crash, a harness error, a different test's
# failure — is not proof), and only the files the apply actually changed are
# restored, byte-identically. A test that stays green under its mutant is a
# survivor — the suite does not actually watch that protection — and a mutant
# that never ran is a broken one.
#
# The suite is one mutant per attack test: the expected count comes from the
# test binary's own `--list`, never a hand-kept number. Every file a mutant
# can touch must be clean and tracked before anything runs — a restore could
# otherwise clobber uncommitted work, and an untracked file has no snapshot to
# restore to. The run ends with an unmutated rebuild and a second baseline so
# a stale mutant binary can never survive into a later suite run (that is how
# `metadata_…` once refused `://` narrations with the tree unmutated). This
# script can only print PASS when every mutant proved red and the tree and
# binary are clean again.

set -uo pipefail
cd "$(dirname "$0")/.."

export RUSTFLAGS="-D warnings"

MUTANT_LIST="$(python3 scripts/attacks-mutants.py list)" || {
  echo "prove-attacks: could not list mutants" >&2
  exit 1
}
MUTANTS=()
while IFS= read -r line; do
  [ -n "$line" ] && MUTANTS+=("$line")
done <<< "$MUTANT_LIST"
if [ "${#MUTANTS[@]}" -eq 0 ]; then
  echo "prove-attacks: an empty mutant list proves nothing" >&2
  exit 1
fi

# (c) Every file a mutant can touch must exist, be tracked, and be clean —
# before anything is applied. A dirty file could be clobbered by a restore;
# an untracked file has nothing to restore to.
TOUCHED=()
for m in "${MUTANTS[@]}"; do
  while read -r f; do
    [ -n "$f" ] && TOUCHED+=("$f")
  done < <(python3 scripts/attacks-mutants.py files "$m")
done
while IFS= read -r f; do
  if [ ! -f "$f" ]; then
    echo "prove-attacks: mutant file $f does not exist — the mutant is stale" >&2
    exit 1
  fi
  if ! git ls-files --error-unmatch "$f" >/dev/null 2>&1; then
    echo "prove-attacks: $f is untracked — commit or remove it before proving" >&2
    exit 1
  fi
done < <(printf '%s\n' "${TOUCHED[@]}" | sort -u)
DIRTY=$(git status --porcelain -- "${TOUCHED[@]}")
if [ -n "$DIRTY" ]; then
  echo "prove-attacks: refusing to mutate a dirty tree — commit or stash first:" >&2
  echo "$DIRTY" >&2
  exit 1
fi

SNAP=$(mktemp -d)

files_of() { python3 scripts/attacks-mutants.py files "$1"; }

# Snapshot only the files one mutant touches — never whole trees, so a restore
# can't overwrite work a mutant never touched.
snapshot() {
  local f
  while read -r f; do
    [ -n "$f" ] || continue
    mkdir -p "$SNAP/$(dirname "$f")"
    cp -a "$f" "$SNAP/$f"
  done < <(files_of "$1")
}

# The files an apply actually changed — only these may ever be restored.
record_mutated() {
  : > "$SNAP/mutated.$1"
  local f
  while read -r f; do
    [ -n "$f" ] || continue
    cmp -s "$SNAP/$f" "$f" || echo "$f" >> "$SNAP/mutated.$1"
  done < <(files_of "$1")
}

restore() {
  local list="$SNAP/mutated.$1" f
  # A mutant whose apply never ran changed nothing — nothing to restore.
  [ -f "$list" ] || return 0
  while read -r f; do
    [ -n "$f" ] || continue
    cp "$SNAP/$f" "$f" || return 1
    # `cp` gives the restored file a fresh mtime on purpose: `cp -a` would preserve the
    # snapshot's older one, cargo's staleness check would then see the sources as
    # unchanged, and the mutant-built binary would survive into the next suite run.
    touch "$f" || return 1
    if ! cmp -s "$SNAP/$f" "$f"; then
      echo "prove-attacks: restore of $f is not byte-identical" >&2
      return 1
    fi
    if [ ! "$f" -nt "$SNAP/$f" ]; then
      echo "prove-attacks: restore of $f kept a stale mtime — cargo would skip the rebuild" >&2
      return 1
    fi
  done < "$list"
}

on_exit() {
  local m
  for m in "${MUTANTS[@]}"; do restore "$m" >/dev/null 2>&1 || true; done
  rm -rf "$SNAP"
}
trap on_exit EXIT

for m in "${MUTANTS[@]}"; do
  snapshot "$m" || { echo "prove-attacks: could not snapshot $m's files" >&2; exit 1; }
done

if [ -z "${RECON_TEST_ADMIN_URL:-}" ]; then
  eval "$(scripts/stack.sh env)"
  hostport=${RECON_TEST_ADMIN_URL#*@}; hostport=${hostport%%/*}
  if ! (exec 3<>"/dev/tcp/${hostport%:*}/${hostport#*:}") 2>/dev/null; then
    scripts/stack.sh up >/dev/null
  fi
fi
export RECON_TEST_ADMIN_URL

# (h) The expected count is the suite's own inventory, not a hand-kept number:
# the attack suite is one mutant per test, so --list's count IS the mutant
# count — and every mutant must name exactly one listed test.
LIST=$(cargo test -p recon-server --test attacks --locked -- --list \
         2>target/prove-list.log)
LISTED=$(printf '%s\n' "$LIST" | grep -c ': test$')
if [ "$LISTED" -eq 0 ]; then
  echo "prove-attacks: --list reports no attack tests — the suite did not build:" >&2
  tail -20 target/prove-list.log >&2
  exit 1
fi
if [ "${#MUTANTS[@]}" -ne "$LISTED" ]; then
  echo "prove-attacks: ${#MUTANTS[@]} mutants but the suite lists $LISTED tests — every attack test needs its mutant" >&2
  exit 1
fi
for m in "${MUTANTS[@]}"; do
  n=$(printf '%s\n' "$LIST" | grep -cE "(^|::)${m}: test$")
  if [ "$n" -ne 1 ]; then
    echo "prove-attacks: $m matches $n listed tests — a mutant must name exactly one" >&2
    exit 1
  fi
done

# A mutant proves a test watches its protection only if the suite is green
# without it — prove the baseline first.
if ! cargo test -p recon-server --test attacks --locked \
     > "target/prove-baseline.log" 2>&1; then
  echo "prove-attacks: the unmutated attack suite is not green — nothing can be proved:" >&2
  grep -E 'FAILED|^error' "target/prove-baseline.log" | head -20 >&2
  exit 1
fi

survivors=()
broken=()
proved=0
for mutant in "${MUTANTS[@]}"; do
  verdict="BROKEN"
  detail=""
  if python3 scripts/attacks-mutants.py apply "$mutant" \
       > "target/prove-$mutant-apply.log" 2>&1; then
    record_mutated "$mutant"
    if cargo test -p recon-server --test attacks --locked --no-run \
         > "target/prove-$mutant-build.log" 2>&1; then
      cargo test -p recon-server --test attacks --locked -- "$mutant" \
        > "target/prove-$mutant-test.log" 2>&1
      rc=$?
      if grep -q "running 0 tests" "target/prove-$mutant-test.log"; then
        detail="(the named test did not run)"
      elif [ $rc -eq 0 ]; then
        verdict="SURVIVOR"
      elif grep -qF "$mutant ... FAILED" "target/prove-$mutant-test.log"; then
        verdict="PROVED"
        proved=$((proved + 1))
      else
        detail="(failed but the named test did not report FAILED)"
      fi
    else
      detail="(build — a mutant must still compile under -D warnings)"
    fi
  else
    detail="(apply — see target/prove-$mutant-apply.log)"
  fi
  echo "prove-attacks: $verdict $mutant $detail"
  case "$verdict" in
    PROVED) ;;
    SURVIVOR) survivors+=("$mutant") ;;
    *) broken+=("$mutant $detail") ;;
  esac
  restore "$mutant" \
    || { echo "prove-attacks: could not restore $mutant — the tree may be mutated" >&2; exit 2; }
done

# (d) The last word is an unmutated rebuild and a second baseline: every
# restored file was touched, this build is fresh, and a green suite here is
# the proof no mutant binary or partial restore survived the loop.
if ! cargo test -p recon-server --test attacks --locked \
     > "target/prove-final.log" 2>&1; then
  echo "prove-attacks: the post-restore suite is not green — a restore was incomplete:" >&2
  grep -E 'FAILED|^error' "target/prove-final.log" | head -20 >&2
  exit 2
fi

echo "prove-attacks: $proved/${#MUTANTS[@]} attacks proved red under their mutant"
if [ ${#broken[@]} -gt 0 ]; then
  echo "prove-attacks: FAIL — broken mutants (did not apply/compile/prove — fix the mutant):" >&2
  printf '  %s\n' "${broken[@]}" >&2
fi
if [ ${#survivors[@]} -gt 0 ]; then
  echo "prove-attacks: FAIL — SURVIVORS, these tests pass without their protection:" >&2
  printf '  %s\n' "${survivors[@]}" >&2
fi
if [ ${#survivors[@]} -gt 0 ] || [ ${#broken[@]} -gt 0 ]; then
  exit 1
fi
echo "prove-attacks: PASS"
