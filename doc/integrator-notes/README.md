# Integrator notes

One file per change that requires action from integrators: rollups and clients that use the API, serialized types, the
dev node or the contracts. Additive changes that existing clients ignore need none. The release process collects the
files into the release body, with the dev node image to test against.

## Format

File: `doc/integrator-notes/<short-topic>.md`, added in the PR that needs it. Backports carry it.

```markdown
### <what changed>

What integrators must change.
```

## Rules

- No `<!--` in a fragment, and no subdirectories or non-`.md` files here: the release commands fail naming the file.
- A release lists the fragments added or edited since the previous release, so an edited fragment is shown again.
