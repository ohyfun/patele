// Dogfood: four Pi sessions each review one aspect of the branch, then one
// merge leaf ranks everything. Run from the repo root:
//   patelebot flow run .agents/flows/branch-review.flow.js --max-cost 3
export const meta = {
  name: 'branch-review',
  description: 'Structured review of the policy-hook + Flow feature branch with Pi',
}

const REVIEW_SCHEMA = (verdicts) => ({
  type: 'object',
  required: ['verdict', 'findings'],
  properties: {
    verdict: { enum: verdicts },
    findings: { type: 'array', items: { type: 'string' } },
  },
})
const asJson = (verdicts) =>
  ` Reply with ONLY a JSON object {"verdict": ${JSON.stringify(verdicts)} (pick one), "findings": [each finding as one string, empty when none]}.`

phase('Review')
const leaves = [
  {
    label: 'docs-vs-hook-code',
    verdicts: ['accurate', 'drift'],
    task:
      'Read docs/hook-dynamic-workflows.md section 1 and crates/patelebot-im/src/policy.rs. ' +
      'Verify the documented hook contract (paths, replace-not-merge, exit codes, 3s budget, stdin fields, fail-closed wording) against the code. At most 5 discrepancies.',
  },
  {
    label: 'mcp-client-edges',
    verdicts: ['solid', 'risky'],
    retry: { max: 1 },
    task:
      'Review crates/patelebot-flow/src/mcp_client.rs for error-handling edge cases its own tests miss ' +
      '(malformed server JSON, partial turns, cursor misuse, retry windows). At most 5 findings, each with file:line.',
  },
  {
    label: 'examples-vs-api',
    verdicts: ['clean', 'broken'],
    retry: { max: 1 },
    task:
      'Read crates/patelebot-flow/src/prelude.js (the script-visible API) and every file under examples/flows/. ' +
      'Flag any example call that would throw at runtime (unknown agent option, wrong global, banned API); exact offending lines as findings.',
  },
  {
    label: 'docs-vs-cli',
    verdicts: ['accurate', 'drift'],
    task:
      'Read docs/hook-dynamic-workflows.md sections 2-3 and crates/patelebot-cli/src/flow.rs. ' +
      'Verify every documented flag and behavioral claim (stderr progress, stdout report, resume semantics, run-dir default) against the CLI code. At most 5 discrepancies.',
  },
]
const reviewLeaf = (l) => async () =>
  agent(l.task + asJson(l.verdicts), {
    vendor: 'pi',
    label: l.label,
    schema: REVIEW_SCHEMA(l.verdicts),
    retry: l.retry,
  })
const reviews = await parallel(leaves.map(reviewLeaf))
log(`${reviews.filter(Boolean).length}/${leaves.length} reviews returned`)

phase('Merge')
const merged = await agent(
  'Merge these four reviews (already structured) into a single ranked list ' +
    '(most severe first, drop duplicates, one line per item with its source label):\n' +
    JSON.stringify(
      reviews.map((r, i) => ({ face: leaves[i].label, ...(r ?? { verdict: 'worker-failed', findings: [] }) })),
    ),
  { vendor: 'pi', label: 'merge' },
)

return { merged, faces: reviews.filter(Boolean).length }
