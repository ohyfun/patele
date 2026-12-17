# Examples — policy hooks and patelebot flows

Runnable examples for pre-agent policy hooks and patelebot Flow scripts (see [docs/multi-agent.md](../docs/multi-agent.md) / [中文](../docs/zh-CN/multi-agent.md)).

| dir | what | install / run |
|---|---|---|
| `hooks/` | pre-agent policy scripts (deny with a reason on stderr, exit 2) | `cp examples/hooks/daily-cost-guard.sh <project>/.patelebot/hooks/pre-agent && chmod +x <project>/.patelebot/hooks/pre-agent` — takes effect on the very next `agent` call |
| `flows/` | patelebot **Flow** scripts (deterministic JS driving real Pi hires) | `patelebot flow run examples/flows/audit-fanout.flow.js --project <slug>`; start your own with `patelebot flow new <name>`, which scaffolds into `.agents/flows/` (git-shared — **not** `.patelebot/`, which patelebot gitignores) and prints the script surface |

Hooks decide **whether** a hire happens; a Flow decides **what** happens next. Every hire in every mode still passes the pre-agent hook.

**Improving a flow.** `flows/flow-review.flow.js` grades a finished run from its journal and proposes edits, both as validated JSON. Install it once as the evaluator — `cp examples/flows/flow-review.flow.js .agents/flows/_eval.flow.js` — and `patelebot flow eval <run-dir>` finds it.
