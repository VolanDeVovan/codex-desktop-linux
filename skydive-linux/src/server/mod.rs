//! Everything that goes to the server and comes from it: the account's
//! credentials (`auth`), the HTTP side of a session (`transport`) and the
//! data channel's events (`wire`).

pub mod auth;
pub mod transport;
pub mod wire;
