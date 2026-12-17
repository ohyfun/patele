#!/bin/sh
# pre-agent policy: deny new hires once today's spend is already past a ceiling.
#
# Install:  cp examples/hooks/daily-cost-guard.sh <project>/.patelebot/hooks/pre-agent
#           chmod +x <project>/.patelebot/hooks/pre-agent
# Contract: stdin = one JSON line of facts (caller, request, counts);
#           exit 0 = allow, exit 2 = deny with stderr as the reason.
#           Edit the ceiling below — it takes effect on the next call.

payload=$(cat)
command -v jq >/dev/null 2>&1 || exit 0   # no jq on this box: stand aside

spent=$(printf '%s' "$payload" | jq -r '.counts.cost_24h_usd // 0')
ceiling=15

over=$(printf '%s\n%s\n' "$spent" "$ceiling" | awk 'NR==1{a=$1} NR==2{if (a+0 >= $1+0) print 1; else print 0}')
if [ "${over:-0}" = "1" ]; then
  echo "24h spend \$${spent} is at/over the \$${ceiling} ceiling — pause new hires" >&2
  exit 2
fi
exit 0
