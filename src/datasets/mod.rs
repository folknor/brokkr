//! Dataset registrations, inventory and geometry.

mod bbox;
mod element_ids;
pub(crate) mod registry;
pub(crate) use bbox::Bbox;
pub(crate) use element_ids::ElementIdList;
pub(crate) mod status;
