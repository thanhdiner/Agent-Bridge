use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

const PAIRING_LIFETIME: Duration = Duration::from_secs(300);
const MAX_DEVICES: usize = 32;

pub fn default_path() -> PathBuf {
    crate::control_center::rust_data().join("SharedGateway/devices.json")
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Owner {
    pub issuer: String,
    pub subject: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Device {
    pub device_id: String,
    pub device_name: String,
    pub owner: Owner,
    token_hash: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
struct Preference {
    owner: Owner,
    device_id: String,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
struct State {
    devices: Vec<Device>,
    preferences: Vec<Preference>,
}

struct Pending {
    device_id: String,
    device_name: String,
    token_hash: String,
    expires: Instant,
    claim: Option<(Owner, String)>,
}

pub struct Store {
    state: State,
    pending: HashMap<String, Pending>,
    path: PathBuf,
    pairing_window: (Instant, u8),
    _lock: File,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "Shared device store must have an absolute path"
        );
        fs::create_dir_all(path.parent().context("Missing device store directory")?)?;
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(lock_path)
            .context("Shared device store is already open or inaccessible")?;
        let state = match fs::read(path) {
            Ok(data) => serde_json::from_slice(&data).context("Invalid shared device store")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(error) => return Err(error).context("Reading the shared device store"),
        };
        Ok(Self {
            state,
            pending: HashMap::new(),
            path: path.to_owned(),
            pairing_window: (Instant::now(), 0),
            _lock: lock,
        })
    }

    pub fn permit_pairing_request(&mut self) -> bool {
        if self.pairing_window.0.elapsed() >= Duration::from_secs(60) {
            self.pairing_window = (Instant::now(), 0);
        }
        if self.pairing_window.1 >= 40 {
            return false;
        }
        self.pairing_window.1 += 1;
        true
    }

    pub fn start(&mut self, name: &str, token: &str) -> Option<(String, String)> {
        self.prune();
        if self.pending.len() >= 512 {
            return None;
        }
        let code = loop {
            let code = random_hex::<8>();
            if !self.pending.contains_key(&code) {
                break code;
            }
        };
        let device_id = format!("device-{}", Uuid::new_v4().simple());
        self.pending.insert(
            code.clone(),
            Pending {
                device_id: device_id.clone(),
                device_name: name.to_owned(),
                token_hash: hash(token),
                expires: Instant::now() + PAIRING_LIFETIME,
                claim: None,
            },
        );
        Some((code, device_id))
    }

    pub fn claim(&mut self, owner: &Owner, code: &str) -> Option<String> {
        self.prune();
        if self.devices(owner).count() >= MAX_DEVICES {
            return None;
        }
        let pending = self.pending.get_mut(&code.to_ascii_uppercase())?;
        let (current, confirmation) = pending
            .claim
            .get_or_insert_with(|| (owner.clone(), random_hex::<8>()));
        (current == owner).then(|| confirmation.clone())
    }

    pub fn confirm(
        &mut self,
        device_id: &str,
        code: &str,
        confirmation_code: &str,
        token: &str,
    ) -> Result<bool> {
        if self.authenticates(device_id, token) {
            return Ok(true);
        }
        self.prune();
        let code = code.to_ascii_uppercase();
        let Some(pending) = self.pending.get(&code) else {
            return Ok(false);
        };
        let Some((owner, confirmation)) = &pending.claim else {
            return Ok(false);
        };
        if pending.device_id != device_id
            || !same(&pending.token_hash, &hash(token))
            || !same(confirmation, &confirmation_code.to_ascii_uppercase())
            || self.devices(owner).count() >= MAX_DEVICES
        {
            return Ok(false);
        }
        let mut next = self.state.clone();
        next.devices.push(Device {
            device_id: pending.device_id.clone(),
            device_name: pending.device_name.clone(),
            owner: owner.clone(),
            token_hash: pending.token_hash.clone(),
        });
        self.save(next)?;
        self.pending.remove(&code);
        Ok(true)
    }

    pub fn authenticates(&self, device_id: &str, token: &str) -> bool {
        valid_hex(token, 64)
            && self.state.devices.iter().any(|device| {
                device.device_id == device_id && same(&device.token_hash, &hash(token))
            })
    }

    pub fn devices<'a>(&'a self, owner: &'a Owner) -> impl Iterator<Item = &'a Device> {
        self.state
            .devices
            .iter()
            .filter(move |device| &device.owner == owner)
    }

    pub fn preferred(&self, owner: &Owner) -> Option<&str> {
        self.state
            .preferences
            .iter()
            .find(|p| &p.owner == owner)
            .map(|p| p.device_id.as_str())
    }

    pub fn set_preferred(&mut self, owner: &Owner, device_id: &str) -> Result<bool> {
        if !self.devices(owner).any(|d| d.device_id == device_id) {
            return Ok(false);
        }
        let mut next = self.state.clone();
        next.preferences.retain(|p| &p.owner != owner);
        next.preferences.push(Preference {
            owner: owner.clone(),
            device_id: device_id.to_owned(),
        });
        self.save(next)?;
        Ok(true)
    }

    pub fn revoke(&mut self, owner: &Owner, device_id: &str) -> Result<bool> {
        if !self.devices(owner).any(|d| d.device_id == device_id) {
            return Ok(false);
        }
        self.remove(device_id)?;
        Ok(true)
    }

    pub fn revoke_self(&mut self, device_id: &str, token: &str) -> Result<bool> {
        if !self.authenticates(device_id, token) {
            return Ok(false);
        }
        self.remove(device_id)?;
        Ok(true)
    }

    fn prune(&mut self) {
        self.pending
            .retain(|_, pending| pending.expires > Instant::now());
    }

    fn remove(&mut self, device_id: &str) -> Result<()> {
        let mut next = self.state.clone();
        next.devices.retain(|d| d.device_id != device_id);
        next.preferences.retain(|p| p.device_id != device_id);
        self.save(next)
    }

    fn save(&mut self, next: State) -> Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(
            self.path.parent().context("Missing store directory")?,
        )?;
        serde_json::to_writer(&mut temporary, &next)?;
        temporary.flush()?;
        temporary.as_file().sync_all()?;
        temporary.persist(&self.path)?;
        self.state = next;
        Ok(())
    }
}

pub fn valid_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn random_hex<const N: usize>() -> String {
    let bytes: [u8; N] = std::array::from_fn(|_| rand::random());
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

fn hash(token: &str) -> String {
    STANDARD.encode(Sha256::digest(token.as_bytes()))
}

fn same(left: &str, right: &str) -> bool {
    bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_persists_and_revocation_is_owner_scoped() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("devices.json");
        let owner = Owner {
            issuer: "https://auth.test/".into(),
            subject: "alice".into(),
        };
        let other = Owner {
            subject: "bob".into(),
            ..owner.clone()
        };
        let token = random_hex::<32>();
        let mut store = Store::open(&path)?;
        assert!(Store::open(&path).is_err());
        let (code, device) = store.start("Windows", &token).unwrap();
        let confirmation = store.claim(&owner, &code.to_ascii_lowercase()).unwrap();
        assert!(store.claim(&other, &code).is_none());
        assert!(!store.confirm(&device, &code, &confirmation, &"0".repeat(64))?);
        assert!(store.confirm(&device, &code, &confirmation, &token)?);
        assert!(store.confirm(&device, &code, &confirmation, &token)?);
        assert!(store.set_preferred(&owner, &device)?);
        assert!(!store.revoke(&other, &device)?);
        drop(store);
        assert!(!fs::read_to_string(&path)?.contains(&token));
        let mut store = Store::open(&path)?;
        assert!(store.authenticates(&device, &token));
        assert_eq!(store.preferred(&owner), Some(device.as_str()));
        assert_eq!(store.devices(&other).count(), 0);
        assert!(store.revoke_self(&device, &token)?);
        assert!(!store.authenticates(&device, &token));
        assert_eq!(store.preferred(&owner), None);
        Ok(())
    }
}
