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
const INVITE_LIFETIME: Duration = Duration::from_secs(600);
const MAX_GRANTS: usize = 32;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_email: Option<String>,
    token_hash: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    grants: Vec<Grant>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Read,
    Write,
    Develop,
}

impl Role {
    pub fn permits(self, access: crate::tools::Access) -> bool {
        use crate::tools::Access;
        match access {
            Access::Read => true,
            Access::Write => matches!(self, Self::Write | Self::Develop),
            _ => self == Self::Develop,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    pub grant_id: String,
    pub account: Owner,
    pub role: Role,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceAccess {
    pub role: Role,
    grant_id: Option<String>,
}

impl DeviceAccess {
    pub fn is_owner(&self) -> bool {
        self.grant_id.is_none()
    }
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
    owner_email: Option<String>,
}

struct Invite {
    id: String,
    device_id: String,
    role: Role,
    expires: Instant,
    claim: Option<(Owner, String)>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteStatus<'a> {
    invite_id: &'a str,
    role: Role,
    claimed_account: Option<&'a Owner>,
}

pub struct Store {
    state: State,
    pending: HashMap<String, Pending>,
    invites: HashMap<String, Invite>,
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
            invites: HashMap::new(),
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
                owner_email: None,
            },
        );
        Some((code, device_id))
    }

    pub fn claim(&mut self, owner: &Owner, code: &str, email: Option<&str>) -> Option<String> {
        self.prune();
        if self.devices(owner).count() >= MAX_DEVICES {
            return None;
        }
        let pending = self.pending.get_mut(&code.to_ascii_uppercase())?;
        let (current, confirmation) = pending
            .claim
            .get_or_insert_with(|| (owner.clone(), random_hex::<8>()));
        if current != owner {
            return None;
        }
        if let Some(email) = email {
            pending.owner_email = Some(email.to_owned());
        }
        Some(confirmation.clone())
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
            owner_email: pending.owner_email.clone(),
            token_hash: pending.token_hash.clone(),
            grants: Vec::new(),
        });
        self.save(next)?;
        self.pending.remove(&code);
        Ok(true)
    }

    pub fn authenticates(&self, device_id: &str, token: &str) -> bool {
        self.authenticated_device(device_id, token).is_some()
    }

    pub fn authenticated_device(&self, device_id: &str, token: &str) -> Option<&Device> {
        if !valid_hex(token, 64) {
            return None;
        }
        let token_hash = hash(token);
        self.state
            .devices
            .iter()
            .find(|device| device.device_id == device_id && same(&device.token_hash, &token_hash))
    }

    pub fn devices<'a>(&'a self, owner: &'a Owner) -> impl Iterator<Item = &'a Device> {
        self.state
            .devices
            .iter()
            .filter(move |device| device.access(owner).is_some())
    }

    pub fn access(&self, caller: &Owner, id: &str) -> Option<DeviceAccess> {
        self.state
            .devices
            .iter()
            .find(|device| device.device_id == id)?
            .access(caller)
    }

    pub fn contains_device(&self, id: &str) -> bool {
        self.state
            .devices
            .iter()
            .any(|device| device.device_id == id)
    }

    pub(crate) fn paired_owner(&self, id: &str) -> Option<Owner> {
        self.state
            .devices
            .iter()
            .find(|d| d.device_id == id)
            .map(|d| d.owner.clone())
    }

    pub fn grants(&self, caller: &Owner, id: &str) -> Option<&[Grant]> {
        let device = self
            .state
            .devices
            .iter()
            .find(|device| device.device_id == id && &device.owner == caller)?;
        Some(&device.grants)
    }

    pub fn pending_invites(&self, owner: &Owner, id: &str) -> Option<Vec<InviteStatus<'_>>> {
        self.grants(owner, id)?;
        let mut invites: Vec<_> = self
            .invites
            .values()
            .filter(|invite| invite.device_id == id && invite.expires > Instant::now())
            .map(|invite| InviteStatus {
                invite_id: &invite.id,
                role: invite.role,
                claimed_account: invite.claim.as_ref().map(|(account, _)| account),
            })
            .collect();
        invites.sort_by_key(|invite| invite.invite_id);
        Some(invites)
    }

    pub fn invite(&mut self, owner: &Owner, id: &str, role: Role) -> Option<(String, String, u64)> {
        self.prune();
        let grants = self.grants(owner, id)?;
        if grants.len() >= MAX_GRANTS
            || self.invites.len() >= 512
            || self
                .invites
                .values()
                .filter(|invite| invite.device_id == id)
                .count()
                >= 8
        {
            return None;
        }
        let code = random_hex::<16>();
        let invite_id = Uuid::new_v4().to_string();
        self.invites.insert(
            hash(&code),
            Invite {
                id: invite_id.clone(),
                device_id: id.into(),
                role,
                expires: Instant::now() + INVITE_LIFETIME,
                claim: None,
            },
        );
        Some((invite_id, code, INVITE_LIFETIME.as_secs()))
    }

    pub fn claim_invite(&mut self, account: &Owner, code: &str) -> Option<(String, String)> {
        self.prune();
        if self.devices(account).count() >= MAX_DEVICES {
            return None;
        }
        let key = hash(&code.to_ascii_uppercase());
        let invite = self.invites.get(&key)?;
        if self.access(account, &invite.device_id).is_some() {
            return None;
        }
        let invite = self.invites.get_mut(&key)?;
        let (claimed, proof) = invite
            .claim
            .get_or_insert_with(|| (account.clone(), random_hex::<16>()));
        (claimed == account).then(|| (invite.id.clone(), proof.clone()))
    }

    pub fn confirm_invite(
        &mut self,
        owner: &Owner,
        invite_id: &str,
        proof: &str,
        approved_device: Option<&str>,
    ) -> Result<Option<Grant>> {
        self.prune();
        let Some((key, invite)) = self
            .invites
            .iter()
            .find(|(_, invite)| invite.id == invite_id)
        else {
            return Ok(None);
        };
        if approved_device.is_some_and(|device| device != invite.device_id) {
            return Ok(None);
        }
        let Some((account, expected)) = &invite.claim else {
            return Ok(None);
        };
        let Some(grants) = self.grants(owner, &invite.device_id) else {
            return Ok(None);
        };
        if grants.len() >= MAX_GRANTS
            || self.devices(account).count() >= MAX_DEVICES
            || self.access(account, &invite.device_id).is_some()
            || !same(expected, &proof.to_ascii_uppercase())
        {
            return Ok(None);
        }
        let mut next = self.state.clone();
        let device = next
            .devices
            .iter_mut()
            .find(|device| device.device_id == invite.device_id)
            .unwrap();
        let grant = Grant {
            grant_id: Uuid::new_v4().to_string(),
            account: account.clone(),
            role: invite.role,
        };
        device.grants.push(grant.clone());
        let key = key.clone();
        self.save(next)?;
        self.invites.remove(&key);
        Ok(Some(grant))
    }

    pub fn revoke_grant(&mut self, owner: &Owner, id: &str, grant_id: &str) -> Result<bool> {
        let mut next = self.state.clone();
        let Some(device) = next
            .devices
            .iter_mut()
            .find(|device| device.device_id == id && &device.owner == owner)
        else {
            return Ok(false);
        };
        let Some(grant) = device
            .grants
            .iter()
            .find(|grant| grant.grant_id == grant_id)
        else {
            return Ok(false);
        };
        next.preferences
            .retain(|pref| pref.device_id != id || pref.owner != grant.account);
        device.grants.retain(|grant| grant.grant_id != grant_id);
        self.save(next)?;
        Ok(true)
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
        if !self
            .access(owner, device_id)
            .is_some_and(|access| access.is_owner())
        {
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
        self.invites
            .retain(|_, invite| invite.expires > Instant::now());
    }

    fn remove(&mut self, device_id: &str) -> Result<()> {
        let mut next = self.state.clone();
        next.devices.retain(|d| d.device_id != device_id);
        next.preferences.retain(|p| p.device_id != device_id);
        self.save(next)?;
        self.invites
            .retain(|_, invite| invite.device_id != device_id);
        Ok(())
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

impl Device {
    pub fn access(&self, caller: &Owner) -> Option<DeviceAccess> {
        if &self.owner == caller {
            return Some(DeviceAccess {
                role: Role::Develop,
                grant_id: None,
            });
        }
        self.grants
            .iter()
            .find(|grant| &grant.account == caller)
            .map(|grant| DeviceAccess {
                role: grant.role,
                grant_id: Some(grant.grant_id.clone()),
            })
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
    fn expired_or_claimed_invite_cannot_be_used_by_another_account() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("devices.json");
        let mut store = Store::open(&path)?;
        let identity = |subject: &str| Owner {
            issuer: "https://test.example/".into(),
            subject: subject.into(),
        };
        let owner = identity("owner");
        let recipient = identity("recipient");
        let stranger = identity("stranger");
        let token = random_hex::<32>();
        let (pairing, device) = store.start("DINER", &token).unwrap();
        let confirmation = store.claim(&owner, &pairing, None).unwrap();
        assert!(store.confirm(&device, &pairing, &confirmation, &token)?);
        let legacy_store = fs::read_to_string(&path)?;
        assert!(!legacy_store.contains("\"Grants\""));
        drop(store);
        let mut store = Store::open(&path)?;
        assert!(store.authenticates(&device, &token));

        let (id, code, _) = store.invite(&owner, &device, Role::Read).unwrap();
        let (_, proof) = store.claim_invite(&recipient, &code).unwrap();
        assert!(store.claim_invite(&stranger, &code).is_none());
        assert!(
            store
                .confirm_invite(&owner, &id, &"0".repeat(32), None)?
                .is_none()
        );
        store.invites.get_mut(&hash(&code)).unwrap().expires = Instant::now();
        assert!(store.confirm_invite(&owner, &id, &proof, None)?.is_none());
        assert!(store.claim_invite(&recipient, &code).is_none());
        assert!(store.access(&recipient, &device).is_none());

        let (id, code, _) = store.invite(&owner, &device, Role::Write).unwrap();
        let (_, proof) = store.claim_invite(&recipient, &code).unwrap();
        let issued = store.confirm_invite(&owner, &id, &proof, None)?.unwrap();
        let old_access = store.access(&recipient, &device).unwrap();
        assert!(store.revoke_grant(&owner, &device, &issued.grant_id)?);
        let (id, code, _) = store.invite(&owner, &device, Role::Write).unwrap();
        let (_, proof) = store.claim_invite(&recipient, &code).unwrap();
        store.confirm_invite(&owner, &id, &proof, None)?.unwrap();
        assert_ne!(store.access(&recipient, &device).unwrap(), old_access);

        let (pending, code, _) = store.invite(&owner, &device, Role::Read).unwrap();
        let (_, proof) = store.claim_invite(&stranger, &code).unwrap();
        drop(store);
        let mut store = Store::open(&path)?;
        assert!(
            store
                .confirm_invite(&owner, &pending, &proof, None)?
                .is_none()
        );
        assert!(store.claim_invite(&stranger, &code).is_none());
        assert!(store.authenticates(&device, &token));
        assert_eq!(store.access(&recipient, &device).unwrap().role, Role::Write);
        Ok(())
    }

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
        let confirmation = store
            .claim(&owner, &code.to_ascii_lowercase(), None)
            .unwrap();
        assert!(store.claim(&other, &code, None).is_none());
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
