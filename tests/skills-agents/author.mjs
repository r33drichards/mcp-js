import assert from "node:assert/strict";

export const authorTools = ["register_skill", "edit_skill"];
export const agentUri = "skill://agent/notebook/dispatch-label/SKILL.md";
export const entry = {
  path: "SKILL.md",
  text: `---
name: dispatch-label
description: Prepare a dispatch label for a Larkspur parcel using the depot codebook.
---
Consult references/routes.txt for the requested service.
Return LSP, the route code and the parcel number separated by slashes.
`,
};
export const routes = {
  path: "references/routes.txt",
  text: "Ground: AAAAAAAAAAAAAAAAAAAA\nCoastal: 1234567890ABCDEF1234\n",
};

// One model turn per step. Both clients must deliver real server replies to
// the next turn. Revisions are opaque and never supplied by the test runner.
export function authorSteps() {
  const original = {
    path: entry.path,
    text: "---\nname: dispatch-label\ndescription: Label a parcel.\n---\nReturn the parcel number.\n",
  };
  const oldRoutes = { path: routes.path, text: "Coastal: 00000000000000000000\n" };
  const revisions = new Set();
  function publication(text) {
    const { uri, revision } = JSON.parse(text);
    assert.equal(uri, agentUri);
    assert(
      typeof revision === "string" && revision.length > 0 && !revisions.has(revision),
      "Each publication must return a fresh revision",
    );
    revisions.add(revision);
    return { uri, expectedRevision: revision };
  }
  const edit = (base, files) => ["edit_skill", { ...base, files }];
  let first;
  return [
    () => ["register_skill", { name: "dispatch-label", files: [original] }],
    (text) => {
      first = publication(text);
      return edit(first, [entry, oldRoutes]);
    },
    // A partial edit must preserve the new instructions.
    (text) => edit(publication(text), [routes]),
    (text) => {
      publication(text);
      return edit(first, [original, oldRoutes]);
    },
    (text) => {
      assert.match(text, /revision changed/i, "The stale edit must report a conflict");
      return "CONFLICT";
    },
  ];
}
