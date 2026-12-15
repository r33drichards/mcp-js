//! Decode directly into bounded JSON. Charge expanded aliases and reject
//! duplicate keys, YAML tags and numbers that cannot round-trip through JSON.
use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;

pub(super) fn parse(text: &str, mut remaining: usize) -> Result<Value, serde_yaml::Error> {
    Json {
        remaining: &mut remaining,
        depth: 0,
    }
    .deserialize(serde_yaml::Deserializer::from_str(text))
}

struct Json<'a> {
    remaining: &'a mut usize,
    depth: usize,
}

impl Json<'_> {
    fn charge<E: Error>(&mut self, n: usize) -> Result<(), E> {
        *self.remaining = self
            .remaining
            .checked_sub(n)
            .ok_or_else(|| E::custom("expanded frontmatter too large"))?;
        Ok(())
    }

    fn nested(&mut self) -> Json<'_> {
        Json {
            remaining: self.remaining,
            depth: self.depth + 1,
        }
    }
}

impl<'de> DeserializeSeed<'de> for Json<'_> {
    type Value = Value;
    fn deserialize<D: Deserializer<'de>>(mut self, d: D) -> Result<Value, D::Error> {
        if self.depth > 16 {
            return Err(Error::custom("frontmatter too deep"));
        }
        self.charge(1)?;
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Json<'_> {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON-compatible YAML")
    }
    fn visit_unit<E: Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E: Error>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E: Error>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E: Error>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E: Error>(self, v: f64) -> Result<Value, E> {
        if !v.is_finite() {
            return Err(E::custom("non-finite number"));
        }
        Ok(v.into())
    }
    fn visit_str<E: Error>(mut self, v: &str) -> Result<Value, E> {
        self.charge(v.len())?;
        Ok(v.into())
    }
    fn visit_seq<A: SeqAccess<'de>>(mut self, mut a: A) -> Result<Value, A::Error> {
        let mut items = vec![];
        while let Some(v) = a.next_element_seed(self.nested())? {
            items.push(v);
        }
        Ok(Value::Array(items))
    }
    fn visit_map<A: MapAccess<'de>>(mut self, mut a: A) -> Result<Value, A::Error> {
        let mut fields = Map::new();
        while let Some(key) = a.next_key_seed(self.nested())? {
            let Value::String(key) = key else {
                return Err(Error::custom("expected string key"));
            };
            if fields.contains_key(&key) {
                return Err(Error::custom("duplicate frontmatter field"));
            }
            fields.insert(key, a.next_value_seed(self.nested())?);
        }
        Ok(Value::Object(fields))
    }
}
