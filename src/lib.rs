#![allow(async_fn_in_trait)]

pub mod config;
pub mod engine;
pub mod error;
pub mod gmail;
pub mod gmail_imap;
mod gmail_sent;
mod menu;
pub mod oauth;
pub mod onboarding;
pub mod progress;
pub mod recovery;
mod skipped;
pub mod source;
pub mod state;
pub mod trash;
mod uidnext;

use sha2::{Digest, Sha256};

pub fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock before Unix epoch")
        .as_secs() as i64
}
