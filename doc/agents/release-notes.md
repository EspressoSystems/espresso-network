# Release notes

A PR adds a fragment when a release needs action from people outside the team. `/publish` collects fragments into the
release body (`doc/software-releases.md`).

| Audience    | Directory               | Needed when                                                                                                                         |
| ----------- | ----------------------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| Operators   | `doc/operator-notes/`   | a node runner must act: setting renamed or newly required, manual migration step, restart order, deadline                           |
| Integrators | `doc/integrator-notes/` | a rollup or client must act: API route or response shape, serialized type (`data/v*/` changed), dev node flags or env, contract ABI |

- One file per change, `<short-topic>.md`. Template in the directory's `README.md`.
- Additive changes that existing clients ignore need no note.
- Integrator notes say what to change. The release body adds the dev node image of the tag to test with.
- Backports carry the fragment.
