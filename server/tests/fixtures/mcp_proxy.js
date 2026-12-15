// A content-only execution sees source-local names and URIs throughout.
function check(ok, detail) {
  if (!ok) throw new Error("mcp proxy: " + detail)
}
for (const property of ["servers", "listTools", "callTool"]) {
  check(!(property in mcp), property + " grant leaked")
}

async function pages(list, key) {
  const page = await list("east")
  check(page[key].length === 1, key + " page one")
  check(!!page.nextCursor, "exposed an empty source cursor")
  const next = await list("east", {cursor: page.nextCursor})
  check(!next.nextCursor && next[key].length === 1, key + " page two")
  return [page[key][0], next[key][0]]
}

const [doc, memo] = await pages(mcp.listResources, "resources")
check(doc.uri === "docs://readme" && memo.uri === "memo:insights", "resource names")
const [wiki] = await pages(mcp.listResourceTemplates, "resourceTemplates")
check(wiki.uriTemplate === "wiki://pages/{id}{?lang}", "template")
const result = await mcp.readResource("east", "wiki://pages/one")
check(result.contents[1].blob === "AP8=", "binary")
const [review, dynamic] = await pages(mcp.listSkills, "skills")
check(dynamic.resources === "dynamic", "dynamic skill")
const skill = await mcp.getSkill("east", review.uri)
check(skill.uri === "skill://review/SKILL.md", "entry URI")
const checklist = await mcp.readResource("east", skill.resources[1].uri)
check(checklist.contents[0].text.includes("Checklist for east"), "checklist")
const [prompt] = await pages(mcp.listPrompts, "prompts")
check(prompt.name === "review", "prompt name")
const reviewPrompt = await mcp.getPrompt("east", prompt.name, {repo: "mcp-js"})
check(reviewPrompt.messages[0].content.uri === doc.uri, "linked resource")
const suggestion = await mcp.complete(
  "east", {type: "ref/prompt", name: prompt.name},
  {name: "branch", value: "m"}, {arguments: {repo: "mcp-js"}}
)
check(suggestion.values[0] === "east-main" && suggestion.total === 3, "completion")

async function expectError(promise, code) {
  try {
    await promise
  } catch (error) {
    check(error instanceof McpProxyError && error.code === code &&
      error.server === "east" && error.method === "resources/read", String(error))
    return
  }
  throw new Error("should have failed: " + code)
}
await expectError(mcp.readResource("east", "memo:denied"), "denied")
await expectError(mcp.readResource("east", "memo:progress", {onProgress() {}}), "denied")
await expectError(mcp.readResource("east", "memo:choose", {onInput() { return {} }}), "denied")

const controller = new AbortController()
const held = mcp.readResource("east", "memo:hold", {signal: controller.signal})
const sibling = await mcp.readResource("east", "memo:sibling")
check(sibling.contents[0].text === "east", "concurrent read")
controller.abort()
await expectError(held, "cancelled")
await mcp.readResource("east", memo.uri)
console.log("content-only success")
