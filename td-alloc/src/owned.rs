#![no_std]
#![deny(unsafe_code)]
//! Fallible allocation and explicitly owned, hierarchical storage budgets.

#[cfg(test)]
extern crate std;

#[path = "lib.rs"]
mod helpers;
pub use helpers::*;

mod budget;
mod raw;
pub use raw::SmallText;
mod storage;
pub use budget::{Budget, BudgetError, Charge, Resident};
pub use storage::{
    Arena, BudgetBox, BudgetIntoIter, BudgetMap, BudgetShared, BudgetString, BudgetVec, Buffer,
    Scratch,
};
