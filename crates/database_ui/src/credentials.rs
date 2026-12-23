//! Where the secrets of connections are kept.

use std::sync::Arc;

use credentials_provider::CredentialsProvider;
use gpui::{App, Global, TaskExt as _};

/// The start of the keychain entry names that belong to database connections.
pub const ENTRY_PREFIX: &str = "zed-database:";

/// Replaces the system keychain, for tests.
pub struct DatabaseCredentialsProvider(pub Arc<dyn CredentialsProvider>);

impl Global for DatabaseCredentialsProvider {}

pub fn credentials(cx: &App) -> Arc<dyn CredentialsProvider> {
    cx.try_global::<DatabaseCredentialsProvider>()
        .map_or_else(zed_credentials_provider::system_keychain, |provider| {
            provider.0.clone()
        })
}

/// Takes the passwords that earlier builds left in the development credentials file.
pub fn move_development_credentials(cx: &mut App) {
    if cx.has_global::<DatabaseCredentialsProvider>() {
        return;
    }
    zed_credentials_provider::move_development_credentials_to_keychain(ENTRY_PREFIX, cx)
        .detach_and_log_err(cx);
}
