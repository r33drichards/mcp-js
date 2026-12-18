use super::{Instant, Policy, Profile};

#[derive(Clone)]
pub struct Host;

impl Profile for Host {
    fn open(_: Policy, _: Instant) -> Result<Self, String> {
        Ok(Self)
    }
}
