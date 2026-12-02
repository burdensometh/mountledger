//! Reference ownership transfer between local clients.
//!
//! The durable transfer ledger lives in [`crate::model::State::transfers`];
//! the state transition itself is implemented in [`crate::refs::transfer`]
//! because a transfer is a lifecycle operation on [`crate::model::OpenRef`].
//! This module re-exports that entry point so callers can use the
//! feature-namespaced path `mountledger::transfer::transfer`.

pub use crate::model::TransferRecord;
pub use crate::refs::transfer;
