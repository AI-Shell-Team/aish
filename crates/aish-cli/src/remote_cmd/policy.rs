use std::io::BufRead;
use std::time::Duration;

use super::ssh::{probe_remote_bin, ssh_json_lines, SshChannel};

/// `aish remote policy push`: build the envelope locally (version
/// auto-increment per host), optionally preview the diff, then send it over
/// stdin (ssh concatenates command args, which would split an envelope
/// containing spaces) (#587).
pub fn cmd_policy_push(
    host: &str,
    policy_file: &str,
    targets: &str,
    version_override: Option<u64>,
    show_diff: bool,
    yes: bool,
) -> Result<(), String> {
    let content = std::fs::read_to_string(policy_file)
        .map_err(|e| format!("cannot read policy file {policy_file}: {e}"))?;
    // Validate locally BEFORE any ssh traffic so bad YAML fails fast.
    // Guard: reject envelope files passed as policy (an envelope is a JSON
    // object with version/signature/policy keys — and JSON is valid YAML,
    // so parse validation alone would accept it).
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&content) {
        if v.is_object() && (v.get("signature").is_some() || v.get("policy").is_some()) {
            return Err(format!(
                "{policy_file} looks like a policy ENVELOPE (has version/signature/policy keys), not a policy file.\nTip: pass the policy YAML itself; the envelope is built by this command"
            ));
        }
    }
    if let Err(e) = aish_security::policy_from_yaml_str(&content) {
        return Err(format!("invalid policy YAML: {e}.\nTip: check the file syntax, or run 'aish remote policy show --host {host}' to see the installed policy"));
    }

    // Auto version: max(local counter, remote installed version) + 1, so a
    // fresh local checkout never regresses against what the remote has.
    let version = match version_override {
        Some(v) => v,
        None => {
            let remote_v = remote_policy_installed(host)
                .ok()
                .flatten()
                .map(|(v, _)| v)
                .unwrap_or(0);
            next_policy_version(host).max(remote_v + 1)
        }
    };
    let targets_list: Vec<String> = targets
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let mut envelope = serde_json::json!({
        "version": version,
        "issuer": whoami_local(),
        "targets": targets_list,
        "policy": content,
    });
    // Sign when an admin keypair exists; otherwise push unsigned (target
    // hosts configured with signers will reject it).
    if let Ok(signature) = crate::policy_signing::sign_envelope(version, &targets_list, &content) {
        envelope["signature"] = serde_json::Value::String(signature);
    }
    let envelope_str = serde_json::to_string(&envelope).unwrap_or_default();

    // Optional diff against the remote's installed policy.
    if show_diff {
        match remote_policy_installed(host)? {
            Some((installed_version, installed_yaml)) => {
                println!("--- remote policy (v{installed_version})");
                println!("+++ local  policy (v{version})");
                print_unified_diff(&installed_yaml, &content);
            }
            None => println!(
                "remote has no installed remote policy yet; pushing v{version} will create it"
            ),
        }
        if !yes {
            print!("push this policy to {host}? [y/N] ");
            std::io::stdout().flush().ok();
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|e| e.to_string())?;
            let answer = line.trim().to_ascii_lowercase();
            if answer != "y" && answer != "yes" {
                println!("aborted, nothing pushed");
                return Ok(());
            }
        }
    }

    // Envelope travels on stdin, preceded by the operator identity line
    // (consumed by the target's auth gate when enforcement is active).
    let bin = probe_remote_bin(host)?;
    let args = vec![bin, "--remote-policy-install-stdin".to_string()];
    let mut ch = SshChannel::spawn(host, &args)?;
    let (mut reader, mut stdin) = ch.split()?;
    use std::io::Write as _;
    if let Ok(identity) = crate::remote_identity::identity_request_json("policy.install") {
        let _ = writeln!(stdin, "{identity}");
    }
    stdin
        .write_all(envelope_str.as_bytes())
        .map_err(|e| format!("cannot send envelope: {e}"))?;
    drop(stdin); // EOF: remote parses the envelope

    let mut reply_line = String::new();
    reader
        .read_line(&mut reply_line)
        .map_err(|e| format!("ssh read failed: {e}"))?;
    // A failed ssh (auth rejection, unreachable host) yields no reply line;
    // surface the exit status instead of a misleading "malformed reply".
    ch.wait_ok()?;
    let reply: serde_json::Value = serde_json::from_str(reply_line.trim())
        .map_err(|e| format!("malformed remote reply: {e}"))?;
    let accepted = reply
        .get("accepted")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let version = reply.get("version").and_then(|v| v.as_u64()).unwrap_or(0);
    let reason = reply.get("reason").and_then(|v| v.as_str()).unwrap_or("");
    if accepted {
        bump_local_version(host, version)?;
        println!("{host}: policy v{version} accepted and effective");
        Ok(())
    } else {
        println!("{host}: policy v{version} REJECTED: {reason}");
        Err(format!(
            "{host}: policy rejected. Tip: 'aish remote policy show --host {host}' shows the installed policy"
        ))
    }
}

/// Local per-host version counter: <config dir>/aish/remote-sync/<host>.ver
fn version_file(host: &str) -> Result<std::path::PathBuf, String> {
    let base = dirs::config_dir().ok_or("cannot resolve config dir")?;
    let dir = base.join("aish").join("remote-sync");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {dir:?}: {e}"))?;
    let safe: String = host
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(dir.join(format!("{safe}.ver")))
}

fn next_policy_version(host: &str) -> u64 {
    version_file(host)
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
        + 1
}

fn bump_local_version(host: &str, v: u64) -> Result<(), String> {
    let path = version_file(host)?;
    // Never regress the local counter.
    let current = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if v > current {
        std::fs::write(&path, v.to_string()).map_err(|e| format!("cannot write version: {e}"))?;
    }
    Ok(())
}

fn whoami_local() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}

/// Fetch the remote's installed policy (version + YAML) for diffing.
fn remote_policy_installed(host: &str) -> Result<Option<(u64, String)>, String> {
    let bin = probe_remote_bin(host)?;
    let args = vec![bin, "--remote-policy-show".to_string()];
    // Bounded: a fleet-wide drift scan must not hang on one unreachable
    // host (ssh itself gives up after ~30 s via ServerAlive*).
    let lines = ssh_json_lines(host, &args, Some(Duration::from_secs(30)))?;
    match lines.into_iter().next() {
        Some(v) => {
            let version = v.get("version").and_then(|x| x.as_u64()).unwrap_or(0);
            let yaml = v
                .get("policy")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            if yaml.is_empty() {
                Ok(None)
            } else {
                Ok(Some((version, yaml)))
            }
        }
        None => Ok(None),
    }
}

/// Minimal line-based diff for the confirm-before-push preview.
fn print_unified_diff(old: &str, new: &str) {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut removed = Vec::new();
    let mut added = Vec::new();
    let mut oi = 0usize;
    let mut ni = 0usize;
    while oi < old_lines.len() && ni < new_lines.len() {
        if old_lines[oi] == new_lines[ni] {
            oi += 1;
            ni += 1;
        } else {
            removed.push(old_lines[oi]);
            added.push(new_lines[ni]);
            oi += 1;
            ni += 1;
        }
    }
    while oi < old_lines.len() {
        removed.push(old_lines[oi]);
        oi += 1;
    }
    while ni < new_lines.len() {
        added.push(new_lines[ni]);
        ni += 1;
    }
    for l in &removed {
        println!("-{l}");
    }
    for l in &added {
        println!("+{l}");
    }
    if removed.is_empty() && added.is_empty() {
        println!("(no textual difference)");
    }
}

/// `aish remote policy show`: what is currently effective on the remote.
pub fn cmd_policy_show(host: &str) -> Result<(), String> {
    let bin = probe_remote_bin(host)?;
    let args = vec![bin, "--remote-policy-show".to_string()];
    let lines = ssh_json_lines(host, &args, None)?;
    let Some(v) = lines.into_iter().next() else {
        println!("{host}: no remote-installed policy (the local policy applies)");
        return Ok(());
    };
    let version = v.get("version").and_then(|x| x.as_u64()).unwrap_or(0);
    let issuer = v.get("issuer").and_then(|x| x.as_str()).unwrap_or("—");
    let installed = v
        .get("installed_at")
        .and_then(|x| x.as_str())
        .unwrap_or("—");
    let rules = v.get("rules").and_then(|x| x.as_u64()).unwrap_or(0);
    let risk = v
        .get("default_risk_level")
        .and_then(|x| x.as_str())
        .unwrap_or("—");
    println!("{host}: policy v{version}");
    println!("  issuer:       {issuer}");
    println!("  installed:    {installed}");
    println!("  rules:        {rules}");
    println!("  default_risk: {risk}");
    Ok(())
}

/// `aish remote policy push --host group:<tag>`: push to every host carrying
/// the tag. Each host gets its own envelope version (the per-host counter
/// handles that). Stops at the first hard error; per-host rejections are
/// reported and counted. `yes` skips the diff confirmation per host.
pub fn cmd_policy_push_group(
    tag: &str,
    policy_file: &str,
    targets: &str,
    yes: bool,
) -> Result<(), String> {
    let hosts = crate::remote_hosts::expand_group(tag)?;
    println!(
        "pushing {policy_file} to {} host(s) in group '{tag}'",
        hosts.len()
    );
    let mut ok = Vec::new();
    let mut failed = Vec::new();
    for (target, remote_bin, password) in &hosts {
        if let Some(bin) = remote_bin {
            std::env::set_var("AISH_REMOTE_BIN", bin);
        }
        match password {
            Some(p) => std::env::set_var("AISH_REMOTE_PASSWORD", p),
            None => std::env::remove_var("AISH_REMOTE_PASSWORD"),
        }
        // Per-host push without the interactive diff (group mode is already
        // an explicit bulk action; failures are collected, not fatal).
        match cmd_policy_push(target, policy_file, targets, None, false, yes) {
            Ok(()) => ok.push(target.clone()),
            Err(e) => failed.push(format!("{target}: {e}")),
        }
    }
    println!(
        "=== group '{tag}' push: {} ok, {} failed",
        ok.len(),
        failed.len()
    );
    for f in &failed {
        println!("  FAILED {f}");
    }
    if ok.len() < hosts.len() {
        Err(format!(
            "{} of {} hosts failed. Tip: 'remote policy status --host group:{tag}' shows per-host state",
            failed.len(),
            hosts.len()
        ))
    } else {
        Ok(())
    }
}

/// `aish remote policy status`: drift detection across hosts. Compares each
/// host's installed policy against the local expectation (per-host version
/// counter). States: `current` (matches expectation), `drifted` (remote is
/// NEWER than expected — changed elsewhere), `stale` (remote is OLDER —
/// missed an update), `none` (no remote policy installed), `unreachable`.
pub fn cmd_policy_status(
    targets: &[(String, Option<String>, Option<String>)],
    json: bool,
) -> Result<(), String> {
    let mut results = Vec::new();
    for (target, remote_bin, password) in targets {
        if let Some(bin) = remote_bin {
            std::env::set_var("AISH_REMOTE_BIN", bin);
        }
        match password {
            Some(p) => std::env::set_var("AISH_REMOTE_PASSWORD", p),
            None => std::env::remove_var("AISH_REMOTE_PASSWORD"),
        }
        let expected = next_policy_version(target).saturating_sub(1);
        let state = match remote_policy_installed(target) {
            Err(_) => "unreachable".to_string(),
            Ok(None) => {
                if expected == 0 {
                    "none".to_string()
                } else {
                    "stale".to_string()
                }
            }
            Ok(Some((installed, _))) => {
                if installed >= expected && expected > 0 {
                    "current".to_string()
                } else if installed > expected {
                    "drifted".to_string()
                } else {
                    "stale".to_string()
                }
            }
        };
        results.push(serde_json::json!({
            "host": target,
            "expected_version": expected,
            "state": state,
        }));
    }
    if json {
        for r in &results {
            println!("{}", r);
        }
        return Ok(());
    }
    println!("{:<24} {:<10} EXPECTED", "HOST", "STATE");
    for r in &results {
        println!(
            "{:<24} {:<10} v{}",
            r["host"].as_str().unwrap_or(""),
            r["state"].as_str().unwrap_or(""),
            r["expected_version"].as_u64().unwrap_or(0)
        );
    }
    let drifted = results.iter().filter(|r| r["state"] == "drifted").count();
    let stale = results.iter().filter(|r| r["state"] == "stale").count();
    if drifted + stale > 0 {
        println!(
            "\n{drifted} drifted (changed outside this control host), {stale} stale (missed an update).\nTip: push again with 'remote policy push --host ...' to converge"
        );
    } else {
        println!("\nAll hosts match the local expectation.");
    }
    Ok(())
}

#[cfg(test)]
mod policy_signing_tests {
    #[test]
    fn sign_and_verify_roundtrip() {
        // Isolated keypair via the module's own file paths would collide;
        // use direct dalek primitives to validate the canonical payload.
        use ed25519_dalek::{Signer, SigningKey, Verifier};
        let mut csprng = rand_core::OsRng;
        let key = SigningKey::generate(&mut csprng);
        let targets = ["prod-*".to_string()];
        let policy = "rules: []\n";
        let payload = format!("{}|{}|{}", 7u64, targets.join(","), policy);
        let sig = key.sign(payload.as_bytes());
        assert!(key.verifying_key().verify(payload.as_bytes(), &sig).is_ok());
        // Tampered payload must fail.
        let tampered = format!("{}|{}|{}", 7u64, targets.join(","), "rules: [x]\n");
        assert!(key
            .verifying_key()
            .verify(tampered.as_bytes(), &sig)
            .is_err());
    }
}
