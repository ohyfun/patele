#!/bin/sh
# pre-agent policy: leads plan, workers execute — only top-level calls may hire.
#
# Install as <project>/.patelebot/hooks/pre-agent (see daily-cost-guard.sh header).

payload=$(cat)
command -v jq >/dev/null 2>&1 || exit 0

depth=$(printf '%s' "$payload" | jq -r '.caller.depth // 0')

if [ "$depth" -ge 1 ]; then
  echo "below the lead, nested hires are denied" >&2
  exit 2
fi
exit 0
