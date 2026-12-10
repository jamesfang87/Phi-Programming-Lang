pub mod res;
mod resolver;
pub mod results;
pub mod symbol_table;
#[cfg(test)]
mod tests;

pub use res::{LocalRes, PrimTy, Res, TyDefRes, TypeRes};
pub use resolver::resolve;
pub use results::NameResolutions;
