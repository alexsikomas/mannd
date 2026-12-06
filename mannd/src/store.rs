//! # Store
//!
//! State persistence for mannd.
//!
//! ## Tables
//! The store currently has the following tables:
//! [`APPLICATION_TABLE`], [`WG_TABLE`], [`WPA_TABLE`]
//!
//! [`APPLICATION_TABLE`] is used for storing the application's
//! last state, ensures continity between sessions.
//!
//! [`WG_TABLE`] stores metadata for wireguard configuration files.
//! It caches data found in [`WG_DIR`], i.e. files ending in .conf
//! and their attributes.
//!
//! It also contains a country code, this is still under-development.
//! See [wireguard](crate::wireguard) for more.

use derive_builder::Builder;
use postcard::{from_bytes, to_allocvec};
use redb::{
    Database, ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable,
    ReadableTableMetadata, TableDefinition, TableError, backends::FileBackend,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fmt, fs,
    io::{self, ErrorKind},
};
use tracing::instrument;

use crate::{
    context,
    error::ManndError,
    safe_fs::SafeDir,
    wireless::{
        common::NetworkFlags,
        wifi_config::{BandType, MacRandomization},
    },
};

const APP_STATE_KEY: &str = "app_state";
const WPA_STATE_KEY: &str = "wpa_state";
const DB_FILE_NAME: &str = "mannd.redb";
const DB_BACKUP_NAME: &str = "mannd.redb.bak";

#[derive(Debug)]
pub struct ManndStore {
    database: Database,
}

impl ManndStore {
    #[instrument(err)]
    pub fn init() -> Result<Self, ManndError> {
        let ctx = context();
        let storage = SafeDir::open_storage(&ctx.home, &ctx.storage, ctx.uid)?;
        let owner = unsafe { libc::geteuid() };
        let state_dir = storage.ensure_private_subdir("daemon", owner)?;
        Self::init_in_dir(&state_dir, Some(&storage), owner)
    }

    fn init_in_dir(
        state_dir: &SafeDir,
        legacy_dir: Option<&SafeDir>,
        owner: u32,
    ) -> Result<Self, ManndError> {
        let file = match state_dir.open_private_file(DB_FILE_NAME, owner) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let mut file = state_dir.create_private_file(DB_FILE_NAME, owner)?;
                if let Some(legacy_dir) = legacy_dir {
                    match legacy_dir.open_read_file(DB_FILE_NAME) {
                        Ok(mut old_file) => {
                            io::copy(&mut old_file, &mut file)?;
                            file.sync_all()?;
                        }
                        Err(e) if e.kind() == ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                file
            }
            Err(e) => return Err(e.into()),
        };

        let store = match Self::open_and_validate(file) {
            Ok(store) => store,
            Err(e) if is_incompatible_store_error(&e) => {
                tracing::warn!(
                    "Incompatible store format in {DB_FILE_NAME}, backing up to {DB_BACKUP_NAME}: {e}"
                );
                state_dir.rename_file(DB_FILE_NAME, DB_BACKUP_NAME)?;
                let fresh = state_dir.create_private_file(DB_FILE_NAME, owner)?;
                let database = Database::builder().create_with_backend(FileBackend::new(fresh)?)?;
                Self { database }
            }
            Err(e) => return Err(e),
        };

        Ok(store)
    }

    fn open_and_validate(file: fs::File) -> Result<Self, ManndError> {
        let database = Database::builder().create_with_backend(FileBackend::new(file)?)?;
        let store = Self { database };
        let _ = store.read_key::<ApplicationState>(APPLICATION_TABLE, APP_STATE_KEY)?;
        let _ = store.read_key::<WpaState>(APPLICATION_TABLE, WPA_STATE_KEY)?;
        Ok(store)
    }

    #[must_use]
    pub const fn init_from_db(database: Database) -> Self {
        Self { database }
    }
}

fn is_incompatible_store_error(err: &ManndError) -> bool {
    match err {
        ManndError::Postcard(_)
        | ManndError::RedbDatabase(
            redb::DatabaseError::UpgradeRequired(_)
            | redb::DatabaseError::Storage(redb::StorageError::Corrupted(_)),
        ) => true,
        ManndError::RedbDatabase(redb::DatabaseError::Storage(redb::StorageError::Io(io_err))) => {
            io_err.kind() == ErrorKind::InvalidData
        }
        _ => false,
    }
}

const APPLICATION_TABLE: TableDefinition<String, &[u8]> = TableDefinition::new("app_state_table");

/// All state here is taken from the last
/// time the app was run
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ApplicationState {
    pub wg_running: bool,
    /// Networks that have been connected to
    #[serde(default)]
    pub saved_networks: Vec<NetworkProfile>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct WpaState {
    /// Name of the last used interface, restored on the next startup
    #[serde(default)]
    pub active_interface_name: Option<String>,
}

/// Application State
impl ManndStore {
    /// Returns the default app state if the table hasn't been made, or if
    /// what is stored was written by an incompatible version.
    #[instrument(err, skip(self))]
    pub fn get_app_state(&self) -> Result<ApplicationState, ManndError> {
        match self.read_key(APPLICATION_TABLE, APP_STATE_KEY) {
            Ok(state) => Ok(state.unwrap_or_default()),
            Err(ManndError::Postcard(e)) => {
                tracing::warn!("Stored app state is unreadable, starting from defaults. {e}");
                Ok(ApplicationState::default())
            }
            Err(e) => Err(e),
        }
    }

    // the state holds saved passphrases, keep it out of the span
    #[instrument(err, skip_all)]
    pub fn write_app_state(&self, state: &ApplicationState) -> Result<(), ManndError> {
        self.write_key(APPLICATION_TABLE, APP_STATE_KEY, state)
    }

    pub fn get_wpa_state(&self) -> Result<WpaState, ManndError> {
        // Fall back to default when the stored binary format doesn't match
        // (e.g. after a migration that changed WpaState's fields).
        Ok(self
            .read_key(APPLICATION_TABLE, WPA_STATE_KEY)
            .unwrap_or(None)
            .unwrap_or_default())
    }

    pub fn write_wpa_state(&self, state: &WpaState) -> Result<(), ManndError> {
        self.write_key(APPLICATION_TABLE, WPA_STATE_KEY, state)
    }
}

impl ManndStore {
    fn read_key<T: for<'de> Deserialize<'de> + Default>(
        &self,
        table: TableDefinition<'static, String, &[u8]>,
        key: &str,
    ) -> Result<Option<T>, ManndError> {
        let read = self.database.begin_read()?;
        let Some(table) = read.open_table_opt(table)? else {
            return Ok(None);
        };
        match table.get(key.to_string())? {
            Some(data) => Ok(Some(from_bytes(data.value())?)),
            None => Ok(None),
        }
    }

    fn write_key<T: Serialize>(
        &self,
        table: TableDefinition<'static, String, &[u8]>,
        key: &str,
        val: &T,
    ) -> Result<(), ManndError> {
        let write = self.database.begin_write()?;
        {
            let mut table = write.open_table(table)?;
            let data = to_allocvec(val)?;
            table.insert(key.to_string(), data.as_slice())?;
        }
        write.commit()?;
        Ok(())
    }
}

const WG_TABLE: TableDefinition<String, &[u8]> = TableDefinition::new("wg_table");
pub const WG_DIR: &str = "/etc/wireguard/";

// since last_used is the first item derive eq to compare by time
#[derive(Debug, Eq, PartialEq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WgMeta {
    // unix timestamp if 0 not used
    pub last_used: u64,
    // ISO 3166-1 alpha-2
    pub country: [u8; 2],
}

/// Wiregard store
impl ManndStore {
    /// Searches `WG_DIR` for .conf file, returning a hashmap of the filename
    /// and metadata information in the form of `WgMeta`, country field is
    /// uninitialised
    #[instrument(err, skip(self))]
    pub fn write_wg_files(&self) -> Result<(), ManndError> {
        let mut files: HashMap<String, WgMeta> = HashMap::default();
        let dir = match fs::read_dir(WG_DIR) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(ManndError::IoError(e)),
        };

        for entry in dir {
            let entry = entry?;
            if entry.path().extension().is_some_and(|ext| ext == "conf") {
                let meta = fs::metadata(entry.path())?;
                if !meta.is_file() {
                    continue;
                }
                let filename = entry.file_name().into_string().map_err(|_| {
                    ManndError::OperationFailed(
                        "OsString couldn't be converted to string".to_string(),
                    )
                })?;

                files.insert(
                    filename,
                    WgMeta {
                        last_used: 0,
                        country: [0, 0],
                    },
                );
            }
        }

        let db_data = match self.get_wg_data() {
            Ok(Some(data)) => Some(data),
            Ok(None) => None,
            Err(e) => {
                return Err(e);
            }
        };

        let write = self.database.begin_write()?;
        {
            let mut table = write.open_table(WG_TABLE)?;
            for file in files.keys() {
                let data = files.get(file).unwrap();
                let name = file.clone();

                // check against db data to not overwrite
                // stored country flags
                if let Some(found_data) = &db_data {
                    if let Some(stored_data) = found_data.get(&name) {
                        let meta = WgMeta {
                            country: stored_data.country,
                            ..*data
                        };
                        let meta_bytes = to_allocvec(&meta)?;
                        table.insert(file.clone(), meta_bytes.as_slice())?;
                    } else {
                        let meta_bytes = to_allocvec(&data)?;
                        table.insert(file.clone(), meta_bytes.as_slice())?;
                    }
                } else {
                    let meta_bytes = to_allocvec(&data)?;
                    table.insert(file.clone(), meta_bytes.as_slice())?;
                }
            }
        }
        write.commit()?;
        Ok(())
    }

    #[instrument(err, skip(self))]
    fn get_wg_data(&self) -> Result<Option<HashMap<String, WgMeta>>, ManndError> {
        let read = self.database.begin_read()?;

        let Some(table) = read.open_table_opt(WG_TABLE)? else {
            return Ok(None);
        };

        let mut data: HashMap<String, WgMeta> =
            HashMap::with_capacity(usize::try_from(table.len()?)?);

        for item in table.iter()? {
            let (k, v) = item?;
            data.insert(k.value(), from_bytes(v.value())?);
        }
        Ok(Some(data))
    }

    #[instrument(err, skip(self))]
    pub fn ordered_wg_files(&self) -> Result<(Vec<String>, Vec<WgMeta>), ManndError> {
        let mut names: Vec<String> = vec![];
        let mut meta: Vec<WgMeta> = vec![];

        let read = self.database.begin_read()?;
        let table = match read.open_table(WG_TABLE) {
            Ok(t) => t,
            Err(TableError::TableDoesNotExist(_)) => return Ok((vec![], vec![])),
            Err(e) => return Err(ManndError::RedbTable(e)),
        };

        for item in table.iter()? {
            let (k, v) = item?;
            names.push(k.value());
            meta.push(from_bytes(v.value())?);
        }

        // sort by filename then use time
        let mut zipped: Vec<_> = names.into_iter().zip(meta).collect();
        zipped.sort_by(|(n1, m1), (n2, m2)| n1.cmp(n2).then(m2.cmp(m1)));

        Ok(zipped.into_iter().unzip())
    }
}

/// Redacted credential wrapper. Intentionally omits equality and `Display`
/// so secrets cannot leak into logs or affect network matching.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum SecurityKind {
    Open,
    Owe,
    Wpa2,
    Wpa3Sae,
    Wpa3Transition,
    Enterprise,
    Unsupported,
}

impl SecurityKind {
    #[must_use]
    pub const fn is_supported(self) -> bool {
        matches!(
            self,
            Self::Open | Self::Owe | Self::Wpa2 | Self::Wpa3Sae | Self::Wpa3Transition
        )
    }

    #[must_use]
    pub const fn key_string(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Owe => "owe",
            Self::Wpa2 => "wpa2",
            Self::Wpa3Sae | Self::Wpa3Transition => "wpa3",
            Self::Enterprise => "enterprise",
            Self::Unsupported => "unsupported",
        }
    }
}

impl fmt::Display for SecurityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key_string())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub enum WifiCredentials {
    #[default]
    None,
    Passphrase(Secret),
    PskHex(Secret),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct NetworkId {
    pub ssid: String,
    pub security: SecurityKind,
    /// Set only when explicitly pinned to an AP, normalized lowercase.
    pub pinned_bssid: Option<String>,
}

impl NetworkId {
    #[must_use]
    pub fn new(ssid: impl Into<String>, security: SecurityKind) -> Self {
        Self {
            ssid: ssid.into(),
            security,
            pinned_bssid: None,
        }
    }

    #[must_use]
    pub fn with_pinned_bssid(mut self, bssid: Option<String>) -> Self {
        self.pinned_bssid = bssid.map(|b| b.trim().to_ascii_lowercase());
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkSummary {
    pub id: NetworkId,
    pub flags: NetworkFlags,
    pub signal_dbm: Option<i16>,
    /// Best or current AP BSSID seen in scan; informational, not a pin.
    pub seen_bssid: Option<String>,
    pub freq_mhz: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkOptions {
    pub hidden: bool,
    pub autoconnect: bool,
    pub priority: i32,
    pub bssid_blacklist: Vec<String>,
    pub mac_randomization: Option<MacRandomization>,
    pub pmf: Option<PmfMode>,
    pub sae_pwe: Option<SaePwe>,
    pub pref_ghz: Option<Ghz>,
    pub wpa_policy_override: Option<WpaNetworkPolicyOverride>,
}

impl Default for NetworkOptions {
    fn default() -> Self {
        Self {
            hidden: false,
            autoconnect: true,
            priority: 0,
            bssid_blacklist: Vec::new(),
            mac_randomization: None,
            pmf: None,
            sae_pwe: None,
            pref_ghz: None,
            wpa_policy_override: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkProfile {
    pub id: NetworkId,
    pub credentials: WifiCredentials,
    pub options: NetworkOptions,
}

impl NetworkProfile {
    #[must_use]
    pub const fn new(id: NetworkId, credentials: WifiCredentials, options: NetworkOptions) -> Self {
        Self {
            id,
            credentials,
            options,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Ghz {
    Two,
    Five,
    Six,
}

impl From<u16> for Ghz {
    fn from(value: u16) -> Self {
        match value {
            2000..3000 => Self::Two,
            5000..5900 => Self::Five,
            5900..7000 => Self::Six,
            _ => Self::Two,
        }
    }
}

impl From<Ghz> for &'static str {
    fn from(val: Ghz) -> Self {
        match val {
            Ghz::Two => "2412 2417 2422 2427 2432 2437 2442 2447 2452 2457 2462 2467 2472",
            Ghz::Five => {
                "5180 5200 5220 5240 5260 5280 5300 5320 5500 5520 5540 5560 5580 5600 5620 5640 5660 5680 5700 5720 5745 5765 5785 5805 5825"
            }
            Ghz::Six => {
                "5955 5975 5995 6015 6035 6055 6075 6095 6115 6135 6155 6175 6195 6215 6235 6255 6275 6295 6315 6335 6355 6375 6395 6415 6435 6455 6475 6495 6515 6535 6555 6575 6595 6615 6635 6655 6675 6695 6715 6735 6755 6775 6795 6815 6835 6855 6875 6895 6915 6935 6955 6975 6995 7015 7035 7055 7075 7095 7115"
            }
        }
    }
}

#[derive(Builder, Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WpaNetworkPolicyOverride {
    #[builder(default = "vec![]")]
    pub allow_freq_mhz: Vec<u32>,
    #[builder(default = "None")]
    pub band_type: Option<BandType>,

    #[builder(default = "None")]
    pub pmf: Option<PmfMode>,
    #[builder(default = "None")]
    pub sae_pwe: Option<SaePwe>,

    #[builder(default = "None")]
    pub mac_randomization: Option<MacRandomization>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum PmfMode {
    Disabled, // pmf=0
    Optional, // pmf=1 (WPA2)
    Required, // pmf=2 (WPA3)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum SaePwe {
    HuntAndPeck,   // sae_pwe=0    older
    HashToElement, // sae_pwe=1
    Both,          // sae_pwe=2    wpa_supplicant default
}

pub trait ReadTransactionExt {
    fn open_table_opt<K, V>(
        &self,
        table: TableDefinition<'_, K, V>,
    ) -> Result<Option<ReadOnlyTable<K, V>>, TableError>
    where
        K: redb::Key + 'static,
        V: redb::Value + 'static;
}

impl ReadTransactionExt for ReadTransaction {
    fn open_table_opt<K, V>(
        &self,
        table: TableDefinition<'_, K, V>,
    ) -> Result<Option<ReadOnlyTable<K, V>>, TableError>
    where
        K: redb::Key + 'static,
        V: redb::Value + 'static,
    {
        match self.open_table(table) {
            Ok(table) => Ok(Some(table)),
            Err(TableError::TableDoesNotExist(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undecodable_app_state_falls_back_to_default() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let database = Database::create(file.path()).unwrap();
        let write = database.begin_write().unwrap();
        {
            let mut table = write.open_table(APPLICATION_TABLE).unwrap();
            // 0xff is not a bool, which is the first field of the state
            table
                .insert(APP_STATE_KEY.to_string(), [0xff_u8, 0xff].as_slice())
                .unwrap();
        }
        write.commit().unwrap();

        let state = ManndStore::init_from_db(database).get_app_state().unwrap();

        assert!(!state.wg_running);
        assert!(state.saved_networks.is_empty());
    }

    #[test]
    fn application_and_wpa_state_round_trip() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = ManndStore::init_from_db(Database::create(file.path()).unwrap());
        let profile = NetworkProfile::new(
            NetworkId::new("saved-network", SecurityKind::Wpa2),
            WifiCredentials::Passphrase(Secret::new("secret-passphrase")),
            NetworkOptions::default(),
        );
        let app_state = ApplicationState {
            wg_running: true,
            saved_networks: vec![profile.clone()],
        };
        let wpa_state = WpaState {
            active_interface_name: Some("wlan0".to_string()),
        };

        store.write_app_state(&app_state).unwrap();
        store.write_wpa_state(&wpa_state).unwrap();

        let loaded_app = store.get_app_state().unwrap();
        assert!(loaded_app.wg_running);
        assert_eq!(loaded_app.saved_networks.len(), 1);
        assert_eq!(loaded_app.saved_networks[0].id, profile.id);
        assert_eq!(loaded_app.saved_networks[0].options, profile.options);
        match &loaded_app.saved_networks[0].credentials {
            WifiCredentials::Passphrase(secret) => assert_eq!(secret.expose(), "secret-passphrase"),
            other => panic!("unexpected credentials: {other:?}"),
        }
        assert_eq!(
            store.get_wpa_state().unwrap().active_interface_name,
            Some("wlan0".to_string())
        );
    }

    #[test]
    fn debug_formatting_redacts_secrets() {
        let profile = NetworkProfile::new(
            NetworkId::new("home", SecurityKind::Wpa2),
            WifiCredentials::Passphrase(Secret::new("super-secret-value")),
            NetworkOptions::default(),
        );
        let formatted = format!("{profile:?}");
        assert!(!formatted.contains("super-secret-value"));
        assert!(formatted.contains("[REDACTED]"));
    }

    #[test]
    fn missing_database_state_uses_defaults() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = ManndStore::init_from_db(Database::create(file.path()).unwrap());

        let app_state = store.get_app_state().unwrap();
        assert!(!app_state.wg_running);
        assert!(app_state.saved_networks.is_empty());
        assert!(
            store
                .get_wpa_state()
                .unwrap()
                .active_interface_name
                .is_none()
        );
    }

    #[test]
    fn incompatible_app_state_backs_up_and_recreates_store() {
        let dir = tempfile::tempdir().unwrap();
        let owner = unsafe { libc::geteuid() };
        let root = SafeDir::open_home(dir.path(), owner).unwrap();
        let state_dir = root.ensure_private_subdir("daemon", owner).unwrap();

        let db_path = dir.path().join("daemon").join(DB_FILE_NAME);
        let bak_path = dir.path().join("daemon").join(DB_BACKUP_NAME);

        {
            let file = state_dir.create_private_file(DB_FILE_NAME, owner).unwrap();
            let database = Database::builder()
                .create_with_backend(FileBackend::new(file).unwrap())
                .unwrap();
            let write = database.begin_write().unwrap();
            {
                let mut table = write.open_table(APPLICATION_TABLE).unwrap();
                table
                    .insert(APP_STATE_KEY.to_string(), [0xff_u8, 0xff].as_slice())
                    .unwrap();
            }
            write.commit().unwrap();
        }

        let store = ManndStore::init_in_dir(&state_dir, None, owner).unwrap();
        assert!(db_path.exists());
        assert!(bak_path.exists());

        let backup_db = Database::open(&bak_path).unwrap();
        let read = backup_db.begin_read().unwrap();
        let table = read.open_table(APPLICATION_TABLE).unwrap();
        assert_eq!(
            table
                .get(APP_STATE_KEY.to_string())
                .unwrap()
                .unwrap()
                .value(),
            [0xff_u8, 0xff].as_slice()
        );

        let app_state = store.get_app_state().unwrap();
        assert!(!app_state.wg_running);
        assert!(app_state.saved_networks.is_empty());
    }

    #[test]
    fn corrupt_redb_file_backs_up_and_recreates_store() {
        let dir = tempfile::tempdir().unwrap();
        let owner = unsafe { libc::geteuid() };
        let root = SafeDir::open_home(dir.path(), owner).unwrap();
        let state_dir = root.ensure_private_subdir("daemon", owner).unwrap();

        let db_path = dir.path().join("daemon").join(DB_FILE_NAME);
        let bak_path = dir.path().join("daemon").join(DB_BACKUP_NAME);
        {
            let mut file = state_dir.create_private_file(DB_FILE_NAME, owner).unwrap();
            io::Write::write_all(&mut file, b"not a valid redb file").unwrap();
        }

        let store = ManndStore::init_in_dir(&state_dir, None, owner).unwrap();
        assert!(db_path.exists());
        assert_eq!(fs::read(&bak_path).unwrap(), b"not a valid redb file");
        assert!(store.get_app_state().unwrap().saved_networks.is_empty());
    }
}
