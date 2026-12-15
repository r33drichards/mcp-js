// Ambient declarations for the optional run_js guest API. Feature-detect each
// method before use when targeting servers with different proxy grants.
interface McpRequestOptions { signal?: AbortSignal }
interface McpCallbackSource {
  server: string
  method: "resources/read" | "prompts/get" | "tools/call"
}
interface McpProgress extends McpCallbackSource {
  progress: number
  total?: number
  message?: string
}
type McpQuestion = {
  method: "elicitation/create"
  params: { message: string } & (
    | { mode?: "form"; requestedSchema: Record<string, unknown> }
    | { mode: "url"; url: string; elicitationId: string }
  )
}
interface McpInput extends McpCallbackSource {
  inputRequests: Record<string, McpQuestion>
}
type McpAnswers = Record<string,
  | { action: "accept"; content?: Record<string, string | number | boolean | string[]> }
  | { action: "decline" | "cancel" }>
interface McpInteractiveOptions extends McpRequestOptions {
  onProgress?(event: McpProgress): void | Promise<void>
  onInput?(event: McpInput): McpAnswers | Promise<McpAnswers>
  inputModes?: Array<"form" | "url">
}
type McpToolOptions = McpInteractiveOptions & (
  | Required<Pick<McpInteractiveOptions, "onInput">>
  | Required<Pick<McpInteractiveOptions, "onProgress">>
)
interface McpPageOptions extends McpRequestOptions { cursor?: string }
interface McpPage { nextCursor?: string }
interface McpEntity {
  name: string
  title?: string
  description?: string
  _meta?: Record<string, unknown>
}
interface McpResource extends McpEntity { uri: string; mimeType?: string; size?: number }
interface McpResourceTemplate extends McpEntity { uriTemplate: string; mimeType?: string }
type McpContents = { uri: string; mimeType?: string } & ({ text: string } | { blob: string })
interface McpSkill {
  uri: string
  frontmatter: { name: string; description: string; [key: string]: unknown }
  resources: "dynamic" | Array<{ uri: string; size: number; digest: string }>
}
interface McpPrompt extends McpEntity {
  arguments?: Array<McpEntity & { required?: boolean }>
}
interface McpBlock {
  type: string
  [key: string]: unknown
}
interface McpPromptResult {
  description?: string
  messages: Array<{ role: "user" | "assistant"; content: McpBlock }>
}
type McpRef = { type: "ref/prompt"; name: string } | { type: "ref/resource"; uri: string }
interface McpCompletion { values: string[]; total?: number; hasMore?: boolean }
interface McpToolResult { content: McpBlock[]; isError?: boolean; structuredContent?: unknown }
interface McpGuest {
  readonly servers?: string[]
  listTools?(server?: string): Array<{
    server: string; name: string; description: string | null; inputSchema: Record<string, unknown>
  }>
  callTool?(server: string, name: string, args?: Record<string, unknown>, options?: McpToolOptions): Promise<McpToolResult>
  listResources?(server: string, options?: McpPageOptions): Promise<McpPage & { resources: McpResource[] }>
  listResourceTemplates?(server: string, options?: McpPageOptions): Promise<McpPage & { resourceTemplates: McpResourceTemplate[] }>
  readResource?(server: string, uri: string, options?: McpInteractiveOptions): Promise<{ contents: McpContents[] }>
  listSkills?(server: string, options?: McpPageOptions): Promise<McpPage & { skills: McpSkill[] }>
  getSkill?(server: string, uri: string, options?: McpRequestOptions): Promise<McpSkill>
  listPrompts?(server: string, options?: McpPageOptions): Promise<McpPage & { prompts: McpPrompt[] }>
  getPrompt?(server: string, name: string, args?: Record<string, string>, options?: McpInteractiveOptions): Promise<McpPromptResult>
  complete?(server: string, ref: McpRef, argument: { name: string; value: string },
            context?: { arguments?: Record<string, string> }, options?: McpRequestOptions): Promise<McpCompletion>
}
declare const mcp: McpGuest | undefined
declare class McpProxyError extends Error {
  code: "denied" | "unsupported" | "invalid_input" | "not_found" | "limit" | "cancelled" | "transport"
  method: string
  server: string
}
declare class McpToolError extends Error {
  result: McpToolResult
  serverName: string
  toolName: string
}
