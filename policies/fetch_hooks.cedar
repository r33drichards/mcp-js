permit (
    principal,
    action == Action::"pre",
    resource == HookResource::"fetch"
)
when { context.input.url_parsed.scheme == "https" };

permit (
    principal,
    action == Action::"post",
    resource == HookResource::"fetch"
);

forbid (
    principal,
    action == Action::"post",
    resource == HookResource::"fetch"
)
when { context.output.headers has "x-internal-trace" };
