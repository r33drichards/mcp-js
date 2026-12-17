//! Compile components and canonicalize match inputs with the native server's
//! urlpattern crate. The shared URLPattern wrapper runs the regexes in JS.
use rquickjs::{Ctx, Exception, Object, Result, Value, function::Func};
use urlpattern::{RegexSyntax, UrlPatternOptions, quirks};

pub(super) fn bind(ops: &Object<'_>) -> Result<()> {
    ops.set("op_urlpattern_parse", Func::new(compile))?;
    ops.set(
        "op_urlpattern_process_match_input",
        Func::new(process_match),
    )
}

fn input<'js>(
    ctx: &Ctx<'js>,
    value: Value<'js>,
    base: Option<&str>,
) -> Result<quirks::StringOrInit<'static>> {
    let json = ctx
        .json_stringify(value)?
        .ok_or_else(|| Exception::throw_type(ctx, "Invalid URLPattern input"))?
        .to_string()?;
    // Pattern parsing allocates outside QuickJS. Bound it independently of
    // the guest heap, including an optional base URL.
    if json.len() + base.unwrap_or_default().len() > 8192 {
        return Err(Exception::throw_type(
            ctx,
            "URLPattern input exceeds 8192 bytes",
        ));
    }
    serde_json::from_str(&json).map_err(|_| Exception::throw_type(ctx, "Invalid URLPattern input"))
}

fn output<'js>(ctx: &Ctx<'js>, value: impl serde::Serialize) -> Result<Value<'js>> {
    let json = serde_json::to_vec(&value)
        .map_err(|_| Exception::throw_type(ctx, "Invalid URLPattern result"))?;
    ctx.json_parse(json)
}

fn compile<'js>(
    ctx: Ctx<'js>,
    value: Value<'js>,
    base: Option<String>,
    ignore_case: bool,
) -> Result<Value<'js>> {
    let base = base.as_deref();
    let options = UrlPatternOptions {
        ignore_case,
        regex_syntax: RegexSyntax::EcmaScript,
    };
    let init = quirks::process_construct_pattern_input(input(&ctx, value, base)?, base)
        .map_err(|e| Exception::throw_type(&ctx, &e.to_string()))?;
    let pattern = quirks::parse_pattern::<quirks::EcmaRegexp>(init, options)
        .map_err(|e| Exception::throw_type(&ctx, &e.to_string()))?;
    output(&ctx, pattern)
}

fn process_match<'js>(
    ctx: Ctx<'js>,
    value: Value<'js>,
    base: Option<String>,
) -> Result<Value<'js>> {
    let base = base.as_deref();
    let matched = quirks::process_match_input(input(&ctx, value, base)?, base)
        .map_err(|e| Exception::throw_type(&ctx, &e.to_string()))?
        .and_then(|(value, args)| quirks::parse_match_input(value).map(|m| (m, args)));
    output(&ctx, matched)
}
