//! Local-only provisioning. Commit the encrypted worker profile, owner and host together.
use super::*;
use crate::shared_store::{Owner, Store, random_hex};

pub(crate) const LOCAL_OWNER: &str = "urn:agentbridge:local-owner";

pub(super) fn host_at(root: &Path) -> Result<Option<HostSettings>> {
    let setup = root.join("setup");
    let pin = setup.join("pin-only");
    if pin.try_exists()? {
        ensure!(
            !setup.join("host.json").try_exists()?
                && !root.join("shared-host.json").try_exists()?
                && !root.join("shared-gateway.dat").try_exists()?,
            "Conflicting self-host profiles"
        );
        let host: HostSettings = serde_json::from_slice(&fs::read(pin.join("host.json"))?)?;
        let id = host.pin_device.as_deref().context("Missing PIN device")?;
        ensure!(
            crate::shared::device_id_valid(id) && host.public_origin == host.issuer,
            "Invalid PIN-only host"
        );
        return Ok(Some(host));
    }
    let old: Option<HostSettings> = data::optional_file(&setup.join("host.json"))?
        .map(|contents| serde_json::from_slice(&contents).context("Read saved self-host setup"))
        .transpose()?;
    ensure!(
        old.as_ref().is_none_or(|h| h.pin_device.is_none()),
        "Unexpected PIN mode"
    );
    Ok(old)
}

#[derive(Clone, Copy)]
pub(super) enum Approval {
    Desktop,
    Development,
    #[cfg(feature = "dev-execution")]
    DevelopmentWithBatch,
}

pub(super) fn install(root: &Path, draft: &Draft, approval: Approval) -> Result<HostSettings> {
    for name in [
        "shared-host.json",
        "shared-gateway.dat",
        "SharedGateway/devices.json",
        "setup/devices.json",
        "setup/host.json",
        "setup/pin-only",
    ] {
        ensure!(
            !root.join(name).try_exists()?,
            "Đã có Gateway hoặc pairing. Không ghi đè."
        );
    }
    let setup = root.join("setup");
    let saved: Draft = serde_json::from_slice(
        &fs::read(setup.join("draft.json"))
            .context("Hãy kiểm tra tunnel ngrok tại bước 1 trước.")?,
    )?;
    let public = origin(&draft.public_origin)?;
    let ngrok = validate_ngrok(&draft.ngrok)?;
    let encrypted_token = saved
        .verified_token_for(&Draft {
            public_origin: public.to_string(),
            ngrok: ngrok.clone(),
            ..Draft::default()
        })
        .context("URL hoặc đường dẫn ngrok chưa được xác minh. Hãy kiểm tra lại ở bước 1.")?;
    ensure!(
        !decrypt_authtoken(&encrypted_token)?.is_empty(),
        "Missing tunnel credential"
    );
    let stage = tempfile::tempdir_in(&setup)?;
    let dir = stage.path();
    let secret = Zeroizing::new(random_hex::<32>());
    let owner = Owner {
        issuer: LOCAL_OWNER.into(),
        subject: random_hex::<16>(),
    };
    let mut store = Store::open(&dir.join("devices.json"))?;
    let name = env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into());
    let (code, id) = store.start(&name, &secret).context("Start local pairing")?;
    let confirmation = store
        .claim(&owner, &code, None)
        .context("Claim local pairing")?;
    ensure!(
        store.confirm(&id, &code, &confirmation, &secret)?,
        "Local pairing failed"
    );
    drop(store);
    shared_profile::Profile {
        gateway_url: public.origin().ascii_serialization(),
        device_id: id.clone(),
        device_token: secret.to_string(),
        setup_workspace: None,
    }
    .save_to(&dir.join("shared-gateway.dat"))?;
    fs::write(dir.join(format!("{id}.desktop-only")), b"")?;
    if !matches!(approval, Approval::Desktop) {
        fs::write(dir.join(format!("{id}.owner-dev")), id.as_bytes())?;
    }
    #[cfg(feature = "dev-execution")]
    if matches!(approval, Approval::DevelopmentWithBatch) {
        fs::write(dir.join("execution.dev"), b"")?;
    }
    let host = HostSettings {
        public_origin: public.to_string(),
        issuer: public.to_string(),
        pin_device: Some(id),
        ngrok,
        encrypted_token,
    };
    fs::write(dir.join("host.json"), serde_json::to_vec_pretty(&host)?)?;
    // Windows rejects a directory rename onto an existing directory.
    fs::rename(dir, setup.join("pin-only"))?;
    Ok(host)
}

pub(crate) fn google_redirect(uri: &str) -> bool {
    ["", "-sandbox", "-test"].iter().any(|suffix| {
        ["r", "a"].iter().any(|kind| {
            uri.strip_prefix(&format!(
                "https://oauth-redirect{suffix}.googleusercontent.com/{kind}/user_bound_custom-mcp-"
            ))
            .is_some_and(|id| {
                id.len() == 24
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            })
        })
    })
}

pub(crate) fn callbacks(uri: &str) -> Result<Vec<String>> {
    if google_redirect(uri) {
        let id = &uri[uri.len() - 24..];
        let mut list = Vec::new();
        for suffix in ["", "-sandbox", "-test"] {
            for kind in ["r", "a"] {
                list.push(format!("https://oauth-redirect{suffix}.googleusercontent.com/{kind}/user_bound_custom-mcp-{id}"));
            }
        }
        return Ok(list);
    }
    ensure!(
        provider::chatgpt_callback(uri)?.as_str() == uri,
        "Invalid callback"
    );
    Ok(vec![uri.to_owned()])
}

pub(crate) fn approved_redirect(path: &Path, uri: &str) -> bool {
    (google_redirect(uri) || provider::chatgpt_callback(uri).is_ok_and(|u| u.as_str() == uri))
        && fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
            .is_some_and(|list| list.iter().any(|value| value == uri))
}

pub(crate) fn approve_callback(path: &Path, uri: &str) -> Result<()> {
    let before = data::optional_file(path)?;
    let mut list: Vec<String> = before
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()?
        .unwrap_or_default();
    list.extend(callbacks(uri)?);
    list.sort();
    list.dedup();
    ensure!(list.len() <= 64, "Callback limit reached");
    data::atomic_save(path, &serde_json::to_vec(&list)?, before.as_deref())
}

#[cfg(test)]
pub(crate) fn fixture(root: &Path, development: bool) -> Result<HostSettings> {
    let ngrok = root.join("ngrok.exe");
    fs::write(&ngrok, b"fixture only")?;
    fs::create_dir(root.join("setup"))?;
    let draft = Draft {
        public_origin: "https://agentbridge.test/".into(),
        ngrok,
        verified_tunnel_token: Some(encrypt_authtoken("fake-credential-for-testing")?),
        ..Draft::default()
    };
    fs::write(root.join("setup/draft.json"), serde_json::to_vec(&draft)?)?;
    install(
        root,
        &draft,
        if development {
            #[cfg(feature = "dev-execution")]
            let approval = Approval::DevelopmentWithBatch;
            #[cfg(not(feature = "dev-execution"))]
            let approval = Approval::Development;
            approval
        } else {
            Approval::Desktop
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_install_migrates_verified_draft_and_restarts() -> Result<()> {
        for development in [false, true] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            assert!(host_at(root)?.is_none());
            let host = fixture(root, development)?;
            let bytes = fs::read(root.join("setup/draft.json"))?;
            let draft: Draft = serde_json::from_slice(&bytes)?;
            assert!(!String::from_utf8_lossy(&bytes).contains("fake-credential-for-testing"));
            assert_eq!(
                Some(&host.encrypted_token),
                draft.verified_tunnel_token.as_ref()
            );
            let dir = root.join("setup/pin-only");
            for _ in 0..2 {
                let saved = host_at(root)?.unwrap();
                assert!(saved == host);
                assert_eq!(saved.authtoken()?.as_str(), "fake-credential-for-testing");
                let profile =
                    shared_profile::Profile::load_from(&dir.join("shared-gateway.dat"))?.unwrap();
                let store = Store::open(&dir.join("devices.json"))?;
                let id = saved.pin_device.unwrap();
                assert_eq!(id, profile.device_id);
                assert!(profile.matches(&host.origin()?));
                assert!(store.authenticates(&id, &profile.device_token));
                assert!(!store.authenticates(&id, "invalid"));
                assert_eq!(store.paired_owner(&id).unwrap().issuer, LOCAL_OWNER);
                assert!(dir.join(format!("{id}.desktop-only")).exists());
                assert_eq!(dir.join(format!("{id}.owner-dev")).exists(), development);
                assert_eq!(dir.join("execution.dev").is_file(), development && cfg!(feature = "dev-execution"));
            }
            assert!(install(root, &draft, Approval::Development).is_err());
            assert_eq!(bytes, fs::read(root.join("setup/draft.json"))?);
        }
        Ok(())
    }

    #[test]
    fn rejects_changed_tunnel_and_existing_pairing() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::create_dir(root.join("setup"))?;
        let mut draft = Draft {
            public_origin: "https://agentbridge.test/".into(),
            ngrok: root.join("ngrok.exe"),
            ..Draft::default()
        };
        fs::write(&draft.ngrok, b"fixture")?;
        let path = root.join("setup/draft.json");
        fs::write(&path, serde_json::to_vec(&draft)?)?;
        assert!(install(root, &draft, Approval::Desktop).is_err());
        draft.verified_tunnel_token = Some(encrypt_authtoken("fake-credential-for-testing")?);
        fs::write(&path, serde_json::to_vec(&draft)?)?;
        let mut other = draft.clone();
        other.public_origin = "https://other.test/".into();
        assert!(install(root, &other, Approval::Development).is_err());
        fs::write(root.join("shared-gateway.dat"), b"existing")?;
        assert!(install(root, &draft, Approval::Development).is_err());
        assert!(!root.join("setup/pin-only").exists());
        assert_eq!(fs::read(root.join("shared-gateway.dat"))?, b"existing");
        fs::write(root.join("setup/host.json"),br#"{"publicOrigin":"https://agentbridge.test/","issuer":"https://issuer.test/","ngrok":"ngrok.exe","encryptedToken":"fixture"}"#)?;
        assert!(host_at(root)?.unwrap().pin_device.is_none());
        Ok(())
    }
}
