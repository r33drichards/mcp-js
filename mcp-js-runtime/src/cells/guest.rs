use super::{Delegate, Event, live::Live, lock};
use crate::engine::Observer;
use rquickjs::{Ctx, Exception, Function};
use serde_json::{Map, Value};
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

const MAX_KEYS: usize = 1024;
const MAX_BYTES: usize = 256 * 1024;
const TOO_LARGE: &str = "Session state exceeds 256 KiB or 1024 keys";

pub(super) struct Store {
    values: Map<String, Value>,
    bytes: usize,
}

impl Store {
    pub(super) fn restore(snapshot: Value) -> Result<Self, String> {
        let Value::Object(values) = snapshot else {
            return Err("Session snapshot must be a JSON object".into());
        };
        let encoded = serde_json::to_vec(&values).map_err(|e| e.to_string())?;
        if values.len() > MAX_KEYS || encoded.len() > MAX_BYTES {
            return Err(TOO_LARGE.into());
        }
        // Keep the same nesting limit on imported data and guest writes.
        serde_json::from_slice::<Value>(&encoded).map_err(|e| e.to_string())?;
        Ok(Self {
            values,
            bytes: encoded.len(),
        })
    }

    pub(super) fn snapshot(&self) -> Value {
        Value::Object(self.values.clone())
    }

    pub(super) fn insert(&mut self, key: String, encoded: String) -> Result<(), &'static str> {
        if key.len() + encoded.len() > MAX_BYTES {
            return Err(TOO_LARGE);
        }
        // Reserve one nesting level for the outer snapshot object. A value
        // accepted here must also survive restore(snapshot()).
        let [value]: [Value; 1] =
            serde_json::from_str(&format!("[{encoded}]")).map_err(|_| "Invalid stored JSON")?;
        let overhead = match self.values.get(&key) {
            Some(old) => self.bytes - old.to_string().len(),
            None if self.values.len() >= MAX_KEYS => return Err(TOO_LARGE),
            None => {
                // Quoted/escaped key, colon, and separator for a nonempty object.
                self.bytes
                    + serde_json::to_string(&key).unwrap().len()
                    + 1
                    + usize::from(!self.values.is_empty())
            }
        };
        let bytes = overhead + value.to_string().len();
        if bytes > MAX_BYTES {
            return Err(TOO_LARGE);
        }
        self.values.insert(key, value);
        self.bytes = bytes;
        Ok(())
    }
}

pub(super) struct Monitor {
    pub cell: Arc<Live>,
    pub delegate: Option<Arc<Delegate>>,
}

impl Observer for Monitor {
    fn interrupted(&self, _: &str) -> bool {
        self.cell.cancelled.load(Ordering::Acquire)
    }

    fn sleep(&self, delay: Duration) {
        self.cell.sleep(delay);
    }

    fn console(&self, message: &str) {
        self.cell.emit(Some(Event::Text(message.to_owned())));
    }

    fn install<'js>(&self, ctx: &Ctx<'js>, deadline: Instant) -> rquickjs::Result<()> {
        // Marshal JSON before entering the store lock. JS getters and toJSON
        // may themselves call store, load or a host tool.
        let cell = self.cell.clone();
        let save = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, key: String, encoded: String| {
                cell.commit(key, encoded)
                    .map_err(|e| Exception::throw_message(&ctx, e))
            },
        )?;
        let store = self.cell.store.clone();
        let load = Function::new(ctx.clone(), move |ctx: Ctx<'js>, key: String| {
            let encoded = lock(&store).values.get(&key).map(Value::to_string);
            match encoded {
                Some(value) => ctx.json_parse(value),
                None => Ok(rquickjs::Value::new_undefined(ctx)),
            }
        })?;
        let text = self.cell.clone();
        let notify = self.cell.clone();
        let delegate = self.delegate.clone();
        let control = self.cell.clone();
        let install: Function = ctx.eval(include_str!("guest.js"))?;
        install.call((
            save,
            load,
            Function::new(ctx.clone(), move |message: String| {
                text.emit(Some(Event::Text(message)))
            })?,
            Function::new(ctx.clone(), move |message: String| {
                notify.notify(message, |message| {
                    delegate.as_ref().is_some_and(|host| {
                        host.context(deadline)
                            .is_ok_and(|ctx| host.host.notify(message, &ctx))
                    })
                })
            })?,
            Function::new(ctx.clone(), move || control.emit(None))?,
        ))
    }
}
