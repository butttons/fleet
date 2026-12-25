use anyhow::{Context, Result};
use fleet_core::FleetConfig;

/// Resolve the account identity label for a host and harness slot.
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

/// Print the canonical account matrix from `fleet.json`.
pub fn run_accounts(cfg: &FleetConfig, host_filter: &str) -> Result<Vec<Vec<String>>> {
    let selected = cfg
        .select_hosts(host_filter)
        .with_context(|| format!("select hosts for filter '{host_filter}'"))?;

    let rows: Vec<Vec<String>> = selected
        .into_iter()
        .map(|h| {
            let role = if h.role.is_empty() {
                "-".to_string()
            } else {
                h.role.clone()
            };
            vec![
                h.name.clone(),
                role,
                resolve_account_identity(cfg, &h, "pi"),
                resolve_account_identity(cfg, &h, "agy"),
                resolve_account_identity(cfg, &h, "claude"),
            ]
        })
        .collect();

    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn resolve_account_identity_uses_manifest() {
        let raw = r#"{
            "accounts": {
                "acct_a": { "service": "pi", "identity": "user@example.com" }
            },
            "hosts": {
                "alpha": {
                    "role": "primary",
                    "workDir": "/home/dev/code",
                    "harnesses": ["pi"],
                    "profiles": [],
                    "accounts": { "pi": "acct_a", "agy": null }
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

        let rows = run_accounts(&cfg, "").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0],
            vec!["alpha", "primary", "user@example.com", "-", "-"]
        );
    }
}
