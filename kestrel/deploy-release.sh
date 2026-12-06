#!/usr/bin/env bash
# Kestrel exit deploy: put one commit of branch kestrel on the exits, as it is
# (no rebase, no upstream fetch, no automated fixes).
#
#   deploy-release.sh <commit>              build, test, install, restart, live-check
#                                           here (Frankfurt), then have Chicago follow
#   deploy-release.sh <commit> --dry-run    build and test, run the live checks against
#                                           the release running now; install nothing
#   deploy-release.sh <commit> --no-follow  leave Chicago to its daily follow timer
#
# The commit is built in its own worktree (~/code/kestrel-release), so the
# live scripts in ~/code/kestrel are never touched. The service only restarts
# onto a build that passed the unit tests, the firewall test and the lockdown
# test on a throwaway exit. After the restart the live lockdown test and the
# packet path test (pages through the engine, as the apps run it) must pass,
# or the previous release comes straight back. last-good always points at a
# release that passed on the live service, and a failure (or the run being
# stopped after the switch) puts last-good back. Run it in tmux or with
# systemd-run so a dropped connection doesn't cut it short. Reports go to
# /var/lib/kestrel/reports/latest-deploy.json; a failure also tells the owner.
set -uo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
K=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$K/.." && pwd)
BUILD=${KESTREL_BUILD_TREE:-$HOME/code/kestrel-release}
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$REPO/target}
OPT=/opt/kestrel
REPORTS=/var/lib/kestrel/reports
STAMP=$(date -u +%Y%m%dT%H%M%SZ)

COMMIT="" DRY=0 FOLLOW=1
for a in "$@"; do
  case $a in
    --dry-run) DRY=1 ;;
    --no-follow) FOLLOW=0 ;;
    -*) sed -n '4,9p' "$0" >&2; exit 64 ;;
    *) COMMIT=$a ;;
  esac
done
[[ -n $COMMIT ]] || { sed -n '4,9p' "$0" >&2; exit 64; }

mkdir -p "$REPORTS"
LOG=$REPORTS/deploy-$STAMP.log
exec > >(tee -a "$LOG") 2>&1
exec 9>/tmp/kestrel-pipeline.lock
flock -n 9 || { echo "another Kestrel pipeline is running"; exit 1; }

step() { echo; echo "== $*"; }
report() { # report <ok|failed|dry-run> <summary>
  python3 - "$REPORTS/latest-deploy.json" "$1" "$2" "$STAMP" "$LOG" "${SHA:-}" "$DRY" <<'PY'
import json, sys
path, status, summary, stamp, log, sha, dry = sys.argv[1:]
json.dump({"status": status, "summary": summary, "at": stamp, "log": log,
           "commit": sha, "dry_run": dry == "1"}, open(path, "w"), indent=2)
PY
}
fail() { # fail <summary>: stop; a real deploy also tells the owner
  echo "FAILED: $1"
  report failed "$1"
  [[ $DRY == 1 ]] || "$K/notify.sh" "Kestrel deploy stopped: $1" || true
  exit 1
}

step "which commit"
git -C "$REPO" fetch -q origin kestrel 2>/dev/null || echo "note: could not fetch origin (using the local branch)"
FULL=$(git -C "$REPO" rev-parse --verify -q "$COMMIT^{commit}") || fail "no such commit: $COMMIT"
git -C "$REPO" merge-base --is-ancestor "$FULL" kestrel || fail "$COMMIT is not on branch kestrel"
SHA=$(git -C "$REPO" rev-parse --short=12 "$FULL")
CUR=$(basename "$(readlink -f $OPT/current)")
GOOD=$(basename "$(readlink -f $OPT/last-good)")
echo "deploying $SHA ($(git -C "$REPO" log -1 --format=%s "$FULL"))"
echo "running now: $CUR, last good: $GOOD"
[[ $DRY == 1 ]] && echo "(dry run: nothing is installed or restarted)"

step "check out $SHA in $BUILD"
if [[ ! -e $BUILD/.git ]]; then
  git -C "$REPO" worktree add -q --detach "$BUILD" "$FULL" || fail "could not make the build worktree"
fi
git -C "$BUILD" checkout -q --detach -f "$FULL" && git -C "$BUILD" clean -qfd -e target \
  || fail "could not check out $SHA"
T=$BUILD/kestrel   # this commit's own tests

step "build (target: $CARGO_TARGET_DIR)"
( cd "$BUILD" && nice -n 10 cargo build --release -j2 -p geph5-exit -p geph5-client -p kestrelctl ) \
  > "$REPORTS/build-$STAMP.log" 2>&1 || { tail -30 "$REPORTS/build-$STAMP.log"; fail "the build of $SHA failed"; }
BIN=$CARGO_TARGET_DIR/release
# the binaries this run built, copied out at once (the target folder is shared)
STAGE=$(mktemp -d /tmp/kestrel-stage.XXXXXX)
trap 'rm -rf "$STAGE"' EXIT
for b in geph5-exit geph5-client kestrelctl libgeph5_client.so; do
  cp "$BIN/$b" "$STAGE/$b" || fail "the build has no $b"
done

step "unit tests"
( cd "$BUILD" && nice -n 10 cargo test --release -j2 -p geph5-misc-rpc -p geph5-exit -p kestrelctl \
  && nice -n 10 cargo test --release -j2 -p geph5-client --lib ) > "$REPORTS/test-$STAMP.log" 2>&1 \
  || { grep -E "FAILED|panicked|error" "$REPORTS/test-$STAMP.log" | head -30; fail "the unit tests of $SHA failed"; }
grep "test result" "$REPORTS/test-$STAMP.log"
"$T/firewall-test.sh" || fail "the firewall test failed"

step "lockdown test (throwaway exit)"
"$T/lockdown-test.sh" "$STAGE" || fail "the lockdown test of $SHA failed on a throwaway exit"

# The apps' packet path on the live exit: real pages and a download through
# the new engine exactly as the iPhone and Mac tunnels drive it. Tried twice:
# it loads outside sites.
vpn_path_test() {
  local cfg rc=1
  cfg=$(mktemp)
  sudo -n cat /var/lib/kestrel/probe.yaml | sed "s#direct: [^/]*/#direct: 127.0.0.1:443/#" > "$cfg"
  for _ in 1 2; do
    sudo -n timeout 300 python3 "$T/vpn-path-test.py" "$STAGE/libgeph5_client.so" "$cfg" && { rc=0; break; }
  done
  rm -f "$cfg"
  return $rc
}
live_checks() {
  systemctl is-active --quiet geph-exit && "$T/lockdown-test.sh" --live && vpn_path_test
}

if [[ $DRY == 1 ]]; then
  step "live checks against the release running now ($CUR)"
  live_checks || fail "the live checks failed against the running release $CUR (nothing was changed)"
  step "would install"
  echo "  $OPT/releases/$SHA  <- geph5-exit geph5-client kestrelctl"
  echo "  $OPT/current -> releases/$SHA, restart geph-exit, live checks"
  echo "  on success: last-good -> releases/$SHA; on failure: current -> releases/$CUR, restart"
  [[ $FOLLOW == 1 ]] && echo "  then: Chicago runs kestrel-follow (copies $SHA, live lockdown test, or rolls back)"
  report dry-run "Dry run of $SHA: build, unit, firewall and lockdown tests passed; live checks pass on $CUR."
  echo; echo "dry run passed"
  exit 0
fi

step "install release $SHA"
[[ $SHA != "$CUR" ]] || fail "$SHA is already running; nothing to deploy"
[[ $CUR == "$GOOD" ]] || echo "note: the running release $CUR is not last-good ($GOOD); a failure rolls back to $GOOD"
REL=$OPT/releases/$SHA
mkdir -p "$REL.new"
for b in geph5-exit geph5-client kestrelctl; do install -m 0755 "$STAGE/$b" "$REL.new/$b"; done
rm -rf "$REL"; mv "$REL.new" "$REL"
# a failure, or this run being stopped, puts last-good back
BACK=releases/$GOOD
rollback() {
  ln -sfn "$BACK" $OPT/current.new && mv -T $OPT/current.new $OPT/current
  sudo -n /usr/bin/systemctl restart geph-exit
  sleep 4
}
trap 'echo "stopped mid-deploy; putting $GOOD back"; rollback; report failed "deploy of $SHA was stopped; $GOOD is back"; "$K/notify.sh" "Kestrel deploy of $SHA was stopped part way; $GOOD is running again." || true; exit 1' INT TERM HUP
ln -sfn "releases/$SHA" $OPT/current.new && mv -T $OPT/current.new $OPT/current

step "restart geph-exit"
sudo -n /usr/bin/systemctl restart geph-exit
sleep 4
step "live checks"
if live_checks; then
  ln -sfn "releases/$SHA" $OPT/last-good.new && mv -T $OPT/last-good.new $OPT/last-good
  trap - INT TERM HUP
  # keep the five newest releases (and always the new one and the one before)
  ls -1t $OPT/releases | tail -n +6 | while read -r old; do
    [[ $old == "$SHA" || $old == "$GOOD" ]] || rm -rf "${OPT:?}/releases/$old"
  done
  msg="Frankfurt runs $SHA (was $CUR). Tests, lockdown and page loads through the engine passed."
else
  echo "live checks failed; rolling back to $GOOD"
  rollback
  trap - INT TERM HUP
  if systemctl is-active --quiet geph-exit && "$T/lockdown-test.sh" --live >/dev/null; then back="it runs again"; else back="it is NOT healthy either"; fi
  fail "$SHA failed its live checks on Frankfurt, so $GOOD is back ($back)"
fi

if [[ $FOLLOW == 1 ]]; then
  step "Chicago follows"
  if timeout 1900 ssh -o BatchMode=yes -o ConnectTimeout=10 chicago 'sudo -n systemctl start kestrel-follow.service' \
     && [[ $(ssh -o BatchMode=yes chicago 'basename "$(readlink -f /opt/kestrel/current)"') == "$SHA" ]]; then
    msg="$msg Chicago followed and passed its lockdown test."
  else
    msg="$msg Chicago did not follow: $(ssh -o BatchMode=yes chicago 'cat /var/lib/kestrel/reports/latest-follow.json' 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin)["summary"])' 2>/dev/null || echo 'could not reach it')."
    report failed "$msg"
    "$K/notify.sh" "Kestrel deploy: $msg" || true
    echo "$msg"; exit 1
  fi
fi
report ok "$msg"
echo "$msg"
