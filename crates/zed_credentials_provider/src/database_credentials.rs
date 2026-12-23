//! Keeps the secrets of database connections in the system keychain on every release channel.

use std::{
    collections::HashMap,
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, anyhow, ensure};
use credentials_provider::CredentialsProvider;
use gpui::{App, AppContext as _, AsyncApp, Task};

use crate::{
    DevelopmentCredentialsProvider, KeychainCredentialsProvider, uses_development_provider,
};

type FileCredentials = HashMap<String, (String, Vec<u8>)>;

/// The system keychain, even where Zed's own credentials are kept in the development file.
pub fn system_keychain() -> Arc<dyn CredentialsProvider> {
    Arc::new(KeychainCredentialsProvider)
}

/// Moves the entries whose key starts with `prefix` from the development credentials file to
/// the system keychain, and returns how many left the file.
pub fn move_development_credentials_to_keychain(
    prefix: &'static str,
    cx: &mut App,
) -> Task<Result<usize>> {
    if !uses_development_provider(cx) {
        return Task::ready(Ok(0));
    }
    move_credentials(
        DevelopmentCredentialsProvider::new().path,
        prefix,
        system_keychain(),
        cx,
    )
}

fn move_credentials(
    path: PathBuf,
    prefix: &'static str,
    keychain: Arc<dyn CredentialsProvider>,
    cx: &mut App,
) -> Task<Result<usize>> {
    cx.spawn(async move |cx| {
        let stored = cx
            .background_spawn({
                let path = path.clone();
                async move { load(&path) }
            })
            .await?;
        let mut moved_count = 0;
        for (url, (username, secret)) in stored {
            if !url.starts_with(prefix) {
                continue;
            }
            store_if_missing(keychain.as_ref(), &url, &username, &secret, cx)
                .await
                // Keychain errors can quote the key, which includes a user name.
                .map_err(|error| {
                    anyhow!(
                        "could not move a saved password to the system keychain: {}",
                        format!("{error:#}").replace(&url, "<entry>")
                    )
                })?;
            cx.background_spawn({
                let path = path.clone();
                async move { remove(&path, &url, &secret) }
            })
            .await?;
            moved_count += 1;
        }
        Ok(moved_count)
    })
}

/// Makes sure that the keychain has an entry for `url`. One that is already there is newer than
/// the file, so it is kept.
async fn store_if_missing(
    keychain: &dyn CredentialsProvider,
    url: &str,
    username: &str,
    secret: &[u8],
    cx: &AsyncApp,
) -> Result<()> {
    if keychain.read_credentials(url, cx).await?.is_some() {
        return Ok(());
    }
    keychain
        .write_credentials(url, username, secret, cx)
        .await?;
    let read_back = keychain.read_credentials(url, cx).await?;
    ensure!(
        read_back.is_some_and(|(_, stored_secret)| stored_secret == secret),
        "the system keychain did not return what was just written to it"
    );
    Ok(())
}

fn load(path: &Path) -> Result<FileCredentials> {
    let json = match std::fs::read(path) {
        Ok(json) => json,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(FileCredentials::default()),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()));
        }
    };
    // serde's own message can quote the values in the file.
    serde_json::from_slice(&json).map_err(|error| {
        anyhow!(
            "{} is not a credentials file (line {}, column {})",
            path.display(),
            error.line(),
            error.column()
        )
    })
}

/// Removes the entry for `url`, unless its secret has changed since it was moved.
fn remove(path: &Path, url: &str, moved_secret: &[u8]) -> Result<()> {
    let mut stored = load(path)?;
    if stored
        .get(url)
        .is_none_or(|(_, secret)| secret != moved_secret)
    {
        return Ok(());
    }
    stored.remove(url);

    // Persisting over a symlink would replace the link rather than the file it points to.
    let target = std::fs::canonicalize(path)?;
    let directory = target
        .parent()
        .context("the credentials file has no directory")?;
    let mut replacement = tempfile::NamedTempFile::new_in(directory)?;
    replacement.write_all(&serde_json::to_vec(&stored)?)?;
    replacement.as_file().sync_all()?;
    replacement
        .persist(&target)
        .map_err(|error| error.error)
        .with_context(|| format!("could not write {}", target.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::Pin};

    use credentials_provider::test_support::FakeCredentialsProvider;
    use gpui::TestAppContext;

    use super::*;

    const PREFIX: &str = "zed-database:";
    const SAVED: &str = "zed-database:postgres://me@localhost/app";
    const OTHER: &str = "https://api.example.com";

    /// Accepts writes and reads nothing back, or refuses every write.
    struct BrokenKeychain {
        refuses_writes: bool,
    }

    impl CredentialsProvider for BrokenKeychain {
        fn read_credentials<'a>(
            &'a self,
            _: &'a str,
            _: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<Option<(String, Vec<u8>)>>> + 'a>> {
            Box::pin(async { Ok(None) })
        }

        fn write_credentials<'a>(
            &'a self,
            url: &'a str,
            _: &'a str,
            _: &'a [u8],
            _: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            Box::pin(async move {
                ensure!(!self.refuses_writes, "no keyring for {url}");
                Ok(())
            })
        }

        fn delete_credentials<'a>(
            &'a self,
            _: &'a str,
            _: &'a AsyncApp,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn credentials_file(directory: &Path) -> PathBuf {
        let path = directory.join("development_credentials");
        let stored = FileCredentials::from([
            (SAVED.to_string(), ("shop".into(), b"saved".to_vec())),
            (OTHER.to_string(), ("Bearer".into(), b"token".to_vec())),
        ]);
        std::fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();
        path
    }

    #[gpui::test]
    async fn test_moves_only_entries_with_the_prefix(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let path = credentials_file(directory.path());
        let keychain = Arc::new(FakeCredentialsProvider::default());

        let moved = cx
            .update(|cx| move_credentials(path.clone(), PREFIX, keychain.clone(), cx))
            .await
            .unwrap();

        assert_eq!(moved, 1);
        assert_eq!(
            keychain.state.lock().keys,
            HashMap::from([(SAVED.to_string(), b"saved".to_vec())])
        );
        let remaining = load(&path).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[OTHER], ("Bearer".into(), b"token".to_vec()));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[gpui::test]
    async fn test_keeps_an_entry_that_the_keychain_already_has(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let path = credentials_file(directory.path());
        let keychain = Arc::new(FakeCredentialsProvider::default());
        keychain
            .state
            .lock()
            .keys
            .insert(SAVED.to_string(), b"newer".to_vec());

        let moved = cx
            .update(|cx| move_credentials(path.clone(), PREFIX, keychain.clone(), cx))
            .await
            .unwrap();

        assert_eq!(moved, 1);
        assert_eq!(keychain.state.lock().keys[SAVED], b"newer");
        assert!(!load(&path).unwrap().contains_key(SAVED));
    }

    #[gpui::test]
    async fn test_keeps_the_file_when_the_keychain_fails(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let path = credentials_file(directory.path());
        let before = std::fs::read(&path).unwrap();

        for refuses_writes in [true, false] {
            let keychain = Arc::new(BrokenKeychain { refuses_writes });
            let error = cx
                .update(|cx| move_credentials(path.clone(), PREFIX, keychain, cx))
                .await
                .unwrap_err()
                .to_string();
            assert!(!error.contains("me@localhost"), "{error}");
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[gpui::test]
    async fn test_missing_and_invalid_files(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("development_credentials");
        let keychain = Arc::new(FakeCredentialsProvider::default());

        let moved = cx
            .update(|cx| move_credentials(path.clone(), PREFIX, keychain.clone(), cx))
            .await
            .unwrap();
        assert_eq!(moved, 0);
        assert!(!path.exists());

        std::fs::write(&path, br#"{ "zed-database:x": "do-not-quote" }"#).unwrap();
        let error = cx
            .update(|cx| move_credentials(path.clone(), PREFIX, keychain.clone(), cx))
            .await
            .unwrap_err();
        assert!(!format!("{error:?}").contains("do-not-quote"), "{error}");
        assert!(keychain.state.lock().keys.is_empty());
    }
}
