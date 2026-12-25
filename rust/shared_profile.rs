use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;
use windows::{
    Win32::{
        Foundation::{HLOCAL, LocalFree},
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
        },
    },
    core::PCWSTR,
};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::{
    control_center::rust_data,
    shared_auth::https_origin,
    shared_store::{random_hex, valid_hex},
};

#[derive(Deserialize, Serialize, Zeroize, ZeroizeOnDrop)]
#[serde(rename_all = "PascalCase")]
pub struct Profile {
    pub gateway_url: String,
    pub device_id: String,
    pub device_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[zeroize(skip)]
    pub setup_workspace: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceCatalog {
    pub online: bool,
    pub built_in: Vec<String>,
    pub external: Vec<String>,
}

#[derive(Deserialize)]
pub struct PairedAccount {
    pub issuer: String,
    pub subject: String,
    pub email: Option<String>,
}

#[derive(Deserialize)]
pub struct DeviceStatus {
    pub online: bool,
    pub account: Option<PairedAccount>,
}

fn profile_path() -> PathBuf {
    let root = rust_data();
    if root.join("setup/pin-only").exists() {
        root.join("setup/pin-only/shared-gateway.dat")
    } else {
        root.join("shared-gateway.dat")
    }
}

impl Profile {
    pub fn load() -> Result<Option<Self>> {
        Self::load_from(&profile_path())
    }

    pub(crate) fn load_from(path: &std::path::Path) -> Result<Option<Self>> {
        let encrypted = match fs::read(path) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("Reading the Windows pairing profile"),
        };
        ensure!(
            encrypted.len() <= 8192,
            "Windows pairing profile exceeds the size limit"
        );
        let plain = dpapi(encrypted, false)?;
        let profile: Self =
            serde_json::from_slice(&plain).context("Invalid Windows pairing profile")?;
        profile.validate()?;
        Ok(Some(profile))
    }

    fn validate(&self) -> Result<()> {
        let base = https_origin(&self.gateway_url)?;
        ensure!(
            base.path() == "/"
                && self
                    .device_id
                    .strip_prefix("device-")
                    .is_some_and(|id| valid_hex(id, 32))
                && valid_hex(&self.device_token, 64),
            "Invalid Shared Gateway device credential"
        );
        Ok(())
    }

    fn save(&self) -> Result<()> {
        self.save_to(&profile_path())
    }

    pub(crate) fn save_to(&self, path: &std::path::Path) -> Result<()> {
        self.validate()?;
        let dir = path.parent().context("Missing profile directory")?;
        fs::create_dir_all(dir)?;
        let encrypted = dpapi(serde_json::to_vec(self)?, true)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&encrypted)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path)?;
        Ok(())
    }

    pub fn matches(&self, base: &Url) -> bool {
        Url::parse(&self.gateway_url).is_ok_and(|saved| &saved == base)
    }

    pub async fn online(&self, client: &reqwest::Client, base: &Url) -> Result<bool> {
        Ok(self.status(client, base).await?.online)
    }

    pub async fn status(&self, client: &reqwest::Client, base: &Url) -> Result<DeviceStatus> {
        ensure!(
            self.matches(base),
            "Gateway does not match the paired address"
        );
        Ok(client
            .get(self.endpoint("api/pairing/self")?)
            .bearer_auth(&self.device_token)
            .timeout(Duration::from_secs(5))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    pub async fn catalog(&self, client: &reqwest::Client, base: &Url) -> Result<DeviceCatalog> {
        ensure!(
            self.matches(base),
            "Gateway does not match the paired address"
        );
        Ok(client
            .get(self.endpoint("api/pairing/catalog")?)
            .bearer_auth(&self.device_token)
            .timeout(Duration::from_secs(5))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    fn endpoint(&self, path: &str) -> Result<Url> {
        let mut url = https_origin(&self.gateway_url)?.join(path)?;
        url.query_pairs_mut()
            .append_pair("deviceId", &self.device_id);
        Ok(url)
    }
}

pub(crate) fn dpapi(data: Vec<u8>, encrypt: bool) -> Result<Zeroizing<Vec<u8>>> {
    let mut data = Zeroizing::new(data);
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len().try_into()?,
        pbData: data.as_mut_ptr(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
        .context("Windows could not access this user's pairing profile")?;
        ensure!(!output.pbData.is_null(), "Empty Windows pairing profile");
        let bytes = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let result = Zeroizing::new(bytes.to_vec());
        bytes.zeroize();
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(result)
    }
}

pub struct PendingPair {
    profile: Profile,
    pub code: Zeroizing<String>,
    expires: Instant,
}

pub fn gateway_origin(endpoint: &str) -> Result<Url> {
    let base = https_origin(endpoint.trim())?;
    ensure!(
        base.path() == "/",
        "Enter the Gateway base address without /mcp"
    );
    Ok(base)
}

pub async fn begin(endpoint: &str, setup_workspace: Option<PathBuf>) -> Result<PendingPair> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Started {
        code: String,
        device_id: String,
    }
    ensure!(
        !profile_path().exists(),
        "This Windows user already has a pairing profile"
    );
    let base = gateway_origin(endpoint)?;
    let client = crate::compat::http_client(&base)?;
    let device_token = Zeroizing::new(random_hex::<32>());
    let name = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into());
    let started: Started = client
        .post(base.join("api/pairing/start")?)
        .json(&json!({"deviceName":name,"deviceToken":&*device_token}))
        .timeout(Duration::from_secs(8))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        valid_hex(&started.code, 16),
        "Gateway returned an invalid pairing code"
    );
    let profile = Profile {
        gateway_url: base.origin().ascii_serialization(),
        device_id: started.device_id,
        device_token: device_token.to_string(),
        setup_workspace,
    };
    profile.validate()?;
    Ok(PendingPair {
        profile,
        code: Zeroizing::new(started.code),
        expires: Instant::now() + Duration::from_secs(300),
    })
}

impl PendingPair {
    pub fn expired(&self) -> bool {
        Instant::now() >= self.expires
    }
    pub async fn confirm(&self, confirmation: &str) -> Result<()> {
        ensure!(
            !self.expired(),
            "The pairing code expired. Generate a fresh code."
        );
        ensure!(
            !profile_path().exists(),
            "This Windows user already has a pairing profile"
        );
        ensure!(
            valid_hex(confirmation.trim(), 16),
            "Expected the 16-character confirmation code"
        );
        let profile = &self.profile;
        let base = https_origin(&profile.gateway_url)?;
        let client = crate::compat::http_client(&base)?;
        client
            .post(base.join("api/pairing/confirm")?)
            .json(&json!({"deviceId":profile.device_id,"code":&*self.code,
            "confirmationCode":confirmation.trim(),"deviceToken":profile.device_token}))
            .timeout(Duration::from_secs(8))
            .send()
            .await?
            .error_for_status()?;
        if let Err(error) = profile.save() {
            let _ = client
                .delete(profile.endpoint("api/pairing/self")?)
                .bearer_auth(&profile.device_token)
                .timeout(Duration::from_secs(8))
                .send()
                .await;
            return Err(error);
        }
        Ok(())
    }
}

pub async fn pair(endpoint: &str) -> Result<()> {
    let pending = begin(endpoint, None).await?;
    println!(
        "Ask AgentBridge Shared in ChatGPT to pair this computer with code {}.",
        *pending.code
    );
    print!("Enter the confirmation code returned by ChatGPT: ");
    io::stdout().flush()?;
    let mut confirmation = Zeroizing::new(String::new());
    io::stdin().read_line(&mut confirmation)?;
    pending.confirm(&confirmation).await?;
    println!("Pairing saved. Start the AgentBridge Rust Windows Agent.");
    Ok(())
}
