// Each suspended operation has its own progress stream and input rounds.
globalThis.invocations = (globalThis.invocations ?? 0) + 1
function check(ok, message) { if (!ok) throw new Error(message) }

const updates = []
const rounds = []
function callbacks(alias, method) {
  return {
    inputModes: ["form", "url"],
    async onProgress(event) {
      await Promise.resolve()
      check(event.server === alias && event.method === method, "wrong progress owner")
      check(event.progress === 2 && event.total === 4 && event.message === alias, "progress value")
      check(!("progressToken" in event), "leaked token")
      updates.push(alias)
    },
    async onInput(event) {
      await Promise.resolve()
      check(!("requestState" in event), "leaked state")
      check(event.server === alias && event.method === method, "wrong input owner")
      rounds.push(alias)
      const { choice, open } = event.inputRequests
      if (!choice) return {}
      check(choice.params.message.startsWith("[" + alias + "]"), "missing source")
      check(open.params.url === "https://example.test/approve", "wrong URL")
      return { choice: {action: "accept", content: {language: alias}}, open: {action: "decline"} }
    },
  }
}

const [read, prompt, tool] = await Promise.all([
  globalThis.savedRead("east", "memo:one", callbacks("east", "resources/read")),
  mcp.getPrompt("west", "choose", {}, callbacks("west", "prompts/get")),
  mcp.callTool("hand", "choose", {}, callbacks("hand", "tools/call")),
])
check(read.contents[0].text === "east", "read")
check(prompt.messages[0].content.text === "west", "prompt")
check(tool.content[0].text === "hand", "tool")
check(updates.sort().join(",") === "east,hand,west", JSON.stringify(updates))
check(rounds.sort().join(",") === "east,east,hand,hand,west,west", JSON.stringify(rounds))

async function reject(promise, code) {
  try {
    await promise
  } catch (error) {
    check(error instanceof McpProxyError, "wrong callback error")
    if (code) check(error.code === code, error.code + " vs " + code)
    return
  }
  throw new Error("unexpected approval")
}
await reject(mcp.readResource("east", "memo:no-host"), "unsupported")
await reject(mcp.readResource("east", "memo:wrong-mode", {
  onInput() { throw new Error("URL must not be shown") },
}), "denied")
await reject(mcp.readResource("east", "memo:bad-answer", {
  inputModes: ["form", "url"],
  onInput() {
    return {choice: {action: "accept", content: {language: 5}}, open: {action: "decline"}}
  },
}), "invalid_input")
const controller = new AbortController()
await reject(mcp.readResource("east", "memo:cancel", {
  signal: controller.signal,
  inputModes: ["form", "url"],
  onInput() {
    controller.abort()
    return new Promise(() => {})
  },
}), "cancelled")
check(globalThis.invocations === 1, "program replayed")
console.log("guest callbacks completed")
