// patelebot Flow: review with structured output.
// Run: patelebot flow run examples/flows/quota-routed-review.flow.js --project <slug> \
//        --args '{"file":"src/main.rs"}'
export const meta = {
  name: 'quota-routed-review',
  description: 'Schema-validated review with Pi',
}

const u = await usage()
log(`reviewing with pi; usage snapshot: ${JSON.stringify(u)}`)

const review = await agent(
  `Review ${args?.file ?? 'src/main.rs'} for correctness bugs. Reply with ONLY a JSON object {"verdict":"ship"|"blocked","findings":[...strings]}.`,
  {
    vendor: 'pi',
    // Extraction + validation + one bounded same-session retry — never injection.
    schema: {
      type: 'object',
      required: ['verdict', 'findings'],
      properties: {
        verdict: { enum: ['ship', 'blocked'] },
        findings: { type: 'array', items: { type: 'string' } },
      },
    },
    retry: { max: 2 },
  },
)

return review ?? { verdict: 'unknown', findings: ['worker failed or never matched the schema'] }
