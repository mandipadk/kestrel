#!/usr/bin/env bash
# notify.sh: record something Kestrel's automation found on the Problems list
# of the Kestrel page (problems.py), for the owner to see when they look.
#   notify.sh "<message>"                 something that happened once
#   notify.sh --open <key> "<message>"    a problem started (or changed)
#   notify.sh --clear <key> "<message>"   that problem is over
# Nothing is pushed to a phone or handed to an AI agent: the owner asked for
# neither. Every call is also kept in reports/notifications.log.
K=$(cd "$(dirname "$0")" && pwd)
case ${1:-} in
  --open|--clear) what=${1#--}; key=${2:?key}; msg=${3:?message} ;;
  *) what=note; key=""; msg=${1:?message} ;;
esac
echo "$(date -u +%FT%TZ) $what${key:+ $key} $msg" >> /var/lib/kestrel/reports/notifications.log 2>/dev/null
# exits non-zero if it couldn't be recorded, so callers can try again
if [[ $what == note ]]; then
  python3 "$K/problems.py" note "$msg"
else
  python3 "$K/problems.py" "$what" "$key" "$msg"
fi
