# How skill catalogs and revisions work

A skill is a directory of instructions and supporting files. The server
publishes a **manifest** that describes those files. A client can inspect
the manifest, fetch just the files it needs and decide whether to use the
instructions. Serving a skill never executes its scripts or grants the
permissions listed in its `allowed-tools` field.

## One name can refer to three different bundles

Suppose an operator ships a `daily` skill, a team maintains its own version
in a shared filesystem, and a notebook agent keeps personal instructions.
All three can appear in the same listing.

| Entry point | Who controls what the client reads |
| --- | --- |
| `skill://host/daily/SKILL.md` | The operator. The server captures the files once at startup. |
| `skill://fs/daily/SKILL.md` | The publisher of a shared snapshot label. An operator can also pin a specific snapshot. |
| `skill://agent/notebook/daily/SKILL.md` | The deployment owner, through the managed label for `notebook`. |

A name alone would make the choice ambiguous. The server preserves each
source in the URI. Clients can remember the server identity and full URI
together. If a shared file disappears, a request for it cannot silently
return the host copy, even when guest filesystem passthrough is enabled.

The agent ID belongs to the deployment owner. Sessions for that agent share
one label regardless of the heap or filesystem mounted in `run_js`. A
session ID or a client header cannot establish a different owner. Mutually
untrusted agents need separate owner deployments.

## Visibility applies to the whole bundle

A manifest includes filenames, sizes and digests. Even revealing a filename
can disclose information. If a caller loses access to `daily/clients.csv`,
the server withholds the `daily` skill from that caller. Looking up the
entry point directly or walking the directory cannot recover the withheld
manifest. Cached indexes still require authorization on each request.

A nested `daily/format/SKILL.md` has its own entry. Its files also count
toward the outer manifest because `daily` can refer to them. A denial in
`format` therefore affects both manifests. Approval of `daily` covers only
that skill. Activating `format` requires a separate decision.

## A URI, a digest and a revision answer different questions

| Value | Question it answers |
| --- | --- |
| Skill URI | Which entry should the server look up? |
| SHA-256 digest | Do these file bytes match the manifest I read? |
| Managed revision | Does this skill still have the file manifest I used to prepare this edit? |

Each request resolves a label once. Between `skills/get` and
`resources/read` another client can publish a change. The URI stays the
same, but the bytes may now differ. The digest lets the reader detect that
change and refresh the manifest. It gives no assurance about the author's
intent or the safety of following those instructions.

<a id="why-editing-one-skill-can-invalidate-another-edit"></a>

## How private edits merge into the catalog

Suppose two agents branch from the same catalog. One edits `daily` and
the other edits `weekly`. Each saves its skill's revision and prepares a
batch of files privately. The revision covers the skill URI and its sorted
file manifest. Publishing `daily` leaves the revision for `weekly` intact.

Each `edit_skill` call stages its batch in a private filesystem overlay.
The server validates the merged catalog and writes a detached
[filesystem snapshot](fs-snapshots.md). Readers see the complete published
catalog until a conditional update moves the label and appends a reflog
entry together. If `daily` publishes first, the server reapplies the
`weekly` overlay to that new head and repeats authorization and validation.
Both changes survive. The server discards the overlay after the call.

Even within `daily`, two agents can work independently. Suppose one changes
the description in `SKILL.md` and the other adds an example at the end.
The server uses the revision to find their common base in the managed
label's recent history. It compares the original, submitted and live files.
Separate files merge automatically, as do independent line edits in small
text files. Identical changes converge.

If both agents rewrite the same line differently, the error names the
conflicting URI. The entire batch stays unpublished. If the server cannot
recover the original version, it asks the agent to refresh the skill.
See [merge limits](../reference/skills.md#authoring-tools).

A lost reply can occur after publication. A cluster follower can also lag
behind the publisher. These are the reasons to
[check the current manifest before retrying](../how-to/skills.md#recover-from-a-conflict-or-a-lost-reply).

## Related pages

- [Read and verify your first skill](../tutorials/first-skill.md)
- [Serve skills over MCP](../how-to/skills.md)
- [Skills protocol, configuration and limits](../reference/skills.md)
