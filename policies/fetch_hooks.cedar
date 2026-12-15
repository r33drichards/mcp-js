// Example Cedar pre/post gates for fetch(). Wire up with:
//
//   --policies-json '{
//     "fetch": {
//       "pre":  [{"url": "file:///etc/policies/fetch_hooks.cedar"}],
//       "post": [{"url": "file:///etc/policies/fetch_hooks.cedar"}]
//     }
//   }'
//
// Cedar denies by default. The pre hook requires HTTPS.
permit (
    principal,
    action == Action::"pre",
    resource == HookResource::"fetch"
)
when { context.input.url_parsed.scheme == "https" };

// The post hook permits responses unless the forbid below matches.
permit (
    principal,
    action == Action::"post",
    resource == HookResource::"fetch"
);

// Withhold the entire response when it carries an internal trace header.
forbid (
    principal,
    action == Action::"post",
    resource == HookResource::"fetch"
)
when { context.output has headers && context.output.headers has "x-internal-trace" };
