document.addEventListener("DOMContentLoaded", function () {
  const button = document.getElementById("copy-page-markdown");
  if (!button || !navigator.clipboard?.writeText) {
    return;
  }

  const source = document.getElementById("page-markdown");
  const sourceUrl = document.querySelector('link[rel="canonical"]')?.href
    || window.location.origin + window.location.pathname;
  const status = document.getElementById("copy-markdown-status");
  button.hidden = false;
  button.addEventListener("click", async function () {
    status.textContent = "";
    try {
      const markdown = JSON.parse(source.textContent);
      const newline = markdown.endsWith("\n") ? "" : "\n";
      await navigator.clipboard.writeText(`${markdown}${newline}\nSource: ${sourceUrl}\n`);
      status.textContent = "Copied";
    } catch {
      status.textContent = "Could not copy Markdown";
    }
  });
});
