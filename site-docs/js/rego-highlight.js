// MkDocs runs Highlight.js after the document finishes loading.
if (window.hljs) {
  window.hljs.registerLanguage("rego", (hljs) => ({
    name: "Rego",
    disableAutodetect: true,
    keywords: {
      keyword: "as contains default else every if import in not package some with",
      literal: "false null true",
      built_in: "data input",
    },
    contains: [
      hljs.HASH_COMMENT_MODE,
      hljs.QUOTE_STRING_MODE,
      { className: "string", begin: /`/, end: /`/ },
      hljs.C_NUMBER_MODE,
    ],
  }));
}
