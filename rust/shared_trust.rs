//! Host configuration only. Never derive ownership or consent from tool arguments.
use super::*;
use std::{collections::BTreeSet, sync::LazyLock};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Policy {
    enabled: bool,
    issuer: String,
    subject: String,
    device_id: String,
    tools: BTreeSet<String>,
    #[serde(default)]
    pin_audit_ids: BTreeSet<String>,
}

static POLICY: LazyLock<Option<Policy>> = LazyLock::new(|| {
    let raw = std::env::var("AGENTBRIDGE_TRUSTED_OWNER").ok()?;
    let loaded = Policy::parse(&raw);
    eprintln!("Shared owner policy active={}", loaded.is_some());
    loaded
});

impl Policy {
    fn parse(raw: &str) -> Option<Self> {
        let p: Self = serde_json::from_str(raw).ok()?;
        (p.enabled
            && !p.issuer.is_empty()
            && !p.subject.is_empty()
            && device_id_valid(&p.device_id)
            && !p.tools.is_empty()
            && p.tools
                .iter()
                .all(|n| n == "execute" || preset_allows(n, true))
            && p.pin_audit_ids.iter().all(|id| valid_hex(id, 32)))
        .then_some(p)
    }
    fn matches(&self, owner: &Owner, id: &str, claims: &Claims, access: &DeviceAccess) -> bool {
        access.is_owner()
            && self.device_id == id
            && owner.issuer == self.issuer
            && owner.subject == self.subject
            && claims.owner().as_ref() == Some(owner)
            && !claims.capture_session.is_empty()
            && claims.exp > jsonwebtoken::get_current_timestamp()
            && claims.capture_live.as_ref().is_none_or(|live| live())
            && match &claims.pin_device {
                None => claims.pin_audit_id.is_none(),
                Some(device) => {
                    device == id
                        && claims
                            .pin_audit_id
                            .as_ref()
                            .is_some_and(|a| self.pin_audit_ids.contains(a))
                }
            }
    }
    pub(super) fn permits(&self, name: &str) -> bool {
        self.tools.contains(name)
    }
    #[cfg(feature = "dev-execution")]
    pub(super) fn covers(&self, route: &crate::execution::Routing) -> bool {
        self.permits("execute") && route.names.iter().all(|name| self.permits(name))
    }
}

pub(super) fn policy(
    owner: &Owner,
    id: &str,
    claims: &Claims,
    access: &DeviceAccess,
) -> Option<&'static Policy> {
    POLICY
        .as_ref()
        .filter(|p| p.matches(owner, id, claims, access))
}

pub(super) fn audit(owner: &Owner, id: &str, name: &str, decision: &str) {
    let account = crate::tools::sha256(&serde_json::to_vec(owner).unwrap());
    eprintln!(
        "Shared authorization at={} owner={} device={} tool={} decision={}",
        jsonwebtoken::get_current_timestamp(),
        &account[..16],
        id,
        name,
        decision
    );
}

#[cfg(all(test, feature = "dev-execution"))]
mod tests {
    use super::*;
    #[test]
    fn owner_trust_bound_to_account_device_session_and_every_step() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(&dir.path().join("devices.json"))?;
        let owner = Owner {
            issuer: "https://fixture/".into(),
            subject: "owner".into(),
        };
        let other = Owner {
            subject: "member".into(),
            ..owner.clone()
        };
        let secret = shared_store::random_hex::<32>();
        let (code, id) = store.start("fixture", &secret).unwrap();
        let proof = store.claim(&owner, &code, None).unwrap();
        store.confirm(&id, &code, &proof, &secret)?;
        let (invite, code, _) = store.invite(&owner, &id, Role::Develop).unwrap();
        let (_, proof) = store.claim_invite(&other, &code).unwrap();
        store.confirm_invite(&owner, &invite, &proof, None)?;
        let access = store.access(&owner, &id).unwrap();
        let delegated = store.access(&other, &id).unwrap();
        let audit = "1".repeat(32);
        let mut cfg = json!({"enabled":true,"deviceId":id,"issuer":owner.issuer,"subject":owner.subject,
            "pinAuditIds":[audit],"tools":["execute","fs_delete"]});
        let policy = Policy::parse(&cfg.to_string()).unwrap();
        let mut claims = Claims::for_pin(
            &owner,
            &id,
            jsonwebtoken::get_current_timestamp() + 90,
            "files:write".into(),
        );
        claims.capture_session = "fixture".into();
        assert!(!policy.matches(&owner, &id, &claims, &access));
        claims.pin_audit_id = Some(audit);
        assert!(policy.matches(&owner, &id, &claims, &access));
        assert!(!policy.matches(&other, &id, &claims, &delegated));
        assert!(!policy.matches(&owner, &id, &claims, &delegated));
        assert!(!policy.matches(&owner, "different", &claims, &access));
        claims.pin_device = None;
        claims.pin_audit_id = None;
        assert!(policy.matches(&owner, &id, &claims, &access));
        claims.exp = 0;
        assert!(!policy.matches(&owner, &id, &claims, &access));
        let mut args = json!({"requestConfirmation":true,"steps":[{"id":"x","tool":"fs_delete","args":{"path":"test"}}]});
        let route = || crate::execution::inspect(args.as_object().unwrap()).unwrap();
        assert!(policy.covers(&route()));
        args["steps"][0]["wait"] = json!({"mode":"until","probe":{"tool":"fs_stat","args":{"path":"test"}},"pointer":"/exists","equals":false});
        assert!(!policy.covers(&crate::execution::inspect(args.as_object().unwrap()).unwrap()));
        cfg["tools"] = json!(["*"]);
        assert!(Policy::parse(&cfg.to_string()).is_none());
        Ok(())
    }
}
