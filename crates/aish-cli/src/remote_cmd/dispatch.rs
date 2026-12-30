use crate::cli::{
    RemoteAdminAction, RemoteAuditAction, RemoteDiagAction, RemoteHostAction, RemotePolicyAction,
    RemoteSessionAction, RemoteSubcommand,
};
use crate::remote_cmd;
use crate::{diag_tasks, diagnose, policy_signing, remote_hosts, remote_identity};

/// All configured host aliases as (target, remote_bin, password) triples,
/// for the no-argument full-fleet drift scan.
fn all_configured_targets() -> Result<Vec<(String, Option<String>, Option<String>)>, String> {
    let entries = remote_hosts::list()?;
    if entries.is_empty() {
        return Err(
            "no remote hosts configured. Tip: add one with 'aish remote host add <alias> user@host'"
                .to_string(),
        );
    }
    Ok(entries
        .into_iter()
        .map(|e| {
            (
                e.target,
                e.remote_bin,
                // Environment wins over the stored credential (matches the
                // env_password doc; see remote_hosts::resolve()).
                remote_hosts::env_password().or(e.password),
            )
        })
        .collect())
}

/// Expand a comma-separated --host list. Each element may be an alias, a
/// literal ssh target, or `group:<tag>` (expands to all matching hosts).
/// Returns (ssh_target, remote_bin_override, password) triples in order.
fn expand_host_list(host: &str) -> Result<Vec<(String, Option<String>, Option<String>)>, String> {
    let mut out = Vec::new();
    for part in host.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(tag) = remote_hosts::group_tag(part) {
            out.extend(remote_hosts::expand_group(tag)?);
        } else {
            out.push(remote_hosts::resolve(part)?);
        }
    }
    if out.is_empty() {
        return Err("no hosts given".to_string());
    }
    Ok(out)
}

/// Run a `aish remote` subcommand. Extracted so the arm can use `?`
/// freely; errors are surfaced by the caller.
pub(crate) fn run_remote_command(action: RemoteSubcommand) -> Result<(), String> {
    match action {
        RemoteSubcommand::Host { action } => match action {
            RemoteHostAction::List => {
                let entries = remote_hosts::list()?;
                if entries.is_empty() {
                    println!("No remote hosts configured.");
                    println!("Tip: add one with 'aish remote host add <alias> user@host'");
                    return Ok(());
                }
                println!(
                    "{:<14} {:<28} {:<20} GROUPS",
                    "NAME", "TARGET", "REMOTE-BIN"
                );
                for e in &entries {
                    println!(
                        "{:<14} {:<28} {:<20} {}",
                        e.name,
                        e.target,
                        e.remote_bin.as_deref().unwrap_or("(probe)"),
                        if e.groups.is_empty() {
                            "—".to_string()
                        } else {
                            e.groups.join(",")
                        }
                    );
                }
                Ok(())
            }
            RemoteHostAction::Add {
                name,
                target,
                remote_bin,
                groups,
                password,
            } => remote_hosts::add(
                &name,
                &target,
                remote_bin.as_deref(),
                &groups,
                password.as_deref(),
            ),
            RemoteHostAction::Remove { name } => {
                if remote_hosts::remove(&name)? {
                    println!("removed alias '{name}'");
                    Ok(())
                } else {
                    Err(format!("no alias named '{name}'"))
                }
            }
        },
        RemoteSubcommand::Session { action } => match action {
            RemoteSessionAction::List { host, json } => {
                let (target, remote_bin, password) = remote_hosts::resolve(&host)?;
                if let Some(bin) = remote_bin {
                    std::env::set_var("AISH_REMOTE_BIN", bin);
                }
                match password {
                    Some(p) => std::env::set_var("AISH_REMOTE_PASSWORD", p),
                    None => std::env::remove_var("AISH_REMOTE_PASSWORD"),
                }
                remote_cmd::cmd_session_list(&target, json)
            }
            RemoteSessionAction::Attach { host, session } => {
                let (target, remote_bin, password) = remote_hosts::resolve(&host)?;
                if let Some(bin) = remote_bin {
                    std::env::set_var("AISH_REMOTE_BIN", bin);
                }
                match password {
                    Some(p) => std::env::set_var("AISH_REMOTE_PASSWORD", p),
                    None => std::env::remove_var("AISH_REMOTE_PASSWORD"),
                }
                let session_id = session.unwrap_or_default();
                remote_cmd::cmd_session_attach(&target, &session_id)
            }
            RemoteSessionAction::Rename { host, session, to } => {
                let (target, remote_bin, password) = remote_hosts::resolve(&host)?;
                if let Some(bin) = remote_bin {
                    std::env::set_var("AISH_REMOTE_BIN", bin);
                }
                match password {
                    Some(p) => std::env::set_var("AISH_REMOTE_PASSWORD", p),
                    None => std::env::remove_var("AISH_REMOTE_PASSWORD"),
                }
                remote_cmd::cmd_session_rename(&target, &session, &to)
            }
            RemoteSessionAction::Kill { host, session } => {
                let (target, remote_bin, password) = remote_hosts::resolve(&host)?;
                if let Some(bin) = remote_bin {
                    std::env::set_var("AISH_REMOTE_BIN", bin);
                }
                match password {
                    Some(p) => std::env::set_var("AISH_REMOTE_PASSWORD", p),
                    None => std::env::remove_var("AISH_REMOTE_PASSWORD"),
                }
                remote_cmd::cmd_session_kill(&target, &session)
            }
            RemoteSessionAction::Replay {
                host,
                session,
                tail,
            } => {
                let (target, remote_bin, password) = remote_hosts::resolve(&host)?;
                if let Some(bin) = remote_bin {
                    std::env::set_var("AISH_REMOTE_BIN", bin);
                }
                match password {
                    Some(p) => std::env::set_var("AISH_REMOTE_PASSWORD", p),
                    None => std::env::remove_var("AISH_REMOTE_PASSWORD"),
                }
                remote_cmd::cmd_session_replay(&target, &session, tail)
            }
        },
        RemoteSubcommand::Policy { action } => match action {
            RemotePolicyAction::Push {
                host,
                policy,
                targets,
                version,
                diff,
                yes,
            } => {
                // Group selector: push to every host carrying the tag.
                if let Some(tag) = remote_hosts::group_tag(&host) {
                    return remote_cmd::cmd_policy_push_group(tag, &policy, &targets, yes);
                }
                let (target, remote_bin, password) = remote_hosts::resolve(&host)?;
                if let Some(bin) = remote_bin {
                    std::env::set_var("AISH_REMOTE_BIN", bin);
                }
                match password {
                    Some(p) => std::env::set_var("AISH_REMOTE_PASSWORD", p),
                    None => std::env::remove_var("AISH_REMOTE_PASSWORD"),
                }
                remote_cmd::cmd_policy_push(&target, &policy, &targets, version, diff, yes)
            }
            RemotePolicyAction::Show { host } => {
                let (target, remote_bin, password) = remote_hosts::resolve(&host)?;
                if let Some(bin) = remote_bin {
                    std::env::set_var("AISH_REMOTE_BIN", bin);
                }
                match password {
                    Some(p) => std::env::set_var("AISH_REMOTE_PASSWORD", p),
                    None => std::env::remove_var("AISH_REMOTE_PASSWORD"),
                }
                remote_cmd::cmd_policy_show(&target)
            }
            RemotePolicyAction::Status { host, json } => {
                let targets = match host {
                    Some(h) => expand_host_list(&h)?,
                    None => all_configured_targets()?,
                };
                remote_cmd::cmd_policy_status(&targets, json)
            }
        },
        RemoteSubcommand::Audit { action } => match action {
            RemoteAuditAction::Pull { host, db } => {
                let (target, remote_bin, password) = remote_hosts::resolve(&host)?;
                if let Some(bin) = remote_bin {
                    std::env::set_var("AISH_REMOTE_BIN", bin);
                }
                match password {
                    Some(p) => std::env::set_var("AISH_REMOTE_PASSWORD", p),
                    None => std::env::remove_var("AISH_REMOTE_PASSWORD"),
                }
                remote_cmd::cmd_audit_pull(&target, db.as_deref())
            }
        },
        RemoteSubcommand::Diag { action } => match action {
            RemoteDiagAction::Run {
                hosts,
                checks,
                json,
            } => {
                // Per-host credentials: each resolved host keeps its own
                // target/remote-bin/password; diagnose threads apply their
                // own env, so no password is shared across hosts.
                let targets: Vec<diagnose::HostTarget> = expand_host_list(&hosts)?
                    .into_iter()
                    .map(|(target, remote_bin, password)| diagnose::HostTarget {
                        target,
                        remote_bin,
                        password,
                    })
                    .collect();
                let check_list: Vec<String> = checks
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect();
                remote_cmd::diag_run(&targets, &check_list, json)
            }
            RemoteDiagAction::List => remote_cmd::diag_list(),
            RemoteDiagAction::Status { task, json } => remote_cmd::diag_status(&task, json),
            RemoteDiagAction::Retry { task, json } => {
                let saved = diag_tasks::load(&task)?;
                let hosts = diag_tasks::retry_hosts(&saved);
                if hosts.is_empty() {
                    println!("task {task}: all hosts succeeded, nothing to retry");
                    return Ok(());
                }
                println!(
                    "retrying {} failed host(s) from task {task}: {}",
                    hosts.len(),
                    hosts.join(", ")
                );
                let targets: Vec<diagnose::HostTarget> = hosts
                    .iter()
                    .map(|h| {
                        remote_hosts::resolve(h).map(|(target, remote_bin, password)| {
                            diagnose::HostTarget {
                                target,
                                remote_bin,
                                password,
                            }
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                remote_cmd::diag_run(&targets, &saved.checks, json)
            }
        },
        RemoteSubcommand::Doctor { host } => {
            let (target, remote_bin, password) = remote_hosts::resolve(&host)?;
            if let Some(bin) = remote_bin {
                std::env::set_var("AISH_REMOTE_BIN", bin);
            }
            match password {
                Some(p) => std::env::set_var("AISH_REMOTE_PASSWORD", p),
                None => std::env::remove_var("AISH_REMOTE_PASSWORD"),
            }
            remote_cmd::cmd_remote_doctor(&target)
        }
        RemoteSubcommand::Admin { action } => match action {
            RemoteAdminAction::Keygen => {
                let pubkey = policy_signing::keygen()?;
                println!("admin keypair generated.");
                println!("public key (distribute to target hosts):");
                println!("  {pubkey}");
                println!("Tip: on each target host run: aish remote admin add-signer {pubkey}");
                Ok(())
            }
            RemoteAdminAction::ShowKey => {
                let pubkey = policy_signing::keygen_public_key()?;
                println!("{pubkey}");
                Ok(())
            }
            RemoteAdminAction::AddSigner { public_key } => {
                policy_signing::add_signer(&public_key)?;
                println!("signer registered");
                Ok(())
            }
            RemoteAdminAction::ListSigners => {
                let signers = policy_signing::list_signers()?;
                if signers.is_empty() {
                    println!("No policy signers configured on this host.");
                    println!("Tip: 'aish remote admin add-signer <public-key-hex>' registers one");
                } else {
                    for s in &signers {
                        println!("  {s}");
                    }
                }
                Ok(())
            }
            RemoteAdminAction::ShowIdentity => {
                let (pubkey, _key) = remote_identity::ensure_identity()?;
                println!("{pubkey}");
                Ok(())
            }
            RemoteAdminAction::TrustOperator { public_key } => {
                remote_identity::trust_operator(&public_key)?;
                println!("operator trusted (identity enforcement is now ACTIVE on this host)");
                Ok(())
            }
            RemoteAdminAction::ListOperators => {
                let ops = remote_identity::list_trusted()?;
                if ops.is_empty() {
                    println!("No trusted operators configured on this host.");
                    println!("Tip: 'aish remote admin trust-operator <public-key-hex>' registers one and enables identity enforcement");
                } else {
                    for k in &ops {
                        println!("  {k}");
                    }
                }
                Ok(())
            }
            RemoteAdminAction::UntrustOperator { public_key } => {
                if remote_identity::untrust_operator(&public_key)? {
                    let remaining = remote_identity::list_trusted()?.len();
                    if remaining == 0 {
                        println!("operator removed; identity enforcement is now OFF (open mode)");
                    } else {
                        println!("operator removed; {remaining} trusted operator(s) remain");
                    }
                } else {
                    println!("operator was not in the trusted list");
                }
                Ok(())
            }
        },
    }
}
