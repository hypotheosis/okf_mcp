//! The OAuth tables (M10): clients (`clients`), sign-in codes (`codes`),
//! remembered consent (`consents`), self-issued grants from consent as a signed-in user (`grants`), a user's
//! edit of their own grant's catalogs (`grant_edit`) and
//! tokens (`tokens`). Grants are `api_keys` rows of kind `oauth`
//! (`store::keys`).

pub mod clients;
pub mod codes;
pub mod consents;
pub mod grant_edit;
#[cfg(test)]
mod grant_edit_tests;
pub mod grants;
#[cfg(test)]
pub(crate) mod testing;
pub mod tokens;
