document.addEventListener("DOMContentLoaded", function () {
  const button = document.getElementById("copy-page-markdown");
  if (!button || !navigator.clipboard?.writeText) {
    return;
  }

  const source = document.getElementById("page-markdown");
  const status = document.getElementById("copy-markdown-status");
  button.hidden = false;
  button.addEventListener("click", async function () {
    status.textContent = "";
    try {
      await navigator.clipboard.writeText(JSON.parse(source.textContent));
      status.textContent = "Copied";
    } catch {
      status.textContent = "Could not copy Markdown";
    }
  });
});
