# Agent guidance

## Working agreements

- Check the current branch and `git status`, and preserve unrelated changes.
- Keep changes focused on the requested scope.
- Do not commit, push, or open a pull request unless explicitly asked.
- Update existing documentation when a durable contract, behavior, or contributor workflow changes; avoid task-specific records.

## Verification

- Before changing CLI, RPC, P2P, persisted-state, trust, or runtime lifecycle contracts, read `.agents/skills/fungi-boundary-change/SKILL.md`.
- Before finishing substantive code, test, or build changes, read `.agents/skills/fungi-verify-change/SKILL.md`. For documentation-only changes, verify the changed content and references.
- Seek fresh independent review for substantive changes when available, and complementary validation for high-risk changes when warranted. Resolve material findings and recheck affected areas; do not repeat review for minor observations.

## Commits

Use Conventional Commits in English:

```text
<type>(<optional-scope>): <imperative summary>
```

## AI attribution

For non-trivial AI-assisted commits, add:

```text
Assisted-by: <agent>
```

Include the model only when it is explicitly known:

```text
Assisted-by: <agent>:<model>
```

## Pull requests

Before drafting or creating a pull request, read
`.github/PULL_REQUEST_TEMPLATE.md` and use it as a reference.
