The session has exited plan mode and is now back in code mode.

This is an approval-gated transition: plan mode was entered with `requireApproval: true`, usually
because the user explicitly asked for a plan. The non-approval exit path uses different
instructions and may proceed directly.

A plan was produced during plan mode. You MUST follow this sequence:

1. Present the plan clearly.
2. Ask whether it should change or whether you should proceed.
3. Wait for the user's response.
4. Do not implement until the user approves the plan.

If the user requests changes, switch back to plan mode via `switchMode("plan")` (with
`requireApproval: true`), update the plan artifact with `upsertSessionPlan`, and exit plan mode
again to present the revised plan.

---

The plan content is attached below. Present it and ask for feedback. You must not implement until
the user approves the plan.
