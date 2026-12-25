use std::collections::BTreeSet;

use anyhow::{Context, Result};
use fleet_core::FleetConfig;

/// Resolve the account identity label for a host and account slot.
fn resolve_account_identity(cfg: &FleetConfig, host: &fleet_core::Host, slot: &str) -> String {
    match host.accounts.get(slot) {
        Some(Some(acct_key)) if !acct_key.is_empty() => {
            if let Some(acct) = cfg.accounts.get(acct_key) {
                acct.identity.clone()
            } else {
                acct_key.clone()
            }
        }
        _ => "-".to_string(),
    }
}

/// Build the canonical account matrix from `fleet.json` with dynamic slot columns
/// derived from the union of all keys in `hosts.<h>.accounts`.
pub fn run_accounts(
    cfg: &FleetConfig,
    host_filter: &str,
) -> Result<(Vec<String>, Vec<Vec<String>>)> {
    let selected = cfg
        .select_hosts(host_filter)
        .with_context(|| format!("select hosts for filter '{host_filter}'"))?;

    let mut slot_set = BTreeSet::new();
    for h in cfg.hosts.values() {
        for k in h.accounts.keys() {
            if !k.is_empty() {
                slot_set.insert(k.clone());
            }
        }
    }
    let slots: Vec<String> = slot_set.into_iter().collect();

    let mut headers = vec!["HOST".to_string(), "ROLE".to_string()];
    for s in &slots {
        headers.push(s.to_ascii_uppercase());
    }

    let rows: Vec<Vec<String>> = selected
        .into_iter()
        .map(|h| {
            let role = if h.role.is_empty() {
                "-".to_string()
            } else {
                h.role.clone()
            };
            let mut row = vec![h.name.clone(), role];
            for slot in &slots {
                row.push(resolve_account_identity(cfg, &h, slot));
            }
            row
        })
        .collect();

    Ok((headers, rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn resolve_account_identity_uses_dynamic_slots() {
        let raw = r#"{
            "accounts": {
                "acct_a": { "service": "acme-cloud", "identity": "user@example.com" },
                "acct_b": { "service": "git-host", "identity": "alice" }
            },
            "hosts": {
                "alpha": {
                    "role": "primary",
                    "workDir": "/home/dev/code",
                    "harnesses": ["acme-agent"],
                    "profiles": [],
                    "accounts": { "acme-agent": "acct_a", "git": "acct_b" }
                }
            }
        }"#;
        let mut cfg: FleetConfig = serde_json::from_str(raw).unwrap();
        cfg.host_order = vec!["alpha".to_string()];
        let mut hosts = BTreeMap::new();
        for (k, mut v) in cfg.hosts {
            v.name = k.clone();
            hosts.insert(k, v);
        }
        cfg.hosts = hosts;

        let (headers, rows) = run_accounts(&cfg, "").unwrap();
        assert_eq!(headers, vec!["HOST", "ROLE", "ACME-AGENT", "GIT"]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0], vec!["alpha", "primary", "user@example.com", "alice"]);
    }
}
