//! Saved connection passwords behind one [`CredentialStore`] trait. Front ends use
//! [`default_store`]: the encrypted `secrets` table of the app database ([`crate::secret_store`])
//! whose one master key sits in the OS credential store (macOS Keychain, Windows Credential
//! Manager, Linux Secret Service, all through the `keyring` crate), so the OS asks about one item,
//! not one per secret.
//!
//! [`SystemStore`] is the OS store itself, one item per secret. It is where the Swift app and
//! earlier versions kept them (the `keyring` Apple store addresses a generic password by the same
//! service (`tablex.connection.*`) and account (connection id) attributes the previous
//! Security.framework backend used), so it stays as the source of the lazy migration into the
//! encrypted table. Secrets are never logged; errors carry only the store's own message.

use crate::platform::CREDENTIAL_STORE_LABEL;
pub use crate::vault::VaultStatus;

/// Service identifiers, matching Swift `SecretKind` raw values.
const DB_SERVICE: &str = "tablex.connection.password";
const PROXY_SERVICE: &str = "tablex.connection.proxy.password";
const SSH_PASSWORD_SERVICE: &str = "tablex.connection.ssh.password";
const SSH_PASSPHRASE_SERVICE: &str = "tablex.connection.ssh.passphrase";
const WALLET_PASSWORD_SERVICE: &str = "tablex.connection.wallet.password";
const SENTINEL_PASSWORD_SERVICE: &str = "tablex.connection.sentinel.password";
const SESSION_TOKEN_SERVICE: &str = "tablex.connection.session.token";
/// The AI assistant's provider API key (the account is the provider id, not a connection id).
const AI_API_KEY_SERVICE: &str = "tablex.ai.api_key";
/// The accounts of [`SecretKind::AiApiKey`]: the provider ids of the assistant's settings. What
/// [`CredentialStore::reset`] deletes among the items of earlier versions.
pub(crate) const AI_API_KEY_ACCOUNTS: [&str; 4] = ["anthropic", "openai", "openai_compatible", "ollama"];
/// The one item the encrypted secrets table's key lives in (account [`MASTER_KEY_ACCOUNT`]).
const MASTER_KEY_SERVICE: &str = "tablex.secret-store.v1";
pub(crate) const MASTER_KEY_ACCOUNT: &str = "master-key";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SecretKind {
    Database,
    Proxy,
    /// The SSH tunnel's login password.
    SshPassword,
    /// The passphrase of the SSH tunnel's private key file.
    SshPassphrase,
    /// Oracle: the password that unlocks the encrypted key of the connection's wallet
    /// (`walletpassword` in the URI the driver reads; never kept in the saved URI).
    WalletPassword,
    /// Redis: the password of the Sentinels of a connection that names them (`sentinel_password` in the URI
    /// the driver reads; never kept in the saved URI). The data nodes' password is [`SecretKind::Database`].
    SentinelPassword,
    /// DynamoDB: the session token of temporary keys (`session_token` in the URI the driver reads; never kept in the
    /// saved URI). The secret access key is [`SecretKind::Database`].
    SessionToken,
    /// The AI assistant's API key; the account is the provider id (`anthropic`). Not a connection
    /// secret: it is not in [`SecretKind::ALL`], so deleting a connection never touches it.
    AiApiKey,
    /// The master key of the encrypted secrets table. Reserved to [`crate::secret_store`]: not in
    /// [`SecretKind::ALL`], and the encrypted store refuses it.
    MasterKey,
}

/// The account of the secrets of the jump host at `index` (0 = dialled first): the connection's
/// account plus the index, under the SSH password / passphrase services.
pub fn jump_account(account: &str, index: usize) -> String {
    format!("{account}#jump{index}")
}

/// The account of the secrets of the SSH profile `id` (its jump hosts add `#jump{n}`, see
/// [`jump_account`]): under the same services as a connection's, never under a connection's id, so
/// deleting a connection (`delete_all`) leaves them alone.
pub fn profile_account(id: &str) -> String {
    format!("sshprofile:{id}")
}

impl SecretKind {
    /// The secrets that belong to a connection (what `delete_all` clears).
    pub(crate) const ALL: [Self; 7] = [
        Self::Database,
        Self::Proxy,
        Self::SshPassword,
        Self::SshPassphrase,
        Self::WalletPassword,
        Self::SentinelPassword,
        Self::SessionToken,
    ];

    pub(crate) fn service(self) -> &'static str {
        match self {
            Self::Database => DB_SERVICE,
            Self::Proxy => PROXY_SERVICE,
            Self::SshPassword => SSH_PASSWORD_SERVICE,
            Self::SshPassphrase => SSH_PASSPHRASE_SERVICE,
            Self::WalletPassword => WALLET_PASSWORD_SERVICE,
            Self::SentinelPassword => SENTINEL_PASSWORD_SERVICE,
            Self::SessionToken => SESSION_TOKEN_SERVICE,
            Self::AiApiKey => AI_API_KEY_SERVICE,
            Self::MasterKey => MASTER_KEY_SERVICE,
        }
    }
}

/// The name of the app action that removes every saved password and key so that new ones can be
/// saved (the command palette entry "Reset Saved Passwords…"); the error texts that point to it
/// carry this name, which is how [`suggests_reset`] finds them.
pub const RESET_ACTION: &str = "Reset Saved Passwords";

/// Whether an error text sends the user to [`RESET_ACTION`].
pub fn suggests_reset(message: &str) -> bool {
    message.contains(RESET_ACTION)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialError {
    /// No credential store is running (e.g. no Secret Service on a minimal
    /// Linux session). Nothing can be saved or read; it is not a crash.
    NoKeyring,
    /// The app database holds `secrets` saved secrets but the master key that opens
    /// them is gone from the credential store (or is not the key of the table).
    MasterKeyMissing {
        secrets: usize,
        file: std::path::PathBuf,
        /// The key file of the file home ([`crate::key_home::Home::File`]) when the key lives
        /// there: the way out is then not [`RESET_ACTION`] but getting the key back.
        key_file: Option<std::path::PathBuf>,
        /// A key file that exists although the choice says the keyring (the choice file was
        /// removed by hand): the key is most likely in it, and the way out is to switch to the
        /// file home, not [`RESET_ACTION`].
        stray_key_file: Option<std::path::PathBuf>,
    },
    /// The app database holds `secrets` saved secrets, no system keyring is running and the
    /// key is not in a local file: it is most likely in the keyring of the desktop session, which
    /// is out of reach now. Nothing is lost; the way out is a running (or unlocked) keyring, never
    /// [`RESET_ACTION`], and the choices that would strand the key are refused.
    KeyUnreachable {
        secrets: usize,
    },
    /// The OS would have to ask the user before it hands the secret over, and this process turned
    /// that off (`tablex-mcp` while serving: a dialog nobody sees would hang the agent), or the
    /// login keychain is locked. The fix is the one-time authorisation, not a retry.
    InteractionNotAllowed,
    /// The user answered the OS's question with Deny or Cancel (the macOS Keychain dialog).
    UserRefused,
    /// The master password is on and tablex is locked: the key of the saved secrets is not in
    /// memory. The app asks for the password; a process that cannot ask (`tablex-mcp`) fails.
    Locked,
    /// The master password typed is not the one of the vault.
    WrongPassword,
    Platform(String),
}

impl From<crate::vault::VaultError> for CredentialError {
    fn from(error: crate::vault::VaultError) -> Self {
        match error {
            crate::vault::VaultError::WrongPassword => Self::WrongPassword,
            other => Self::Platform(other.to_string()),
        }
    }
}

/// What an agent is told when [`CredentialError::InteractionNotAllowed`] stops an open (its code is
/// `credentials.keychain_access_needed`). `command` is how to run the authorisation from a
/// terminal: the absolute, shell-quoted path of the installed tool when the front end knows it (a
/// tool installed by the Driver Manager is not on `PATH`).
pub fn keychain_access_needed(command: Option<&str>) -> String {
    format!(
        "tablex cannot read the saved password without asking macOS (or the login keychain is \
         locked). Open tablex \u{2192} Driver Manager \u{2192} Tools \u{2192} tablex-mcp \u{2192} Allow \
         Keychain access (or run {} in a terminal), then restart the MCP client.",
        command.unwrap_or("`tablex-mcp --authorize-keychain`"),
    )
}

/// What an agent is told when the master password is on and the saved secrets are locked (its code
/// is `credentials.locked`). `tablex-mcp` is a process of its own: the key is unlocked in the
/// app's memory only, and a server that never asks for a password cannot unlock it.
pub const LOCKED_FOR_AGENTS: &str = "the master password is on in tablex, so saved passwords are locked: unlock tablex, then \
     use a connection that does not rely on a saved password. tablex-mcp cannot read the saved passwords while the master \
     password is on (it never asks for it); turn the master password off in tablex (Settings > Security) to let agents \
     use saved passwords";

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoKeyring => write!(
                f,
                "No {CREDENTIAL_STORE_LABEL} available; the password will not be saved"
            ),
            // The choice says keyring, a key file is there: the passwords may well be fine.
            Self::MasterKeyMissing { secrets, key_file: None, stray_key_file: Some(stray), .. } => write!(
                f,
                "The master key of {secrets} saved {} is not in the {CREDENTIAL_STORE_LABEL}, but \
                 the key file {} exists. Open Settings > Security and choose \"Store the key in a \
                 local file\" to use it.",
                if *secrets == 1 { "secret" } else { "secrets" },
                stray.display(),
            ),
            Self::MasterKeyMissing { secrets, key_file: None, .. } => write!(
                f,
                "The master key of {secrets} saved {} is missing from the {CREDENTIAL_STORE_LABEL} \
                 (or does not match), so they cannot be read.{} Use {RESET_ACTION} (command \
                 palette) and enter the passwords again{}.",
                if *secrets == 1 { "secret" } else { "secrets" },
                // Where several keyrings exist, the key may be in the other one: not a reset yet.
                if crate::key_home::FALLBACK_SUPPORTED {
                    " If you use another keyring or desktop session (for example GNOME and KDE), \
                     open tablex there first: the key is most likely in that one."
                } else {
                    ""
                },
                if crate::key_home::FALLBACK_SUPPORTED { " only as the last resort" } else { "" },
            ),
            // The key is meant to be in a file: the passwords may well be fine, so the reset is
            // only the last resort.
            Self::MasterKeyMissing { secrets, key_file: Some(key_file), .. } => write!(
                f,
                "The master key of {secrets} saved {} is missing from {} (or does not match), so \
                 they cannot be read. If the key is still in the system keyring, open Settings > \
                 Security and choose \"Move the key to the system keyring\"; otherwise put the key \
                 file back, or, if it is gone for good, use {RESET_ACTION} (command palette) as the \
                 last resort and enter the passwords again.",
                if *secrets == 1 { "secret" } else { "secrets" },
                key_file.display(),
            ),
            Self::KeyUnreachable { secrets } => write!(
                f,
                "The key of {secrets} saved {} is most likely in a system keyring that is not \
                 running now. Start or unlock it (or run tablex in the desktop session) and \
                 restart tablex; nothing was changed.",
                if *secrets == 1 { "secret" } else { "secrets" },
            ),
            // Short: also shown by `--authorize-keychain`, which is what the user just ran.
            Self::InteractionNotAllowed => f.write_str(
                "macOS would have to ask before it hands the item over (or the login keychain is locked)",
            ),
            Self::UserRefused => f.write_str("access to the item was refused"),
            Self::Locked => f.write_str(
                "tablex is locked by the master password: unlock it (command palette > Unlock tablex) to use the saved passwords",
            ),
            Self::WrongPassword => f.write_str("the master password is not right"),
            Self::Platform(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CredentialError {}

/// The Security.framework result code behind a platform error, when it is one.
#[cfg(target_os = "macos")]
fn os_status(source: &(dyn std::error::Error + 'static)) -> Option<i32> {
    source
        .downcast_ref::<security_framework::base::Error>()
        .map(|error| error.code())
}

#[cfg(not(target_os = "macos"))]
fn os_status(_: &(dyn std::error::Error + 'static)) -> Option<i32> {
    None
}

/// `errSecInteractionNotAllowed`: asking is switched off (or the login keychain is locked).
const INTERACTION_NOT_ALLOWED: i32 = -25308;
/// `errSecUserCanceled` and `errSecAuthFailed`: the answer to the dialog was Cancel / Deny.
const USER_REFUSED: [i32; 2] = [-128, -25293];

/// The typed error of a Security.framework result code (`None`: not one of the typed ones).
fn typed_status(code: i32) -> Option<CredentialError> {
    match code {
        INTERACTION_NOT_ALLOWED => Some(CredentialError::InteractionNotAllowed),
        code if USER_REFUSED.contains(&code) => Some(CredentialError::UserRefused),
        _ => None,
    }
}

impl From<keyring::Error> for CredentialError {
    fn from(error: keyring::Error) -> Self {
        if let keyring::Error::PlatformFailure(source) | keyring::Error::NoStorageAccess(source) = &error {
            if let Some(typed) = os_status(&**source).and_then(typed_status) {
                return typed;
            }
        }
        match error {
            keyring::Error::NoDefaultStore => Self::NoKeyring,
            other => Self::Platform(other.to_string()),
        }
    }
}

/// Where connection secrets live. `account` is the connection id.
pub trait CredentialStore {
    /// `Ok(None)` when nothing is stored (or the stored bytes are not UTF-8).
    fn load(&self, kind: SecretKind, account: &str) -> Result<Option<String>, CredentialError>;
    fn write(&self, kind: SecretKind, account: &str, password: &str)
        -> Result<(), CredentialError>;
    /// Succeeds when there is nothing to delete.
    fn delete(&self, kind: SecretKind, account: &str) -> Result<(), CredentialError>;

    /// Whether a secret is stored, without reading it where the store can tell: the macOS Keychain
    /// asks the user before it hands out an item's data, never for its attributes.
    fn contains(&self, kind: SecretKind, account: &str) -> Result<bool, CredentialError> {
        Ok(self.load(kind, account)?.is_some())
    }

    /// Removes every saved secret of the store so that new ones can be saved ([`RESET_ACTION`]),
    /// the secrets that earlier versions kept as items of the OS store of their own included. The
    /// answer is what could not be removed from the OS store (best effort: empty when all went),
    /// for the front end to say; an error means nothing was reset. Only the encrypted store of the
    /// app database has a table to clear; the others cannot.
    fn reset(&self) -> Result<Vec<String>, CredentialError> {
        Err(CredentialError::Platform(
            "this credential store cannot be reset".into(),
        ))
    }

    /// Gets the store ready for reads: the encrypted store reads its master key (the one item the
    /// OS asks about). Nothing to do for a store without one.
    fn unlock(&self) -> Result<(), CredentialError> {
        Ok(())
    }

    /// Whether the store can be used at all: `false` when none runs (a Linux session without a
    /// Secret Service). Not a read of any secret.
    fn available(&self) -> bool {
        true
    }

    /// The file that holds the master key, when the key lives in one
    /// ([`crate::key_home::Home::File`]); `None` for every store that keeps it elsewhere.
    fn key_file(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// A key file that exists although the key is meant to be elsewhere (see
    /// [`CredentialError::MasterKeyMissing`]); `None` for every store but the key homes.
    fn stray_key_file(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// Where the master password stands: [`VaultStatus::Off`] for every store that has no vault.
    fn vault_status(&self) -> VaultStatus {
        VaultStatus::Off
    }

    /// Turns the master password on: the key of the secrets moves into the vault file, locked by
    /// `password`, and the OS keeps nothing of it. The answer is what could not be removed from
    /// the OS store afterwards (the vault is on regardless); an error means nothing was changed
    /// (or, when the text says so, that an old copy of the key could not be removed).
    fn vault_enable(&self, _password: &str) -> Result<Vec<String>, CredentialError> {
        Err(vault_unsupported())
    }

    /// Reads the key out of the vault into memory.
    fn vault_unlock(&self, _password: &str) -> Result<(), CredentialError> {
        Err(vault_unsupported())
    }

    /// Drops the key from memory; the secrets can not be read until the next unlock.
    fn vault_lock(&self) {}

    /// How long until the idle lock: `idle` after the key was last used, counted at `now` (the
    /// clock is the caller's: tests pass their own). `None` when there is nothing to lock (no
    /// master password, or already locked); zero when it is due.
    fn vault_idle_remaining(&self, _now: std::time::Instant, _idle: std::time::Duration) -> Option<std::time::Duration> {
        None
    }

    /// Locks when the key was last used at least `idle` before `now`. Whether it locked.
    fn vault_lock_if_idle(&self, _now: std::time::Instant, _idle: std::time::Duration) -> bool {
        false
    }

    /// Locks the vault with a new password (asks the old one).
    fn vault_change(&self, _old: &str, _new: &str) -> Result<(), CredentialError> {
        Err(vault_unsupported())
    }

    /// Turns the master password off: the key goes back to the OS store (asks the password).
    fn vault_disable(&self, _password: &str) -> Result<(), CredentialError> {
        Err(vault_unsupported())
    }

    /// Deletes the vault file without the password ("Forgot it", part of [`Self::reset`]).
    fn vault_forget(&self) -> Result<(), CredentialError> {
        Ok(())
    }

    /// Stores `password`; an empty one clears the entry instead.
    fn save(&self, kind: SecretKind, account: &str, password: &str) -> Result<(), CredentialError> {
        if password.is_empty() {
            self.delete(kind, account)
        } else {
            self.write(kind, account, password)
        }
    }

    /// Deletes every secret of a connection (also those of its jump hosts), attempting each
    /// entry even when another fails, and reports all real failures.
    fn delete_all(&self, account: &str) -> Result<(), CredentialError> {
        let jumps = (0..engine_net::MAX_JUMPS).flat_map(|index| {
            [SecretKind::SshPassword, SecretKind::SshPassphrase]
                .into_iter()
                .map(move |kind| (kind, jump_account(account, index)))
        });
        let failures: Vec<_> = SecretKind::ALL
            .into_iter()
            .map(|kind| (kind, account.to_owned()))
            .chain(jumps)
            .filter_map(|(kind, account)| self.delete(kind, &account).err().map(|error| (kind, error)))
            .collect();
        // One cause that needs the user stays typed: the caller says what to do about it.
        if !failures.is_empty() && failures.iter().all(|(_, error)| *error == CredentialError::InteractionNotAllowed) {
            return Err(CredentialError::InteractionNotAllowed);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            let texts: Vec<_> = failures.iter().map(|(kind, error)| format!("{kind:?}: {error}")).collect();
            Err(CredentialError::Platform(texts.join("; ")))
        }
    }
}

/// A store shared behind an `Arc` (the app's) is a store.
impl<T: CredentialStore + ?Sized> CredentialStore for std::sync::Arc<T> {
    fn load(&self, kind: SecretKind, account: &str) -> Result<Option<String>, CredentialError> {
        (**self).load(kind, account)
    }
    fn write(&self, kind: SecretKind, account: &str, password: &str) -> Result<(), CredentialError> {
        (**self).write(kind, account, password)
    }
    fn delete(&self, kind: SecretKind, account: &str) -> Result<(), CredentialError> {
        (**self).delete(kind, account)
    }
    fn contains(&self, kind: SecretKind, account: &str) -> Result<bool, CredentialError> {
        (**self).contains(kind, account)
    }
    fn unlock(&self) -> Result<(), CredentialError> {
        (**self).unlock()
    }
    fn reset(&self) -> Result<Vec<String>, CredentialError> {
        (**self).reset()
    }
    fn available(&self) -> bool {
        (**self).available()
    }
    fn key_file(&self) -> Option<std::path::PathBuf> {
        (**self).key_file()
    }
    fn stray_key_file(&self) -> Option<std::path::PathBuf> {
        (**self).stray_key_file()
    }
    fn vault_status(&self) -> VaultStatus {
        (**self).vault_status()
    }
    fn vault_enable(&self, password: &str) -> Result<Vec<String>, CredentialError> {
        (**self).vault_enable(password)
    }
    fn vault_unlock(&self, password: &str) -> Result<(), CredentialError> {
        (**self).vault_unlock(password)
    }
    fn vault_lock(&self) {
        (**self).vault_lock();
    }
    fn vault_lock_if_idle(&self, now: std::time::Instant, idle: std::time::Duration) -> bool {
        (**self).vault_lock_if_idle(now, idle)
    }
    fn vault_idle_remaining(&self, now: std::time::Instant, idle: std::time::Duration) -> Option<std::time::Duration> {
        (**self).vault_idle_remaining(now, idle)
    }
    fn vault_change(&self, old: &str, new: &str) -> Result<(), CredentialError> {
        (**self).vault_change(old, new)
    }
    fn vault_disable(&self, password: &str) -> Result<(), CredentialError> {
        (**self).vault_disable(password)
    }
    fn vault_forget(&self) -> Result<(), CredentialError> {
        (**self).vault_forget()
    }
}

fn vault_unsupported() -> CredentialError {
    CredentialError::Platform("this credential store has no master password".into())
}

/// Where the master key lives: the OS credential store, or on Linux a file or nowhere when the
/// user chose so ([`crate::key_home`]). One per process, shared by [`default_store`] and the
/// front end's choice dialog and settings.
pub fn key_store() -> std::sync::Arc<crate::key_home::KeyHomeStore<SystemStore>> {
    static STORE: std::sync::OnceLock<std::sync::Arc<crate::key_home::KeyHomeStore<SystemStore>>> =
        std::sync::OnceLock::new();
    std::sync::Arc::clone(STORE.get_or_init(|| {
        std::sync::Arc::new(crate::key_home::KeyHomeStore::new(
            SystemStore::new(),
            engine_storage::app_db::default_path().parent().map(std::path::Path::to_owned),
            crate::key_home::FALLBACK_SUPPORTED,
        ))
    }))
}

/// Makes the process-wide "passwords saved" switch ([`crate::key_home::set_passwords_saved`]) follow
/// the saved choice: after "Don't save passwords" every connection asks for its password. Every
/// front end (the app, `tablex-mcp`) calls it at start, before it reads the saved connections.
pub fn apply_saved_choice() {
    crate::key_home::set_passwords_saved(key_store().saves_passwords());
}

/// The store every front end shares: the encrypted secrets table of the app database (`tablex.db` in the app data directory) with
/// its master key in the OS credential store (or where [`key_store`] says). One per process, so the key is read once.
pub fn default_store() -> std::sync::Arc<crate::secret_store::EncryptedStore> {
    static STORE: std::sync::OnceLock<std::sync::Arc<crate::secret_store::EncryptedStore>> =
        std::sync::OnceLock::new();
    std::sync::Arc::clone(STORE.get_or_init(|| {
        std::sync::Arc::new(crate::secret_store::EncryptedStore::new(
            Box::new(key_store()),
            Some(engine_storage::app_db::default_path()),
        ))
    }))
}

/// The OS credential store. `service_override` replaces both service names
/// (isolated entries for the opt-in real-store test).
#[derive(Debug, Default, Clone)]
pub struct SystemStore {
    service_override: Option<String>,
}

impl SystemStore {
    pub const fn new() -> Self {
        Self {
            service_override: None,
        }
    }

    fn entry(&self, kind: SecretKind, account: &str) -> Result<keyring::Entry, CredentialError> {
        let service = self.service_override.as_deref().unwrap_or(kind.service());
        Ok(keyring::Entry::new(service, account)?)
    }
}

impl CredentialStore for SystemStore {
    fn load(&self, kind: SecretKind, account: &str) -> Result<Option<String>, CredentialError> {
        #[cfg(feature = "testing")]
        if let Some(items) = memory::items() {
            return Ok(items.get(&(kind, account.to_owned())).cloned());
        }
        match self.entry(kind, account)?.get_password() {
            Ok(password) => Ok(Some(password)),
            Err(keyring::Error::NoEntry) => Ok(None),
            // A damaged master key item must not read as "no key": a new one would orphan the secrets.
            Err(keyring::Error::BadEncoding(_)) if kind != SecretKind::MasterKey => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn write(
        &self,
        kind: SecretKind,
        account: &str,
        password: &str,
    ) -> Result<(), CredentialError> {
        #[cfg(feature = "testing")]
        if let Some(mut items) = memory::items() {
            items.insert((kind, account.to_owned()), password.to_owned());
            return Ok(());
        }
        Ok(self.entry(kind, account)?.set_password(password)?)
    }

    /// The item's attributes only: reading its data would make macOS ask the user (again) when this
    /// build is not on the item's access list, as with an item an earlier version saved.
    #[cfg(target_os = "macos")]
    fn contains(&self, kind: SecretKind, account: &str) -> Result<bool, CredentialError> {
        #[cfg(feature = "testing")]
        if let Some(items) = memory::items() {
            return Ok(items.contains_key(&(kind, account.to_owned())));
        }
        use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
        /// `errSecItemNotFound`.
        const NOT_FOUND: i32 = -25300;
        let service = self.service_override.as_deref().unwrap_or(kind.service());
        let found = ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(service)
            .account(account)
            .load_attributes(true)
            .limit(Limit::Max(1))
            .search();
        match found {
            Ok(items) => Ok(!items.is_empty()),
            Err(error) if error.code() == NOT_FOUND => Ok(false),
            Err(error) => Err(typed_status(error.code()).unwrap_or_else(|| CredentialError::Platform(error.to_string()))),
        }
    }

    /// Whether a Secret Service (Linux), the Keychain or the Credential Manager is there: the
    /// store was initialised (once per process: a provider started later needs a restart).
    fn available(&self) -> bool {
        #[cfg(feature = "testing")]
        if memory::items().is_some() {
            return true;
        }
        keyring::Entry::store_status().is_ok()
    }

    fn delete(&self, kind: SecretKind, account: &str) -> Result<(), CredentialError> {
        #[cfg(feature = "testing")]
        if let Some(mut items) = memory::items() {
            items.remove(&(kind, account.to_owned()));
            return Ok(());
        }
        match self.entry(kind, account) {
            // No store running: nothing was ever saved here.
            Err(CredentialError::NoKeyring) => Ok(()),
            Err(error) => Err(error),
            Ok(entry) => match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(error) => Err(error.into()),
            },
        }
    }
}

/// A soak run (`tablex-gpui --features soak`) must never touch the OS credential store: after
/// [`keep_secrets_in_memory`] every [`SystemStore`] of the process reads and writes a map instead.
#[cfg(feature = "testing")]
mod memory {
    use super::SecretKind;
    use std::collections::HashMap;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    type Items = Mutex<HashMap<(SecretKind, String), String>>;
    static ITEMS: OnceLock<Items> = OnceLock::new();

    pub(super) fn on() {
        ITEMS.get_or_init(Items::default);
    }

    pub(super) fn items() -> Option<MutexGuard<'static, HashMap<(SecretKind, String), String>>> {
        ITEMS.get().map(|items| items.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }
}

/// Keeps every secret of this process in memory (call it before anything reads the credential store).
#[cfg(feature = "testing")]
pub fn keep_secrets_in_memory() {
    memory::on();
}

#[cfg(any(test, feature = "testing"))]
pub mod fake {
    use super::*;
    use std::{cell::RefCell, collections::HashMap};

    /// In-memory store; `failing` makes deleting that kind fail.
    #[derive(Default)]
    pub struct MemoryStore {
        pub items: RefCell<HashMap<(SecretKind, String), String>>,
        pub failing: Option<SecretKind>,
        pub unavailable: bool,
    }

    /// An in-memory OS store that can be shared between threads (the key home and the encrypted
    /// store of an app test): items, and switches for "no Secret Service" and "this delete fails".
    #[derive(Default)]
    pub struct SyncMemoryStore {
        pub items: std::sync::Mutex<HashMap<(SecretKind, String), String>>,
        pub failing_delete: std::sync::atomic::AtomicBool,
    }

    impl SyncMemoryStore {
        pub fn items(&self) -> std::sync::MutexGuard<'_, HashMap<(SecretKind, String), String>> {
            self.items.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }

    impl CredentialStore for SyncMemoryStore {
        fn load(&self, kind: SecretKind, account: &str) -> Result<Option<String>, CredentialError> {
            Ok(self.items().get(&(kind, account.to_string())).cloned())
        }
        fn write(&self, kind: SecretKind, account: &str, password: &str) -> Result<(), CredentialError> {
            self.items().insert((kind, account.to_string()), password.to_string());
            Ok(())
        }
        fn delete(&self, kind: SecretKind, account: &str) -> Result<(), CredentialError> {
            if self.failing_delete.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(CredentialError::Platform("keychain locked".into()));
            }
            self.items().remove(&(kind, account.to_string()));
            Ok(())
        }
    }

    impl CredentialStore for MemoryStore {
        fn load(&self, kind: SecretKind, account: &str) -> Result<Option<String>, CredentialError> {
            if self.unavailable {
                return Err(CredentialError::NoKeyring);
            }
            Ok(self
                .items
                .borrow()
                .get(&(kind, account.to_string()))
                .cloned())
        }

        fn write(
            &self,
            kind: SecretKind,
            account: &str,
            password: &str,
        ) -> Result<(), CredentialError> {
            if self.unavailable {
                return Err(CredentialError::NoKeyring);
            }
            self.items
                .borrow_mut()
                .insert((kind, account.to_string()), password.to_string());
            Ok(())
        }

        fn available(&self) -> bool {
            !self.unavailable
        }

        fn delete(&self, kind: SecretKind, account: &str) -> Result<(), CredentialError> {
            if self.failing == Some(kind) {
                return Err(CredentialError::Platform("keychain locked".into()));
            }
            self.items.borrow_mut().remove(&(kind, account.to_string()));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::MemoryStore;
    use super::*;

    /// The OS store is never reached once a soak run keeps secrets in memory (the test would hang or prompt on a
    /// machine whose store is locked if it were).
    #[cfg(feature = "testing")]
    #[test]
    fn the_system_store_keeps_secrets_in_memory_when_asked() {
        keep_secrets_in_memory();
        let store = SystemStore::new();
        assert!(store.available());
        assert_eq!(store.load(SecretKind::Database, "soak-id").unwrap(), None);
        store.write(SecretKind::Database, "soak-id", "pw").unwrap();
        assert_eq!(store.load(SecretKind::Database, "soak-id").unwrap().as_deref(), Some("pw"));
        store.delete(SecretKind::Database, "soak-id").unwrap();
        assert_eq!(store.load(SecretKind::Database, "soak-id").unwrap(), None);
    }

    #[test]
    fn save_load_and_clear_round_trip_per_kind() {
        let store = MemoryStore::default();
        store.save(SecretKind::Database, "id", "pw").unwrap();
        store.save(SecretKind::Proxy, "id", "proxy-pw").unwrap();
        assert_eq!(
            store.load(SecretKind::Database, "id").unwrap().as_deref(),
            Some("pw")
        );
        assert_eq!(
            store.load(SecretKind::Proxy, "id").unwrap().as_deref(),
            Some("proxy-pw")
        );
        store.save(SecretKind::Database, "id", "").unwrap();
        assert_eq!(store.load(SecretKind::Database, "id").unwrap(), None);
        assert_eq!(
            store.load(SecretKind::Proxy, "id").unwrap().as_deref(),
            Some("proxy-pw")
        );
    }

    #[test]
    fn delete_all_attempts_every_kind_and_reports_real_failures() {
        let store = MemoryStore {
            failing: Some(SecretKind::Database),
            ..MemoryStore::default()
        };
        store.write(SecretKind::Proxy, "id", "proxy-pw").unwrap();
        let error = store.delete_all("id").expect_err("database delete fails");
        assert!(error.to_string().contains("Database: keychain locked"));
        // The proxy secret was still cleaned up.
        assert_eq!(store.load(SecretKind::Proxy, "id").unwrap(), None);

        let clean = MemoryStore::default();
        assert!(clean.delete_all("missing").is_ok());
    }

    #[test]
    fn the_ai_key_has_its_own_service_and_survives_deleting_a_connection() {
        assert_eq!(SecretKind::AiApiKey.service(), "tablex.ai.api_key");
        assert!(!SecretKind::ALL.contains(&SecretKind::AiApiKey));
        let store = MemoryStore::default();
        store
            .save(SecretKind::AiApiKey, "anthropic", "sk-test")
            .unwrap();
        store.save(SecretKind::Database, "anthropic", "pw").unwrap();
        store.delete_all("anthropic").unwrap();
        assert_eq!(store.load(SecretKind::Database, "anthropic").unwrap(), None);
        assert_eq!(
            store
                .load(SecretKind::AiApiKey, "anthropic")
                .unwrap()
                .as_deref(),
            Some("sk-test")
        );
    }

    #[test]
    fn an_interaction_not_allowed_keychain_error_is_typed_and_names_the_fix() {
        // Only error values are built: the Keychain is not touched.
        #[cfg(target_os = "macos")]
        {
            let status = |code| {
                keyring::Error::PlatformFailure(Box::new(security_framework::base::Error::from_code(code)))
            };
            assert_eq!(CredentialError::from(status(-25308)), CredentialError::InteractionNotAllowed);
            // Cancel and Deny are the user's answer, not a failure of the store.
            assert_eq!(CredentialError::from(status(-128)), CredentialError::UserRefused);
            assert_eq!(CredentialError::from(status(-25293)), CredentialError::UserRefused);
            assert!(matches!(CredentialError::from(status(-25299)), CredentialError::Platform(_)));
        }
        // What an agent is told: the way to authorise, the locked keychain, the command given.
        let text = keychain_access_needed(None);
        assert!(text.contains("Allow Keychain access") && text.contains("login keychain is locked"), "{text}");
        assert!(text.contains("`tablex-mcp --authorize-keychain`"), "{text}");
        assert!(keychain_access_needed(Some("'/x y/tablex-mcp' --authorize-keychain"))
            .contains("run '/x y/tablex-mcp' --authorize-keychain in a terminal"));
        // The error's own text is short: `--authorize-keychain` prints it to the user who just ran it.
        let short = CredentialError::InteractionNotAllowed.to_string();
        assert!(!short.contains("Driver Manager") && short.contains("login keychain is locked"), "{short}");
    }

    #[test]
    fn delete_all_keeps_an_interaction_error_typed_and_flattens_mixed_failures() {
        struct Asks(bool);
        impl CredentialStore for Asks {
            fn load(&self, _: SecretKind, _: &str) -> Result<Option<String>, CredentialError> {
                Ok(None)
            }
            fn write(&self, _: SecretKind, _: &str, _: &str) -> Result<(), CredentialError> {
                Ok(())
            }
            fn delete(&self, kind: SecretKind, _: &str) -> Result<(), CredentialError> {
                if self.0 && kind == SecretKind::Proxy {
                    Err(CredentialError::Platform("keychain locked".into()))
                } else {
                    Err(CredentialError::InteractionNotAllowed)
                }
            }
        }
        assert_eq!(Asks(false).delete_all("id"), Err(CredentialError::InteractionNotAllowed));
        let mixed = Asks(true).delete_all("id").unwrap_err();
        assert!(matches!(&mixed, CredentialError::Platform(text) if text.contains("Proxy: keychain locked")), "{mixed}");
    }

    #[test]
    fn missing_keyring_is_a_typed_error_with_the_platform_label() {
        let store = MemoryStore {
            unavailable: true,
            ..MemoryStore::default()
        };
        let error = store.save(SecretKind::Database, "id", "pw").unwrap_err();
        assert_eq!(error, CredentialError::NoKeyring);
        assert_eq!(
            error.to_string(),
            format!("No {CREDENTIAL_STORE_LABEL} available; the password will not be saved")
        );
        assert_eq!(
            CredentialError::from(keyring::Error::NoDefaultStore),
            CredentialError::NoKeyring
        );
    }

    /// Real Credential Manager / Secret Service round trip against a unique service; run with
    /// `cargo test -p engine-connect -- --ignored real_store_round_trip`. The item is deleted at the end.
    #[cfg(not(target_os = "macos"))]
    #[test]
    #[ignore = "touches the real credential store"]
    fn real_store_round_trip() {
        let store = SystemStore {
            service_override: Some(format!("tablex.test.{}", uuid::Uuid::new_v4())),
        };
        assert!(store.available(), "a credential store runs");
        let account = "ROUND-TRIP-ACCOUNT";
        assert_eq!(store.load(SecretKind::Database, account).unwrap(), None);
        store.save(SecretKind::Database, account, "p@ss wörd").unwrap();
        assert_eq!(store.load(SecretKind::Database, account).unwrap().as_deref(), Some("p@ss wörd"));
        store.save(SecretKind::Database, account, "second").unwrap();
        assert_eq!(store.load(SecretKind::Database, account).unwrap().as_deref(), Some("second"));
        store.delete(SecretKind::Database, account).unwrap();
        assert_eq!(store.load(SecretKind::Database, account).unwrap(), None);
        store.delete(SecretKind::Database, account).unwrap();
    }

    /// Where no Secret Service runs (no session bus, or a bus with nobody owning
    /// `org.freedesktop.secrets`): `cargo test -p engine-connect -- --ignored real_store_without_service`
    /// with `DBUS_SESSION_BUS_ADDRESS` pointing at such a bus.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    #[ignore = "needs a session with no Secret Service"]
    fn real_store_without_service_is_no_keyring_not_another_error() {
        let store = SystemStore {
            service_override: Some(format!("tablex.test.{}", uuid::Uuid::new_v4())),
        };
        assert!(!store.available());
        assert_eq!(store.load(SecretKind::Database, "a"), Err(CredentialError::NoKeyring));
        assert_eq!(store.save(SecretKind::Database, "a", "pw"), Err(CredentialError::NoKeyring));
        store.delete(SecretKind::Database, "a").unwrap();
    }

    /// Real Keychain round trip against a unique service; run with
    /// `cargo test -p engine-connect -- --ignored keychain_round_trip`.
    /// Also proves items written by the old Security.framework backend (and the
    /// Swift app) under the same service/account stay readable.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "touches the real login Keychain"]
    fn keychain_round_trip_is_compatible_with_security_framework_items() {
        let service = format!("tablex.test.{}", uuid::Uuid::new_v4());
        let store = SystemStore {
            service_override: Some(service.clone()),
        };
        let account = "ROUND-TRIP-ACCOUNT";
        let cleanup = || {
            let _ = security_framework::passwords::delete_generic_password(&service, account);
        };
        cleanup();

        assert_eq!(store.load(SecretKind::Database, account).unwrap(), None);
        store
            .save(SecretKind::Database, account, "p@ss wörd")
            .unwrap();
        assert_eq!(
            store
                .load(SecretKind::Database, account)
                .unwrap()
                .as_deref(),
            Some("p@ss wörd")
        );
        // Written by keyring, read by the old backend's API.
        assert_eq!(
            security_framework::passwords::get_generic_password(&service, account).unwrap(),
            "p@ss wörd".as_bytes()
        );
        // Written by the old backend's API, read by keyring (overwrites in place).
        security_framework::passwords::set_generic_password(&service, account, b"legacy").unwrap();
        assert_eq!(
            store
                .load(SecretKind::Database, account)
                .unwrap()
                .as_deref(),
            Some("legacy")
        );
        store.delete(SecretKind::Database, account).unwrap();
        assert_eq!(store.load(SecretKind::Database, account).unwrap(), None);
        // Deleting what is gone is fine.
        store.delete(SecretKind::Database, account).unwrap();
        cleanup();
    }
}
