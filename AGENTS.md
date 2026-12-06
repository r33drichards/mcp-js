# Agent guidance

## Pull request labels

Add the relevant labels to your PR as soon as they can help reviewers.

- `doc preview` or `doc-preview` requests a public Wasmer preview for a same-repository PR. Apply either label when reviewers need to see changes to the rendered docs or try a docs feature. New commits refresh the preview while either label is present, and the workflow posts the link on the PR.
- `mrev` requests review. Apply it when the PR is ready for review and the description explains what changed and how it was checked.
- `fmea` requests a failure mode and effects analysis. Apply it when a change warrants analysis of how it could fail, while there is still time to act on the findings. Changes to shared state, concurrency, or recovery are good candidates.
