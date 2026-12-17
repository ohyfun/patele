#!/bin/sh
# pre-agent policy: deny hires when the Pi daily budget is already hot.
#
# Install:  cp examples/hooks/quota-route.sh <project>/.patelebot/hooks/pre-agent
#           chmod +x <project>/.patelebot/hooks/pre-agent
# Contract: stdin = one JSON line of facts (caller, request, usage, counts);
#           exit 0 = allow, exit 2 = deny with stderr as the reason.
#           Edit the threshold below — it takes effect on the next call.

payload=$(cat)
command -v jq >/dev/null 2>&1 || exit 0   # no jq on this box: stand aside

pct=$(printf '%s' "$payload" | jq -r \
  '[.usage.pi.windows[]? | select(.w=="24h") | .pct] | max // 0')

if [ "${pct%.*}" -ge 80 ] 2>/dev/null; then
  echo "pi 24h window at ${pct}% — pause new hires or raise the budget" >&2
  exit 2
fi
exit 0
