//! In-memory Web APIs. Bind the native JS wrappers to a private set of WASI
//! callbacks, independent of Deno resources or a network transport.
use base64::{Engine, alphabet, engine::general_purpose};
use encoding_rs::{CoderResult, DecoderResult, Encoding};
use rquickjs::function::{Func, MutFn, Opt};
use rquickjs::{Ctx, Exception, Function, Object, Result, TypedArray};
use url::{Url, quirks};

use crate::policy::Policy;

mod crypto;
mod url_pattern;

pub fn install(ctx: &Ctx<'_>, policy: Policy) -> Result<()> {
    let ops = Object::new(ctx.clone())?;
    crypto::bind(&ops, policy)?;
    url_pattern::bind(&ops)?;
    let install: Function = ctx.eval(concat!(
        "(function (ops, parse, reparse, normalize, newDecoder, encode64, decode64) {\n",
        include_str!("web.js"),
        include_str!("../../server/src/engine/web_compat/encoding.js"),
        include_str!("../../server/src/engine/web_compat/url.js"),
        include_str!("../../server/src/engine/web_compat/urlpattern.js"),
        include_str!("../../server/src/engine/web_compat/crypto.js"),
        include_str!("../../server/src/engine/web_compat/vendor/web-streams-polyfill.js"),
        "\n;",
        include_str!("../../server/src/engine/web_compat/streams_extra.js"),
        include_str!("../../server/src/engine/web_compat/fetch_classes.js"),
        "\n})"
    ))?;
    install.call((
        ops,
        Func::new(parse),
        Func::new(reparse),
        Func::new(normalize),
        Func::new(new_decoder),
        Func::new(encode64),
        Func::new(decode64),
    ))
}

// Match the field order and setter IDs in web_compat/url.js.
fn components(url: &Url) -> String {
    [
        quirks::href(url),
        quirks::protocol(url),
        quirks::username(url),
        quirks::password(url),
        quirks::host(url),
        quirks::hostname(url),
        quirks::port(url),
        quirks::pathname(url),
        quirks::search(url),
        quirks::hash(url),
        &url.origin().ascii_serialization(),
    ]
    .join("\n")
}

fn parse(ctx: Ctx<'_>, input: String, base: Opt<String>) -> Result<String> {
    let base = base
        .0
        .as_deref()
        .map(Url::parse)
        .transpose()
        .map_err(|_| Exception::throw_type(&ctx, "Invalid base URL"))?;
    let url = Url::options()
        .base_url(base.as_ref())
        .parse(&input)
        .map_err(|_| Exception::throw_type(&ctx, "Invalid URL"))?;
    Ok(components(&url))
}

fn reparse(ctx: Ctx<'_>, href: String, setter: u8, value: String) -> Result<String> {
    let mut url = Url::parse(&href).map_err(|_| Exception::throw_type(&ctx, "Invalid URL"))?;
    // Invalid mutations are silent no-ops in the URL standard.
    match setter {
        0 => {
            let _ = quirks::set_protocol(&mut url, &value);
        }
        1 => {
            let _ = quirks::set_username(&mut url, &value);
        }
        2 => {
            let _ = quirks::set_password(&mut url, &value);
        }
        3 => {
            let _ = quirks::set_host(&mut url, &value);
        }
        4 => {
            let _ = quirks::set_hostname(&mut url, &value);
        }
        5 => {
            let _ = quirks::set_port(&mut url, &value);
        }
        6 => quirks::set_pathname(&mut url, &value),
        7 => quirks::set_search(&mut url, &value),
        8 => quirks::set_hash(&mut url, &value),
        _ => return Err(Exception::throw_type(&ctx, "Invalid URL setter")),
    };
    Ok(components(&url))
}

fn encoding(ctx: &Ctx<'_>, label: &str) -> Result<&'static Encoding> {
    Encoding::for_label_no_replacement(label.as_bytes())
        .ok_or_else(|| Exception::throw_type(ctx, "Unsupported encoding"))
}

fn normalize(ctx: Ctx<'_>, label: String) -> Result<String> {
    Ok(encoding(&ctx, &label)?.name().to_ascii_lowercase())
}

// A JS function owns each streaming decoder for the lifetime of its TextDecoder.
// No host resource IDs or process-wide state are needed.
fn new_decoder(ctx: Ctx<'_>, label: String, ignore_bom: bool) -> Result<Function<'_>> {
    let encoding = encoding(&ctx, &label)?;
    let reset = move || {
        if ignore_bom {
            encoding.new_decoder_without_bom_handling()
        } else {
            encoding.new_decoder_with_bom_removal()
        }
    };
    let mut decoder = reset();
    Function::new(
        ctx,
        MutFn::new(
            move |ctx: Ctx<'_>, input: TypedArray<'_, u8>, fatal: bool, last: bool| {
                // SAFETY: encoding_rs reads this rooted view synchronously.
                // No JavaScript runs while the byte slice is borrowed.
                let data = unsafe { input.as_bytes() }
                    .ok_or_else(|| Exception::throw_type(&ctx, "Detached buffer"))?;
                let capacity = decoder
                    .max_utf8_buffer_length(data.len())
                    .ok_or_else(|| Exception::throw_range(&ctx, "Input too large"))?;
                let mut text = String::with_capacity(capacity);
                let complete = if fatal {
                    decoder
                        .decode_to_string_without_replacement(data, &mut text, last)
                        .0
                        == DecoderResult::InputEmpty
                } else {
                    decoder.decode_to_string(data, &mut text, last).0 == CoderResult::InputEmpty
                };
                if last || !complete {
                    decoder = reset();
                }
                if !complete {
                    return Err(Exception::throw_type(&ctx, "Malformed input"));
                }
                Ok(text)
            },
        ),
    )
}

fn encode64(input: String) -> Option<String> {
    let bytes = input
        .chars()
        .map(|c| u8::try_from(c as u32).ok())
        .collect::<Option<Vec<_>>>()?;
    Some(general_purpose::STANDARD.encode(bytes))
}

fn decode64(input: String) -> Option<String> {
    let engine = general_purpose::GeneralPurpose::new(
        &alphabet::STANDARD,
        general_purpose::NO_PAD.with_decode_allow_trailing_bits(true),
    );
    Some(
        engine
            .decode(input)
            .ok()?
            .into_iter()
            .map(char::from)
            .collect(),
    )
}
