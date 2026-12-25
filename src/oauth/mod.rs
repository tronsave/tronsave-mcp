//! Built-in OAuth 2.1 authorization server: PKCE S256, client metadata documents, dynamic client registration and
//! refresh-token rotation. The "user login" step is a page that accepts a TronSave API key or a
//! TRON wallet signature, checked exactly like `tronsave_login`.
pub mod document;
pub mod handlers;
pub mod page;
pub mod store;

pub const SCOPE: &str = "tronsave";
