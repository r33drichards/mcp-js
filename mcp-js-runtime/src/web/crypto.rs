//! WASI bindings for the shared Web Crypto and node:crypto wrappers.
use ring::rand::{SecureRandom, SystemRandom};
use ring::{digest, hmac};
use rquickjs::{Ctx, Exception, Object, Result, TypedArray, function::Func};
use serde_json::json;

use crate::policy::Policy;

pub(super) fn bind<'js>(ops: &Object<'js>, policy: Policy) -> Result<()> {
    let fill_policy = policy.clone();
    ops.set(
        "randomBytes",
        Func::new(move |ctx: Ctx<'js>, view: TypedArray<'js, u8>| {
            // The JS adapter copies the result into the caller's view.
            // Get the actual byte count, ignoring shadowed JS properties.
            let len = view.as_raw().ok_or_else(|| detached(&ctx))?.len();
            let mut bytes = vec![0; len];
            fill(&ctx, &fill_policy, "getRandomValues", &mut bytes)?;
            TypedArray::<u8>::new_copy(ctx, bytes)
        }),
    )?;
    ops.set(
        "op_crypto_random_uuid",
        Func::new(move |ctx: Ctx<'js>| {
            let mut bytes = [0; 16];
            fill(&ctx, &policy, "randomUUID", &mut bytes)?;
            Ok::<_, rquickjs::Error>(
                uuid::Builder::from_random_bytes(bytes)
                    .into_uuid()
                    .to_string(),
            )
        }),
    )?;
    ops.set("op_crypto_digest", Func::new(hash))?;
    ops.set("op_crypto_hmac_sign", Func::new(sign))
}

fn fill(ctx: &Ctx<'_>, policy: &Policy, operation: &str, bytes: &mut [u8]) -> Result<()> {
    let input = json!({ "operation": operation, "out_length": bytes.len() });
    if !policy.allow("entropy", &input) {
        return Err(Exception::throw_message(ctx, "Entropy denied by policy"));
    }
    // On WASI ring uses the host's random_get. Never fall back to Math.random.
    SystemRandom::new()
        .fill(bytes)
        .map_err(|_| Exception::throw_message(ctx, "Secure randomness unavailable"))
}

fn algorithm(ctx: &Ctx<'_>, name: &str) -> Result<hmac::Algorithm> {
    match name {
        "SHA-1" => Ok(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY),
        "SHA-256" => Ok(hmac::HMAC_SHA256),
        "SHA-384" => Ok(hmac::HMAC_SHA384),
        "SHA-512" => Ok(hmac::HMAC_SHA512),
        _ => Err(Exception::throw_type(ctx, "Unsupported hash algorithm")),
    }
}

fn detached(ctx: &Ctx<'_>) -> rquickjs::Error {
    Exception::throw_type(ctx, "Detached buffer")
}

fn hash<'js>(
    ctx: Ctx<'js>,
    name: String,
    data: TypedArray<'js, u8>,
) -> Result<TypedArray<'js, u8>> {
    let hash = algorithm(&ctx, &name)?.digest_algorithm();
    // SAFETY: The input stays rooted. No JS runs until digest returns.
    let data = unsafe { data.as_bytes() }.ok_or_else(|| detached(&ctx))?;
    let output = digest::digest(hash, data);
    TypedArray::new_copy(ctx, output.as_ref())
}

fn sign<'js>(
    ctx: Ctx<'js>,
    name: String,
    key: TypedArray<'js, u8>,
    data: TypedArray<'js, u8>,
) -> Result<TypedArray<'js, u8>> {
    let hash = algorithm(&ctx, &name)?;
    // SAFETY: Each view remains rooted and is consumed synchronously by ring
    // before the next access to QuickJS.
    let key = unsafe { key.as_bytes() }.ok_or_else(|| detached(&ctx))?;
    let key = hmac::Key::new(hash, key);
    let data = unsafe { data.as_bytes() }.ok_or_else(|| detached(&ctx))?;
    let output = hmac::sign(&key, data);
    TypedArray::new_copy(ctx, output.as_ref())
}
