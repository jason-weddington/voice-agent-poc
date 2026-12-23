//! Native credential storage. IPC exposes only status and fixed diagnostics.

trait KeyStore {
    fn read(&self) -> Result<Option<String>, &'static str>;
    fn save(&self, key: &str) -> Result<(), &'static str>;
    fn remove(&self) -> Result<(), &'static str>;
}

trait ClipboardReader {
    fn read(&self) -> Result<String, &'static str>;
}

struct NativeKeyStore;
struct NativeClipboard;

const KEYCHAIN_ERROR: &str = "Could not access the Anthropic API key in Keychain.";
const CLIPBOARD_ERROR: &str = "Could not read the clipboard.";

#[cfg(target_os = "macos")]
const SERVICE: &str = "com.jasonweddington.voice-agent";
#[cfg(target_os = "macos")]
const ACCOUNT: &str = "anthropic-api-key";
#[cfg(target_os = "macos")]
const ITEM_NOT_FOUND: i32 = -25300;

#[cfg(target_os = "macos")]
impl KeyStore for NativeKeyStore {
    fn read(&self) -> Result<Option<String>, &'static str> {
        use security_framework::passwords::get_generic_password;
        match get_generic_password(SERVICE, ACCOUNT) {
            Ok(bytes) => String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| KEYCHAIN_ERROR),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
            Err(_) => Err(KEYCHAIN_ERROR),
        }
    }

    fn save(&self, key: &str) -> Result<(), &'static str> {
        security_framework::passwords::set_generic_password(SERVICE, ACCOUNT, key.as_bytes())
            .map_err(|_| KEYCHAIN_ERROR)
    }

    fn remove(&self) -> Result<(), &'static str> {
        match security_framework::passwords::delete_generic_password(SERVICE, ACCOUNT) {
            Ok(()) => Ok(()),
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
            Err(_) => Err(KEYCHAIN_ERROR),
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl KeyStore for NativeKeyStore {
    fn read(&self) -> Result<Option<String>, &'static str> {
        Ok(None)
    }

    fn save(&self, _key: &str) -> Result<(), &'static str> {
        Err(KEYCHAIN_ERROR)
    }

    fn remove(&self) -> Result<(), &'static str> {
        Err(KEYCHAIN_ERROR)
    }
}

impl ClipboardReader for NativeClipboard {
    fn read(&self) -> Result<String, &'static str> {
        #[cfg(target_os = "macos")]
        {
            let output = std::process::Command::new("/usr/bin/pbpaste")
                .output()
                .map_err(|_| CLIPBOARD_ERROR)?;
            if output.status.success() {
                return String::from_utf8(output.stdout).map_err(|_| CLIPBOARD_ERROR);
            }
        }
        Err(CLIPBOARD_ERROR)
    }
}

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PasteApiKeyResult {
    Saved,
    Empty,
}

fn paste(
    store: &impl KeyStore,
    clipboard: &impl ClipboardReader,
) -> Result<PasteApiKeyResult, &'static str> {
    let text = clipboard.read()?;
    let key = text.trim();
    if key.is_empty() {
        return Ok(PasteApiKeyResult::Empty);
    }
    store.save(key)?;
    Ok(PasteApiKeyResult::Saved)
}

pub(crate) fn read_key() -> Result<Option<String>, &'static str> {
    NativeKeyStore
        .read()
        .map(|key| key.filter(|value| !value.trim().is_empty()))
}

#[tauri::command]
pub(crate) fn has_anthropic_api_key() -> Result<bool, &'static str> {
    read_key().map(|key| key.is_some())
}

#[tauri::command]
pub(crate) fn paste_anthropic_api_key() -> Result<PasteApiKeyResult, &'static str> {
    paste(&NativeKeyStore, &NativeClipboard)
}

#[tauri::command]
pub(crate) fn remove_anthropic_api_key() -> Result<(), &'static str> {
    NativeKeyStore.remove()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Store {
        key: RefCell<Option<String>>,
        fail_save: Cell<bool>,
    }

    impl KeyStore for Store {
        fn read(&self) -> Result<Option<String>, &'static str> {
            Ok(self.key.borrow().clone())
        }

        fn save(&self, key: &str) -> Result<(), &'static str> {
            if self.fail_save.get() {
                return Err(KEYCHAIN_ERROR);
            }
            *self.key.borrow_mut() = Some(key.to_owned());
            Ok(())
        }

        fn remove(&self) -> Result<(), &'static str> {
            *self.key.borrow_mut() = None;
            Ok(())
        }
    }

    struct Clipboard(&'static str);

    impl ClipboardReader for Clipboard {
        fn read(&self) -> Result<String, &'static str> {
            Ok(self.0.to_owned())
        }
    }

    #[test]
    fn paste_trims_and_preserves_existing_key_on_failure() {
        let store = Store::default();
        assert_eq!(
            paste(&store, &Clipboard("  fixture key\r\n")),
            Ok(PasteApiKeyResult::Saved)
        );
        assert_eq!(store.read(), Ok(Some("fixture key".to_owned())));
        assert_eq!(
            paste(&store, &Clipboard(" \n\t")),
            Ok(PasteApiKeyResult::Empty)
        );
        store.fail_save.set(true);
        assert_eq!(
            paste(&store, &Clipboard("replacement")),
            Err(KEYCHAIN_ERROR)
        );
        assert_eq!(store.read(), Ok(Some("fixture key".to_owned())));
    }
}
