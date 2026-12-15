// Isolated fixtures opt in to the specific categories they exercise.
export function permissions(...categories: string[]): string {
  const grant = { pre: [{ url: "inline:js:function pre() { return {allow:true} }" }] };
  return JSON.stringify(Object.fromEntries(categories.map((name) => [name, grant])));
}
