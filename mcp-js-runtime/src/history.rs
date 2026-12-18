//! Bounded execution history. The guest filesystem never exposes this store.
use std::cell::RefCell;
use std::collections::VecDeque;

use crate::execution_service::ExecutionSummary;
use crate::executions::{Error, Record};

const CAPACITY: usize = 64;

pub trait History {
    /// Reserve storage before the script can cause downstream side effects.
    fn prepare(&self) -> Result<Box<dyn Reservation + '_>, Error>;
    fn find(&self, id: &str) -> Result<Record, Error>;
    #[cfg(all(feature = "network", feature = "command"))]
    fn find_heap(&self, owner: &[u8; 32], heap: &str) -> Result<Record, Error>;
    fn summaries(&self, owner: &[u8; 32]) -> Result<Vec<ExecutionSummary>, Error>;
}

pub trait Reservation {
    fn save(self: Box<Self>, record: Record) -> Result<(), Error>;
}

#[derive(Default)]
pub struct Memory(RefCell<VecDeque<Record>>);

impl Reservation for &Memory {
    fn save(self: Box<Self>, record: Record) -> Result<(), Error> {
        let mut records = self.0.borrow_mut();
        if records.len() == CAPACITY {
            records.pop_front();
        }
        records.push_back(record);
        Ok(())
    }
}

impl History for Memory {
    fn summaries(&self, owner: &[u8; 32]) -> Result<Vec<ExecutionSummary>, Error> {
        Ok(self
            .0
            .borrow()
            .iter()
            .rev()
            .filter_map(|record| record.summary(owner))
            .collect())
    }

    fn prepare(&self) -> Result<Box<dyn Reservation + '_>, Error> {
        Ok(Box::new(self))
    }

    fn find(&self, id: &str) -> Result<Record, Error> {
        self.0
            .borrow()
            .iter()
            .find(|record| record.info.execution_id == id)
            .cloned()
            .ok_or(Error::NotFound)
    }

    #[cfg(all(feature = "network", feature = "command"))]
    fn find_heap(&self, owner: &[u8; 32], heap: &str) -> Result<Record, Error> {
        self.0
            .borrow()
            .iter()
            .rev()
            .find(|row| &row.owner == owner && row.info.heap.as_deref() == Some(heap))
            .cloned()
            .ok_or(Error::NotFound)
    }
}

#[cfg(feature = "command")]
mod volume;
#[cfg(all(feature = "network", feature = "command"))]
pub(crate) use volume::Watch;
#[cfg(feature = "command")]
pub(crate) use volume::{Volume, open_volume_file};
