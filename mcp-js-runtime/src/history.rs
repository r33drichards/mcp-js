//! Bounded execution history. The guest filesystem never exposes this store.
use std::collections::VecDeque;
use std::sync::Mutex;

use crate::execution_service::ExecutionSummary;
use crate::executions::{Error, Record};

const CAPACITY: usize = 64;

pub trait History: Send + Sync {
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
pub struct Memory(Mutex<VecDeque<Record>>);

#[cfg(feature = "network")]
impl Memory {
    pub(crate) fn update(&self, id: &str, edit: impl FnOnce(&mut Record)) {
        let mut rows = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(row) = rows.iter_mut().find(|row| row.info.execution_id == id) {
            edit(row);
        }
    }

    pub(crate) fn stop_all(&self, stop: impl Fn(&mut Record)) {
        let mut rows = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for row in rows
            .iter_mut()
            .filter(|row| row.info.completed_at.is_none())
        {
            stop(row);
        }
    }
}

impl Reservation for &Memory {
    fn save(self: Box<Self>, record: Record) -> Result<(), Error> {
        let mut records = self.0.lock().map_err(|_| Error::Storage)?;
        if records.len() == CAPACITY {
            // Active executions must remain reachable for cancellation.
            let oldest = records
                .iter()
                .position(|row| row.info.completed_at.is_some())
                .ok_or(Error::Storage)?;
            records.remove(oldest);
        }
        records.push_back(record);
        Ok(())
    }
}

impl History for Memory {
    fn summaries(&self, owner: &[u8; 32]) -> Result<Vec<ExecutionSummary>, Error> {
        Ok(self
            .0
            .lock()
            .map_err(|_| Error::Storage)?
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
            .lock()
            .map_err(|_| Error::Storage)?
            .iter()
            .find(|record| record.info.execution_id == id)
            .cloned()
            .ok_or(Error::NotFound)
    }

    #[cfg(all(feature = "network", feature = "command"))]
    fn find_heap(&self, owner: &[u8; 32], heap: &str) -> Result<Record, Error> {
        self.0
            .lock()
            .map_err(|_| Error::Storage)?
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
