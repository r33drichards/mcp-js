def on_page_context(context, *, page, config, nav):
    context["page_markdown"] = page.file.content_bytes.decode("utf-8")
    return context
