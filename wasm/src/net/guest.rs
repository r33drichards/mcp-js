//! Bind the shared guest API to a request-scoped managed client. Only the
//! three public operations cross into guest code, never the connection state.
use rquickjs::{Ctx, Exception, Function, Object, Result, function::Func};
use serde_json::Value;

use super::{MAX_UPLOAD, managed::Client};

fn reply(ctx: &Ctx<'_>, result: std::result::Result<Value, rmcp::ErrorData>) -> Result<String> {
    result
        .map(|value| value.to_string())
        .map_err(|error| Exception::throw_message(ctx, &error.message))
}

fn arguments(ctx: &Ctx<'_>, raw: &str) -> Result<Value> {
    if raw.len() > MAX_UPLOAD {
        return Err(Exception::throw_range(
            ctx,
            "mcp.callTool: arguments exceed 256 KiB",
        ));
    }
    match raw {
        "" => Ok(Value::Object(Default::default())),
        _ => serde_json::from_str(raw)
            .map(Value::Object)
            .map_err(|_| Exception::throw_type(ctx, "mcp.callTool: expected an arguments object")),
    }
}

pub(super) fn install(ctx: &Ctx<'_>, client: Client) -> Result<()> {
    let install: Function = ctx.eval(include_str!("../../../server/src/engine/mcp_tools.js"))?;
    let api = Object::new(ctx.clone())?;
    let servers = client.clone();
    let tools = client.clone();
    install.call::<_, ()>((
        api.clone(),
        Func::new(move |ctx: Ctx<'_>| reply(&ctx, servers.servers())),
        Func::new(move |ctx: Ctx<'_>, server: String| reply(&ctx, tools.list(&server))),
        Func::new(
            move |ctx: Ctx<'_>, server: String, tool: String, args: String| {
                let args = arguments(&ctx, &args)?;
                reply(&ctx, client.call(&server, &tool, args))
            },
        ),
    ))?;
    ctx.globals().set("mcp", api)
}
