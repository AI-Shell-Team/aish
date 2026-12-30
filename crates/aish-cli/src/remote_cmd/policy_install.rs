/// `--remote-policy-install <envelope-json>`: validate and install a policy
/// envelope. Prints one JSON verdict line: {accepted, version, reason}.
///
/// First-phase trust model: the envelope must carry a version newer than the
/// installed remote version and parse as a valid policy. A signature field
/// that is absent or empty is accepted (unsigned first-phase envelopes); a
/// non-empty one is rejected outright because there is no key material to
/// verify against yet — ed25519 verification lands with the admin keypair
/// distribution. Until then version/target checks still prevent stale or
/// mismatched installs.
pub fn agent_policy_install(envelope: &str) {
    let verdict = install_policy_envelope(envelope);
    println!("{}", serde_json::to_string(&verdict).unwrap_or_default());
}

fn install_policy_envelope(envelope: &str) -> serde_json::Value {
    let env: serde_json::Value = match serde_json::from_str(envelope) {
        Ok(v) => v,
        Err(e) => {
            return serde_json::json!({"accepted": false, "version": 0, "reason": format!("malformed envelope: {e}")})
        }
    };
    let version = env.get("version").and_then(|v| v.as_u64()).unwrap_or(0);
    let targets = env
        .get("targets")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    // Target match: empty targets means "any host"; otherwise the local
    // hostname must match at least one entry (exact or trailing-* glob).
    if !targets.is_empty() {
        let hostname = std::fs::read_to_string("/etc/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let matched = targets.iter().any(|t| {
            t == &hostname
                || t.strip_suffix('*')
                    .map(|prefix| hostname.starts_with(prefix))
                    .unwrap_or(false)
        });
        if !matched {
            return serde_json::json!({"accepted": false, "version": version, "reason": format!("target mismatch: local host '{hostname}' not in {targets:?}")});
        }
    }

    // Version monotonicity: never regress below the installed version.
    let version_file = aish_security::remote_policy_version_path();
    let current = std::fs::read_to_string(&version_file)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if let Err(reason) = check_policy_version(version, current) {
        return serde_json::json!({"accepted": false, "version": version, "reason": reason});
    }

    // The policy body must exist before signature verification (the
    // signed payload includes the body).
    let Some(policy_yaml) = env.get("policy").and_then(|p| p.as_str()) else {
        return serde_json::json!({"accepted": false, "version": version, "reason": "missing policy body"});
    };

    // Signature gate: if any signer is configured, the signature is
    // mandatory and verified; in unsigned mode, empty signatures are
    // accepted and non-empty ones rejected. A signers file that exists
    // but cannot be read or parsed must fail closed (review fix): the
    // host was configured for signed mode, so an unreadable trust file
    // must not silently downgrade it to unsigned mode.
    let signature = env.get("signature").and_then(|v| v.as_str()).unwrap_or("");
    let has_signers = match crate::policy_signing::list_signers() {
        Ok(signers) => !signers.is_empty(),
        Err(reason) => {
            return serde_json::json!({"accepted": false, "version": version,
                "reason": format!("cannot verify policy signature: {reason}")});
        }
    };
    if has_signers {
        if signature.is_empty() {
            return serde_json::json!({"accepted": false, "version": version,
                "reason": "unsigned envelope rejected: this host has policy signers configured"});
        }
        if let Err(reason) =
            crate::policy_signing::verify_envelope(version, &targets, policy_yaml, signature)
        {
            return serde_json::json!({"accepted": false, "version": version, "reason": reason});
        }
    } else if let Err(reason) =
        check_policy_signature(env.get("signature").and_then(|v| v.as_str()))
    {
        return serde_json::json!({"accepted": false, "version": version, "reason": reason});
    }

    // Reject envelope-shaped bodies: a real policy never carries
    // signature/policy keys at top level.
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(policy_yaml) {
        if v.is_object() && (v.get("signature").is_some() || v.get("policy").is_some()) {
            return serde_json::json!({"accepted": false, "version": version,
                "reason": "policy body looks like an envelope, not a policy"});
        }
    }
    if let Err(e) = aish_security::policy_from_yaml_str(policy_yaml) {
        return serde_json::json!({"accepted": false, "version": version, "reason": format!("policy parse failed: {e}")});
    }

    // Install atomically: write staged file, then rename over the target.
    let Some(target_path) = aish_security::writable_security_policy_path() else {
        return serde_json::json!({"accepted": false, "version": version, "reason": "cannot resolve policy path"});
    };
    let staged = target_path.with_extension("yaml.remote.tmp");
    if let Err(e) = std::fs::write(&staged, policy_yaml) {
        return serde_json::json!({"accepted": false, "version": version, "reason": format!("staging failed: {e}")});
    }
    if let Err(e) = std::fs::rename(&staged, &target_path) {
        let _ = std::fs::remove_file(&staged);
        return serde_json::json!({"accepted": false, "version": version, "reason": format!("install failed: {e}")});
    }
    let _ = std::fs::write(&version_file, version.to_string());
    // Metadata sidecar for 'aish remote policy show': issuer + install time.
    let issuer = env
        .get("issuer")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let installed_at = chrono::Utc::now().to_rfc3339();
    let meta = serde_json::json!({
        "version": version,
        "issuer": issuer,
        "installed_at": installed_at,
    });
    let _ = std::fs::write(
        target_path.with_extension("yaml.remote-meta"),
        serde_json::to_string_pretty(&meta).unwrap_or_default(),
    );

    serde_json::json!({
        "accepted": true,
        "version": version,
        "reason": "installed",
        "issuer": issuer,
        "installed_at": installed_at,
    })
}

/// Version monotonicity rule for remote policy installs: a candidate must be
/// strictly newer than the installed version. An absent marker parses as 0,
/// so version 1 is the first installable version. Kept pure for tests.
fn check_policy_version(candidate: u64, installed: u64) -> Result<(), String> {
    if candidate <= installed {
        Err(format!(
            "version {candidate} not newer than installed {installed}"
        ))
    } else {
        Ok(())
    }
}

/// Signature gate for remote policy installs (first phase): an absent or
/// empty signature is accepted so unsigned envelopes still install; a
/// non-empty one is rejected outright because there is no verification key
/// material yet. ed25519 verification lands with admin keypair distribution —
/// at that point this becomes a real verify against the issuer key instead of
/// a reject. Kept pure for tests.
fn check_policy_signature(signature: Option<&str>) -> Result<(), String> {
    match signature {
        None => Ok(()),
        Some(s) if s.trim().is_empty() => Ok(()),
        Some(_) => Err("signature present but verification is not supported yet".to_string()),
    }
}

/// `--remote-policy-show`: report the installed remote policy (version,
/// issuer, install time, rule count) for 'aish remote policy show'.
pub fn agent_policy_show() {
    use aish_security::remote_policy_version_path;
    let version = std::fs::read_to_string(remote_policy_version_path())
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let policy_path = aish_security::writable_security_policy_path();
    let yaml = policy_path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    let meta_path = policy_path
        .as_ref()
        .map(|p| p.with_extension("yaml.remote-meta"));
    let meta = meta_path
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let rules = aish_security::policy_from_yaml_str(&yaml)
        .map(|p| p.rules.len())
        .unwrap_or(0);
    let risk = aish_security::policy_from_yaml_str(&yaml)
        .ok()
        .map(|p| p.default_risk_level.to_string())
        .unwrap_or_default();
    let record = serde_json::json!({
        "version": version,
        "issuer": meta.get("issuer").cloned().unwrap_or(serde_json::json!(null)),
        "installed_at": meta.get("installed_at").cloned().unwrap_or(serde_json::json!(null)),
        "policy": if yaml.is_empty() { serde_json::Value::Null } else { serde_json::Value::String(yaml) },
        "rules": rules,
        "default_risk_level": risk,
    });
    println!("{}", serde_json::to_string(&record).unwrap_or_default());
}

#[cfg(test)]
mod policy_install_tests {
    use super::{check_policy_signature, check_policy_version};

    #[test]
    fn version_check_requires_strictly_newer() {
        assert!(check_policy_version(1, 0).is_ok());
        assert!(check_policy_version(8, 7).is_ok());
        assert_eq!(
            check_policy_version(7, 7).unwrap_err(),
            "version 7 not newer than installed 7"
        );
        assert_eq!(
            check_policy_version(6, 7).unwrap_err(),
            "version 6 not newer than installed 7"
        );
    }

    #[test]
    fn signature_check_accepts_absent_and_empty() {
        assert!(check_policy_signature(None).is_ok());
        assert!(check_policy_signature(Some("")).is_ok());
        assert!(check_policy_signature(Some("   ")).is_ok());
    }

    #[test]
    fn signature_check_rejects_non_empty() {
        assert_eq!(
            check_policy_signature(Some("abc")).unwrap_err(),
            "signature present but verification is not supported yet"
        );
    }
}
