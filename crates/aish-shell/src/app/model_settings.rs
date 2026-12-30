use super::*;

impl AishShell {
    pub(super) fn accounts_add_interactive(&mut self) {
        use crate::wizard::model_fetch::fetch_models_from_api;
        use crate::wizard::verification::{check_connectivity, check_tool_support_for_api};

        let name = match prompt_edit_value(
            &t("shell.accounts.name_label"),
            &t("shell.accounts.name_desc"),
            "",
            false,
        ) {
            Some(n) if !n.trim().is_empty() => n.trim().to_string(),
            _ => {
                println!("{}", t("shell.common.cancelled"));
                return;
            }
        };
        let key = match prompt_edit_value(
            &t("shell.accounts.key_label"),
            &t("shell.accounts.key_desc"),
            "",
            true,
        ) {
            Some(k) if !k.trim().is_empty() => k.trim().to_string(),
            _ => {
                println!("{}", t("shell.common.cancelled"));
                return;
            }
        };
        // api_base defaults to the primary endpoint; the user may override it.
        let base = match prompt_edit_value(
            &t("shell.accounts.base_label"),
            &t("shell.accounts.base_desc"),
            &self.config.api_base,
            false,
        ) {
            Some(s) if !s.trim().is_empty() => s.trim().to_string(),
            _ => self.config.api_base.clone(),
        };

        // "primary" is reserved for the synthetic top-level account (index 0);
        // reject it case-insensitively so a user account can't collide and make
        // use_account / delete-by-name ambiguous.
        let name_taken = name.eq_ignore_ascii_case("primary")
            || self.config.api_accounts.iter().any(|a| a.name == name);
        if name_taken {
            eprintln!(
                "{}",
                t_with_args("shell.accounts.already_exists", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("name".to_string(), name.clone());
                    args
                })
            );
            return;
        }

        // Pick a model to verify against (same strategy as /setup):
        //   - if the endpoint lists models, show them with a "custom" option;
        //   - otherwise (or when the user picks custom), prompt for a name.
        let chosen: Option<String> = match fetch_models_from_api(&base, &key, 10) {
            Ok(models) if !models.is_empty() => {
                let mut opts: Vec<(String, String, String)> = models
                    .iter()
                    .map(|m| (m.clone(), m.clone(), String::new()))
                    .collect();
                opts.push((
                    "__custom__".to_string(),
                    t("shell.accounts.custom_model"),
                    String::new(),
                ));
                match pick_menu(&t("shell.accounts.select_model"), &opts) {
                    Some(m) if m == "__custom__" => None,
                    Some(m) => Some(m),
                    None => {
                        println!("{}", t("shell.common.cancelled"));
                        return;
                    }
                }
            }
            Ok(_) => {
                println!(
                    "{}",
                    t_with_args("shell.accounts.no_models", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("model".to_string(), self.config.model.clone());
                        args
                    })
                );
                None
            }
            Err(e) => {
                println!(
                    "{}",
                    t_with_args("shell.accounts.fetch_failed", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("error".to_string(), e);
                        args
                    })
                );
                None
            }
        };
        // Fetch failed/empty or the user picked "custom" -> enter a model name.
        let model = match chosen {
            Some(m) => m,
            None => match prompt_edit_value(
                &t("shell.accounts.model_label"),
                &t("shell.accounts.model_desc"),
                &self.config.model,
                false,
            ) {
                Some(m) if !m.trim().is_empty() => m.trim().to_string(),
                _ => {
                    println!("{}", t("shell.common.cancelled"));
                    return;
                }
            },
        };

        // Verify connectivity + tool support (same probes as /setup).
        println!("{}", t("shell.accounts.verifying"));
        let conn = check_connectivity(&base, &key, &model, 15);
        if conn.ok {
            println!(
                "\x1b[32m{}\x1b[0m",
                t_with_args("shell.accounts.connected", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert(
                        "latency".to_string(),
                        conn.latency_ms.unwrap_or(0).to_string(),
                    );
                    args.insert("model".to_string(), model.clone());
                    args
                })
            );
            let tools = check_tool_support_for_api(self.config.api, &base, &key, &model, 30);
            let state = t(if tools.supports {
                "shell.accounts.tool_yes"
            } else {
                "shell.accounts.tool_no"
            });
            println!("  {}", state);
        } else {
            let err = conn.error.unwrap_or_default();
            eprintln!(
                "{}",
                t_with_args("shell.accounts.verify_failed", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("error".to_string(), err);
                    args
                })
            );
            let save = pick_menu(
                &t("shell.accounts.verify_failed_title"),
                &[
                    (
                        "save".to_string(),
                        t("shell.accounts.save_anyway"),
                        String::new(),
                    ),
                    (
                        "cancel".to_string(),
                        t("shell.accounts.cancel_add"),
                        String::new(),
                    ),
                ],
            );
            match save.as_deref() {
                Some("save") => {}
                _ => {
                    println!("{}", t("shell.common.cancelled"));
                    return;
                }
            }
        }

        // Persist the endpoint the key was verified against. Storing it
        // unconditionally (instead of None when it matches the current primary)
        // means a later primary-endpoint switch can never redirect this
        // credential to a different host.
        self.config
            .api_accounts
            .push(aish_config::ApiAccountConfig {
                name: name.clone(),
                api_key: key,
                api_base: Some(base),
                model: Some(model.clone()),
                weight: 1,
                disabled: false,
            });
        let _ = self.persist_config_and_rebuild_rotation();
        println!(
            "\x1b[32m{}\x1b[0m",
            t_with_args("shell.accounts.added", &{
                let mut args = std::collections::HashMap::new();
                args.insert("name".to_string(), name);
                args.insert(
                    "count".to_string(),
                    self.config.api_accounts.len().to_string(),
                );
                args
            })
        );
    }

    /// The file this session's config was loaded from — the save target for
    /// `/setting`, `/model` and every other config writer. Falls back to the
    /// default path when the loader did not record one (e.g. a
    /// programmatically built config in tests).
    pub(super) fn config_save_path(&self) -> std::path::PathBuf {
        self.config
            .source_path
            .clone()
            .unwrap_or_else(aish_config::ConfigLoader::default_config_path)
    }

    /// Display name of the account the current primary credential maps to.
    /// The rotation pool always calls it "primary"; when that same key+base
    /// is also a named account, prefer the user-visible name.
    pub(super) fn primary_display_name(&self) -> String {
        self.config
            .api_accounts
            .iter()
            .find(|a| {
                !a.disabled
                    && a.api_key == self.config.api_key
                    && a.api_base.as_deref().unwrap_or(&self.config.api_base)
                        == self.config.api_base
            })
            .map(|a| a.name.clone())
            .unwrap_or_else(|| PRIMARY_ACCOUNT_NAME.to_string())
    }

    /// Snapshot of every switchable endpoint identity (primary first, then
    /// each enabled account), used to resolve a picker selection to the key
    /// its account actually uses.
    pub(super) fn endpoints_snapshot(&self) -> Vec<EndpointSource> {
        let mut endpoints = vec![EndpointSource {
            name: PRIMARY_ACCOUNT_NAME.to_string(),
            base: self.config.api_base.clone(),
            key: self.config.api_key.clone(),
        }];
        for a in &self.config.api_accounts {
            if a.disabled {
                continue;
            }
            let base = a
                .api_base
                .clone()
                .unwrap_or_else(|| self.config.api_base.clone());
            if endpoints
                .iter()
                .any(|e| e.base == base && e.key == a.api_key)
            {
                continue;
            }
            endpoints.push(EndpointSource {
                name: a.name.clone(),
                base,
                key: a.api_key.clone(),
            });
        }
        endpoints
    }

    /// Persist the current config to disk, then rebuild the live rotation
    /// state. Returns the save error so callers can distinguish "switched for
    /// this session only" from "saved as the default" (issue #592). When a
    /// session-only override is active, the saved baseline triple is written
    /// instead of the live (temporary) values, so an unrelated persist (e.g.
    /// editing another setting) can never leak the override into the config
    /// file; the in-memory override stays active for the rest of the session.
    pub(super) fn persist_config_and_rebuild_rotation(&mut self) -> Result<(), String> {
        // While an override is live, `session_override_baseline` holds the
        // (model, base, key) that should be on disk. Swap it in for the
        // write, keeping the live values aside for the restore below.
        let live_values = if self.session_model_override {
            match &self.session_override_baseline {
                Some(baseline) => Some((
                    std::mem::replace(&mut self.config.model, baseline.0.clone()),
                    std::mem::replace(&mut self.config.api_base, baseline.1.clone()),
                    std::mem::replace(&mut self.config.api_key, baseline.2.clone()),
                )),
                // Inconsistent state (override without a baseline): stop
                // treating the values as temporary rather than guessing.
                None => {
                    self.session_model_override = false;
                    None
                }
            }
        } else {
            None
        };
        let config_path = self.config_save_path();
        let result =
            aish_config::ConfigLoader::save(&self.config, &config_path).map_err(|e| e.to_string());
        if let Err(e) = &result {
            eprintln!(
                "{}",
                t_with_args("shell.config_save_warning", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("error".to_string(), e.clone());
                    args
                })
            );
        }
        // Put the override back in memory (still live until exit or an
        // explicit default-saving switch). The stored baseline is NOT
        // consumed: it must survive every persist, or the *second*
        // unrelated save would find no baseline and write the temporary
        // values as defaults.
        if let Some((model, base, key)) = live_values {
            self.config.model = model;
            self.config.api_base = base;
            self.config.api_key = key;
            self.session_model_override = true;
        }
        self.rebuild_rotation();
        result
    }

    /// Rebuild the LLM session rotation state from the current config.
    pub(super) fn rebuild_rotation(&mut self) {
        let prev = self.ai_handler.current_rotation_account();
        let accounts = rotation_accounts_from_config(&self.config);
        let state = if !self.config.fallback_models.is_empty() || accounts.len() > 1 {
            let mut policy = aish_llm::RetryPolicy::default();
            policy.revert_on_cooldown = self.config.fallback_revert_on_cooldown;
            let mut s = aish_llm::RotationState::new(
                self.config.model.clone(),
                accounts,
                self.config.fallback_models.clone(),
                policy,
            );
            if s.is_active() {
                if let Some(name) = &prev {
                    s.use_account(name);
                }
                Some(s)
            } else {
                None
            }
        } else {
            None
        };
        self.ai_handler.apply_rotation_state(state);
    }

    /// `/model` opens a model switcher spanning every configured endpoint:
    /// it fetches each endpoint's model list, shows the URL and account name
    /// next to each model, and lets you search by model name or URL. Enter
    /// switches and saves the choice as the default; `s` switches for this
    /// session only (the config file is never written). Recently-used
    /// entries float to the top. `a` adds a multi-key account (issue #592).
    pub(super) fn model_picker_panel(&mut self) {
        use crate::wizard::model_fetch::fetch_models_from_api;
        use aish_ui::{
            PanelOutcome, PanelRuntime, SearchSelectItem, SearchSelectOutcome, SearchSelectPanel,
        };

        // One candidate per (base, key) pair: the primary endpoint first, then
        // every enabled account. `name` is the rotation account the entry
        // belongs to ("primary" for the top-level credential), so two accounts
        // on the same host stay distinguishable and a selection resolves to
        // the key its owner actually uses.
        let mut endpoints: Vec<EndpointSource> = Vec::new();
        endpoints.push(EndpointSource {
            name: PRIMARY_ACCOUNT_NAME.to_string(),
            base: self.config.api_base.clone(),
            key: self.config.api_key.clone(),
        });
        for a in &self.config.api_accounts {
            if a.disabled {
                continue;
            }
            let base = a
                .api_base
                .clone()
                .unwrap_or_else(|| self.config.api_base.clone());
            // De-duplicate by (base, key): two accounts sharing a credential
            // are one fetch target; the first name wins.
            if endpoints
                .iter()
                .any(|e| e.base == base && e.key == a.api_key)
            {
                continue;
            }
            endpoints.push(EndpointSource {
                name: a.name.clone(),
                base,
                key: a.api_key.clone(),
            });
        }

        // Fetch model lists once on entry, recording per-endpoint failures so
        // one dead endpoint cannot hide behind another working one. Progress
        // is echoed on one in-place line: the panel opens on an inline
        // viewport, so anything printed here stays in the scrollback above it.
        // Each fetched model carries the account that returned it: two
        // accounts sharing a base URL can list different model sets, and a
        // model returned only by the second account must not be attributed
        // to the first.
        let mut fetched: Vec<(String, String, String)> = Vec::new();
        let mut fetch_errors: Vec<(String, String)> = Vec::new();
        let total = endpoints.len();
        for (idx, e) in endpoints.iter().enumerate() {
            print!(
                "\r\x1b[2K{} [{}/{}]",
                t_with_args("shell.model.fetching", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("base".to_string(), e.base.clone());
                    args
                },),
                idx + 1,
                total
            );
            let _ = io::stdout().flush();
            match fetch_models_from_api(&e.base, &e.key, 4) {
                Ok(models) => {
                    for m in models {
                        fetched.push((m, e.base.clone(), e.name.clone()));
                    }
                }
                Err(reason) => fetch_errors.push((e.base.clone(), reason)),
            }
        }
        // Clear the progress line once done so it doesn't linger in scrollback.
        print!("\r\x1b[2K");
        let _ = io::stdout().flush();

        loop {
            let cur_model = self.config.model.clone();
            let cur_base = self.config.api_base.clone();
            let cur_account = self.primary_display_name();
            let current_val = picker_value(&cur_model, &cur_base, &cur_account);

            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            seen.insert(current_val.clone());
            let mut items: Vec<SearchSelectItem> =
                vec![
                    SearchSelectItem::new(current_val.clone(), cur_model.clone())
                        .with_detail(format!("{} · {}", cur_account, cur_base))
                        .with_search_text(format!("{} {} {}", cur_model, cur_account, cur_base))
                        .with_badge(t("shell.model.current_badge")),
                ];
            for r in &self.config.recent_models {
                if let Some((m, b)) = r.split_once('\u{0}') {
                    // Recent entries predate account-aware values: resolve the
                    // account the way a selection would (first endpoint whose
                    // base matches).
                    let acct = self
                        .endpoints_snapshot()
                        .into_iter()
                        .find(|e| e.base == b)
                        .map(|e| e.name)
                        .unwrap_or_else(|| PRIMARY_ACCOUNT_NAME.to_string());
                    let val = picker_value(m, b, &acct);
                    if seen.insert(val.clone()) {
                        items.push(
                            SearchSelectItem::new(val, m.to_string())
                                .with_detail(format!("{} · {}", acct, b))
                                .with_search_text(format!("{} {} {}", m, acct, b))
                                .with_badge(t("shell.model.recent_badge")),
                        );
                    }
                }
            }
            for (m, b, acct) in &fetched {
                let val = picker_value(m, b, acct);
                if seen.insert(val.clone()) {
                    items.push(
                        SearchSelectItem::new(val, m.clone())
                            .with_detail(format!("{} · {}", acct, b))
                            .with_search_text(format!("{} {} {}", m, acct, b)),
                    );
                }
            }
            // Also surface each account's configured model, in case its endpoint
            // didn't respond to the /models fetch — the user explicitly set it,
            // so it must always be reachable in the list. Marked "unverified"
            // when this round's fetch could not confirm it. Verification is
            // per (model, account, base): a model confirmed by one account
            // must not badge another account's entry sharing the same name.
            let verified: std::collections::HashSet<(&str, &str, &str)> = fetched
                .iter()
                .map(|(m, b, acct)| (m.as_str(), acct.as_str(), b.as_str()))
                .collect();
            for a in &self.config.api_accounts {
                if a.disabled {
                    continue;
                }
                if let Some(m) = &a.model {
                    let base = a
                        .api_base
                        .clone()
                        .unwrap_or_else(|| self.config.api_base.clone());
                    let val = picker_value(m, &base, &a.name);
                    if seen.insert(val.clone()) {
                        let unverified =
                            !verified.contains(&(m.as_str(), a.name.as_str(), base.as_str()));
                        let mut item = SearchSelectItem::new(val, m.clone())
                            .with_detail(format!("{} · {}", a.name, base))
                            .with_search_text(format!("{} {} {}", m, a.name, base));
                        if unverified {
                            item = item.with_badge(t("shell.model.unverified_badge"));
                        }
                        items.push(item);
                    }
                }
            }

            // Surface per-endpoint failures; never mask a dead endpoint behind
            // a live one (issue #592).
            let subtitle = if fetch_errors.is_empty() {
                t("shell.model.picker_subtitle")
            } else {
                let details: Vec<String> = fetch_errors
                    .iter()
                    .map(|(base, reason)| format!("{}: {}", base, reason))
                    .collect();
                t_with_args("shell.model.fetch_partial_subtitle", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("errors".to_string(), details.join("; "));
                    args
                })
            };

            let panel = SearchSelectPanel::new(
                t("shell.model.picker_title"),
                t("shell.model.picker_search"),
                items,
            )
            .with_shimmer(Some(&current_val))
            .with_subtitle(subtitle)
            .with_footer(t("shell.model.picker_footer"))
            .with_action('s', t("shell.model.action_session"))
            .with_action('a', t("shell.model.action_add"))
            .with_action('m', t("shell.model.action_manage"));

            let outcome = {
                let _guard = aish_tools::bash::acquire_interactive_input_guard();
                PanelRuntime::new().run(panel)
            };

            match outcome {
                Ok(PanelOutcome::Submitted(SearchSelectOutcome::Selected(val))) => {
                    if let Some((model, base, account)) = parse_picker_value(&val) {
                        if model != self.config.model
                            || base != self.config.api_base
                            || account != self.primary_display_name()
                        {
                            let endpoint = self
                                .endpoints_snapshot()
                                .into_iter()
                                .find(|e| e.base == base && e.name == account);
                            let key = endpoint
                                .map(|e| e.key)
                                .unwrap_or_else(|| self.config.api_key.clone());
                            self.switch_endpoint_model(base, &key, model, account);
                        }
                    }
                    // Enter finishes the picker and hands the keyboard back to
                    // the shell, whether the model actually changed or the user
                    // re-picked the current one. Only `a` (add account) and
                    // `m` (manage) return to the list, so the re-fetched entries
                    // are visible right away.
                    break;
                }
                Ok(PanelOutcome::Submitted(SearchSelectOutcome::Action('s', val))) => {
                    if let Some((model, base, account)) = parse_picker_value(&val) {
                        if model != self.config.model
                            || base != self.config.api_base
                            || account != self.primary_display_name()
                        {
                            let endpoint = self
                                .endpoints_snapshot()
                                .into_iter()
                                .find(|e| e.base == base && e.name == account);
                            let key = endpoint
                                .map(|e| e.key)
                                .unwrap_or_else(|| self.config.api_key.clone());
                            self.switch_endpoint_model_session(base, &key, model);
                        }
                    }
                    // Session-only switches also hand the keyboard back: the
                    // switch is complete and the user usually wants to run a
                    // shell command next.
                    break;
                }
                Ok(PanelOutcome::Submitted(SearchSelectOutcome::Action('a', _))) => {
                    self.accounts_add_interactive();
                    // A new account may have added an endpoint: re-collect + re-fetch.
                    endpoints.clear();
                    endpoints.push(EndpointSource {
                        name: PRIMARY_ACCOUNT_NAME.to_string(),
                        base: self.config.api_base.clone(),
                        key: self.config.api_key.clone(),
                    });
                    for a in &self.config.api_accounts {
                        if a.disabled {
                            continue;
                        }
                        let base = a
                            .api_base
                            .clone()
                            .unwrap_or_else(|| self.config.api_base.clone());
                        if !endpoints
                            .iter()
                            .any(|e| e.base == base && e.key == a.api_key)
                        {
                            endpoints.push(EndpointSource {
                                name: a.name.clone(),
                                base,
                                key: a.api_key.clone(),
                            });
                        }
                    }
                    fetched.clear();
                    fetch_errors.clear();
                    for e in &endpoints {
                        match fetch_models_from_api(&e.base, &e.key, 4) {
                            Ok(models) => {
                                for m in models {
                                    fetched.push((m, e.base.clone(), e.name.clone()));
                                }
                            }
                            Err(reason) => fetch_errors.push((e.base.clone(), reason)),
                        }
                    }
                }
                Ok(PanelOutcome::Submitted(SearchSelectOutcome::Action('m', _))) => {
                    self.manage_accounts_fallback();
                }
                _ => break,
            }
        }
    }

    /// Switch the active endpoint + model and persist it as the default.
    /// Switching to a *different* endpoint demotes the outgoing primary into
    /// `api_accounts` (so it stays listed and switchable instead of being
    /// silently overwritten and lost) and, if the target is itself an existing
    /// account, promotes it out of the pool to avoid a duplicate. Switching
    /// only the model on the same endpoint leaves the accounts untouched. The
    /// choice is recorded in recent history. The result message states the
    /// model, the account in use and whether the default was saved; a failed
    /// config write keeps the session running and says so (issue #592).
    pub(super) fn switch_endpoint_model(
        &mut self,
        base: &str,
        key: &str,
        model: &str,
        account: &str,
    ) {
        let prev_base = self.config.api_base.clone();
        let prev_key = self.config.api_key.clone();
        let prev_model = self.config.model.clone();
        let endpoint_changed = base != prev_base || key != prev_key;

        if endpoint_changed {
            // Preserve the outgoing primary as a named account so a switch to a
            // different endpoint never loses it. Key the existence check on both
            // key AND base so a same-key/different-base switch doesn't treat the
            // outgoing endpoint as already preserved.
            let outgoing_kept = self.config.api_accounts.iter().any(|a| {
                a.api_key == prev_key && a.api_base.as_deref() == Some(prev_base.as_str())
            });
            if !prev_key.is_empty() && !outgoing_kept {
                let label = account_label(&prev_base, &prev_model);
                self.config
                    .api_accounts
                    .push(aish_config::ApiAccountConfig {
                        name: unique_account_name(&self.config.api_accounts, &label),
                        api_key: prev_key,
                        api_base: Some(prev_base.clone()),
                        model: Some(prev_model.clone()),
                        weight: 1,
                        disabled: false,
                    });
            }
            // Promote the target: drop the pool entry matching the target's key
            // AND base so it isn't both primary and a pool entry. Matching on
            // both prevents removing the just-preserved outgoing endpoint when
            // the switch reuses the same key on a different base.
            self.config.api_accounts.retain(|a| {
                a.api_key.is_empty() || !(a.api_key == key && a.api_base.as_deref() == Some(base))
            });
        }

        self.config.api_base = base.to_string();
        self.config.api_key = key.to_string();
        self.config.model = model.to_string();
        // An explicit save-as-default ends any pending session-only override:
        // the new values are exactly what gets written to disk.
        self.session_model_override = false;
        self.session_override_baseline = None;
        self.ai_handler.update_model(model, Some(base), Some(key));
        if let Some(ai) = &self.inline_ai {
            ai.update_endpoint(model, base, key);
            ai.set_supported(inline_completion_supported(&self.config));
        }
        self.refresh_config_dependent_tools();
        let rec = format!("{}\u{0}{}", model, base);
        self.config.recent_models.retain(|r| r != &rec);
        self.config.recent_models.insert(0, rec);
        self.config.recent_models.truncate(20);
        // Report the account the picker selected, not a post-promotion
        // lookup: the promote step above may have removed the named entry
        // this result message should still refer to.
        let save_result = self.persist_config_and_rebuild_rotation();
        match save_result {
            Ok(()) => println!(
                "{}",
                theme::success(&t_with_args("shell.model.switch_saved", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("model".to_string(), model.to_string());
                    args.insert("account".to_string(), account.to_string());
                    args
                },)),
            ),
            Err(_) => println!(
                "{}",
                theme::warning(&t_with_args("shell.model.switch_session_only", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("model".to_string(), model.to_string());
                    args.insert("account".to_string(), account.to_string());
                    args
                },)),
            ),
        }
    }

    /// Switch the active endpoint + model for this session only: the live LLM
    /// session, inline completer and rotation follow immediately, but the
    /// config file is never written. A flag marks the in-memory values as
    /// temporary so every later persist swaps the saved baseline back in for
    /// the write (issue #592).
    pub(super) fn switch_endpoint_model_session(&mut self, base: &str, key: &str, model: &str) {
        // Stash the outgoing values as the baseline that stays on disk; a
        // second session-only switch re-baselines onto the current live
        // values (the previous override was never persisted anyway).
        if !self.session_model_override {
            self.session_override_baseline = Some((
                self.config.model.clone(),
                self.config.api_base.clone(),
                self.config.api_key.clone(),
            ));
        }
        self.config.api_base = base.to_string();
        self.config.api_key = key.to_string();
        self.config.model = model.to_string();
        self.session_model_override = true;
        self.ai_handler.update_model(model, Some(base), Some(key));
        if let Some(ai) = &self.inline_ai {
            ai.update_endpoint(model, base, key);
            ai.set_supported(inline_completion_supported(&self.config));
        }
        self.refresh_config_dependent_tools();
        let rec = format!("{}\u{0}{}", model, base);
        self.config.recent_models.retain(|r| r != &rec);
        self.config.recent_models.insert(0, rec);
        self.config.recent_models.truncate(20);
        self.rebuild_rotation();
        let account = self.primary_display_name();
        println!(
            "{}",
            theme::accent(&t_with_args("shell.model.switch_session_ok", &{
                let mut args = std::collections::HashMap::new();
                args.insert("model".to_string(), model.to_string());
                args.insert("account".to_string(), account.to_string());
                args
            },)),
        );
    }

    /// Manage accounts + fallback chain in a sub-panel: list each, 'd' deletes
    /// the highlighted entry, 'f' adds a fallback model. Esc returns to /model.
    pub(super) fn manage_accounts_fallback(&mut self) {
        use aish_ui::{
            PanelOutcome, PanelRuntime, SearchSelectItem, SearchSelectOutcome, SearchSelectPanel,
        };
        loop {
            let mut items: Vec<SearchSelectItem> = Vec::new();
            for a in &self.config.api_accounts {
                let mut item = SearchSelectItem::new(format!("acct:{}", a.name), a.name.clone())
                    .with_detail(a.api_key.chars().take(6).collect::<String>());
                if a.disabled {
                    item = item.with_badge(t("shell.accounts.disabled"));
                }
                items.push(item);
            }
            for m in &self.config.fallback_models {
                items.push(
                    SearchSelectItem::new(format!("fb:{}", m), m.clone())
                        .with_badge(t("shell.model.fallback_badge")),
                );
            }
            if items.is_empty() {
                println!("{}", t("shell.model.manage_empty"));
                return;
            }
            let panel = SearchSelectPanel::new(
                t("shell.model.manage_title"),
                t("shell.model.manage_search"),
                items,
            )
            .with_subtitle(t("shell.model.manage_subtitle"))
            .with_footer(t("shell.model.manage_footer"))
            .with_action('d', t("shell.model.action_del"))
            .with_action('f', t("shell.model.action_fallback"));
            let outcome = {
                let _guard = aish_tools::bash::acquire_interactive_input_guard();
                PanelRuntime::new().run(panel)
            };
            match outcome {
                Ok(PanelOutcome::Submitted(SearchSelectOutcome::Action('d', val))) => {
                    if let Some(name) = val.strip_prefix("acct:") {
                        // An API key is irreversible to recover once the
                        // account row is dropped, so confirm before deleting.
                        let reason = format!("{}: {}", t("shell.model.action_del"), name);
                        if !Self::confirm_action(&reason, &t("shell.model.action_del")) {
                            continue;
                        }
                        self.config.api_accounts.retain(|a| a.name != name);
                        let _ = self.persist_config_and_rebuild_rotation();
                        println!(
                            "\x1b[32m{}\x1b[0m",
                            t_with_args("shell.accounts.removed", &{
                                let mut args = std::collections::HashMap::new();
                                args.insert("name".to_string(), name.to_string());
                                args
                            })
                        );
                    } else if let Some(m) = val.strip_prefix("fb:") {
                        self.config.fallback_models.retain(|x| x != m);
                        let _ = self.persist_config_and_rebuild_rotation();
                        println!(
                            "\x1b[32m{}\x1b[0m",
                            t_with_args("shell.model.fallback_removed", &{
                                let mut args = std::collections::HashMap::new();
                                args.insert("model".to_string(), m.to_string());
                                args
                            })
                        );
                    }
                }
                Ok(PanelOutcome::Submitted(SearchSelectOutcome::Action('f', _))) => {
                    self.add_fallback_interactive();
                }
                _ => break,
            }
        }
    }

    /// Prompt for a fallback model name and add it to the chain.
    pub(super) fn add_fallback_interactive(&mut self) {
        let model = match prompt_edit_value(
            &t("shell.model.fallback_add_label"),
            &t("shell.model.fallback_add_desc"),
            "",
            false,
        ) {
            Some(m) if !m.trim().is_empty() => m.trim().to_string(),
            _ => {
                println!("{}", t("shell.common.cancelled"));
                return;
            }
        };
        if self.config.fallback_models.iter().any(|m| m == &model) {
            eprintln!(
                "{}",
                t_with_args("shell.model.fallback_exists", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("model".to_string(), model);
                    args
                })
            );
            return;
        }
        self.config.fallback_models.push(model.clone());
        let _ = self.persist_config_and_rebuild_rotation();
        println!(
            "\x1b[32m{}\x1b[0m",
            t_with_args("shell.model.fallback_added", &{
                let mut args = std::collections::HashMap::new();
                args.insert("model".to_string(), model);
                args
            })
        );
    }

    pub(super) fn handle_model_command(&mut self, parts: &[&str]) {
        // `/model <name>` switches directly (preserving the pre-panel
        // shortcut); `/model` with no argument opens the picker panel.
        if parts.len() == 1 {
            self.model_picker_panel();
            return;
        }
        if parts[1] == "--help" || parts[1] == "-h" {
            println!("{}", theme::accent(&t("shell.model_usage")));
            return;
        }
        let new_model = parts[1..].join(" ");
        if new_model == self.config.model {
            let mut args = std::collections::HashMap::new();
            args.insert("model".to_string(), new_model);
            println!("{}", t_with_args("shell.model.switch_same", &args));
            return;
        }
        // Update LLM session
        self.ai_handler.update_model(
            &new_model,
            Some(&self.config.api_base),
            Some(&self.config.api_key),
        );
        // Update inline completion so it follows `/model` switches: the
        // endpoint + credential must follow too, not just the model name.
        if let Some(ai) = &self.inline_ai {
            ai.update_endpoint(&new_model, &self.config.api_base, &self.config.api_key);
            ai.set_supported(inline_completion_supported_for(
                &self.config,
                &new_model,
                &self.config.api_base,
                &self.config.api_key,
            ));
        }
        // Update config. A direct `/model <name>` asks for a new default, so
        // any pending session-only override ends here (issue #592).
        self.config.model = new_model.clone();
        self.session_model_override = false;
        self.session_override_baseline = None;
        self.refresh_config_dependent_tools();
        // Persist to config file; the result message states the scope so a
        // failed write is distinguishable from a saved default.
        let config_path = self.config_save_path();
        let account = self.primary_display_name();
        let save_result =
            aish_config::ConfigLoader::save(&self.config, &config_path).map_err(|e| e.to_string());
        match &save_result {
            Ok(()) => println!(
                "{}",
                theme::success(&t_with_args("shell.model.switch_saved", &{
                    let mut args = std::collections::HashMap::new();
                    args.insert("model".to_string(), new_model);
                    args.insert("account".to_string(), account.to_string());
                    args
                },)),
            ),
            Err(e) => {
                eprintln!(
                    "{}",
                    theme::warning(&{
                        let mut args = std::collections::HashMap::new();
                        args.insert("error".to_string(), e.to_string());
                        t_with_args("shell.config_save_warning", &args)
                    })
                );
                println!(
                    "{}",
                    theme::warning(&t_with_args("shell.model.switch_session_only", &{
                        let mut args = std::collections::HashMap::new();
                        args.insert("model".to_string(), new_model);
                        args.insert("account".to_string(), account.to_string());
                        args
                    },)),
                );
            }
        }
        self.rebuild_rotation();
    }

    /// Handle `/effort [level]` — show or change the model reasoning effort.
    ///
    /// This is the quick-switch counterpart to the `/setting` row: it updates
    /// the live session and persists the new default immediately. `auto` (the
    /// default) sends no provider field at all.
    pub(super) fn handle_effort_command(&mut self, parts: &[&str]) {
        if parts.len() == 1 {
            let mut args = std::collections::HashMap::new();
            args.insert(
                "effort".to_string(),
                self.ai_handler.reasoning_effort().to_string(),
            );
            println!(
                "{}",
                theme::accent(&t_with_args("shell.effort.current", &args))
            );
            println!("{}", t("shell.effort.usage"));
            return;
        }
        if parts[1] == "--help" || parts[1] == "-h" {
            println!("{}", theme::accent(&t("shell.effort.usage")));
            return;
        }

        let mut args: Vec<&str> = parts[1..].to_vec();
        let session_only = args.iter().any(|arg| *arg == "--session" || *arg == "-s");
        args.retain(|arg| *arg != "--session" && *arg != "-s");
        if args.is_empty() {
            println!("{}", t("shell.effort.usage"));
            return;
        }

        let raw = args.join(" ");
        let level = match raw.parse::<aish_config::ReasoningEffort>() {
            Ok(level) => level,
            Err(error) => {
                let mut args = std::collections::HashMap::new();
                args.insert("error".to_string(), error);
                eprintln!(
                    "{}",
                    theme::warning(&t_with_args("shell.effort.invalid", &args))
                );
                println!("{}", t("shell.effort.usage"));
                return;
            }
        };

        self.ai_handler.set_reasoning_effort(level);
        if level == aish_config::ReasoningEffort::Off {
            // A few models (notably Kimi K3 / K2.7-code) always think and
            // degrade "off" to their lowest effort. Say so instead of
            // pretending thinking is actually disabled.
            let model = self.ai_handler.model_name().to_ascii_lowercase();
            if model.contains("kimi-k3")
                || model.contains("kimi-k2.7")
                || model.contains("kimi-k2-7")
            {
                eprintln!("{}", theme::warning(&t("shell.effort.off_always_thinking")));
            }
        }
        if session_only {
            let mut args = std::collections::HashMap::new();
            args.insert("effort".to_string(), level.to_string());
            println!(
                "{}",
                theme::success(&t_with_args("shell.effort.session_only", &args))
            );
            return;
        }

        self.config.reasoning_effort = level;
        let _ = self.persist_config_and_rebuild_rotation();

        let mut args = std::collections::HashMap::new();
        args.insert("effort".to_string(), level.to_string());
        println!(
            "{}",
            theme::success(&t_with_args("shell.effort.switched", &args))
        );
    }

    /// Handle `/setting` — single-screen settings panel.
    ///
    /// Flat layout: category chips on top, type-to-filter list, inline edit
    /// for Bool/Choice (Space toggle, `<`/`>` step, Enter cycle), and Enter
    /// on Text/Int/Float/Secret/StringList pops a one-shot external editor
    /// then returns to the panel at the same row. Esc exits; Ctrl+R resets
    /// the highlighted row to factory default.
    pub(super) fn handle_setting_command(&mut self) {
        use crate::settings_panel::{self, SettingKind};
        use aish_ui::{PanelOutcome, PanelRuntime, SettingsOutcome, SettingsPanel};

        // Count of restart-required edits this session, for an exit summary.
        let mut restart_changes: usize = 0;
        let mut last_key: Option<String> = None;
        let mut last_category: usize = 0;
        let mut pending_error: Option<String> = None;

        loop {
            // Rebuild items every iteration so values refresh after each edit.
            // `last_key` restores the cursor; `last_category` keeps the user on
            // the same chip instead of bouncing back to "All" after each edit.
            let (cats, items) =
                Self::build_settings_items(&self.config, self.security_manager.policy());
            let panel = SettingsPanel::new(t("shell.setting.title").to_string(), cats, items)
                .with_search_placeholder(t("shell.setting.search_placeholder"))
                .with_footer_idle(t("shell.setting.footer_idle"))
                .with_active_category(last_category)
                .with_selected_key(last_key.as_deref())
                .with_error(pending_error.clone());

            let outcome = {
                let _guard = aish_tools::bash::acquire_interactive_input_guard();
                PanelRuntime::new().run(panel)
            };

            let outcome = match outcome {
                Ok(PanelOutcome::Submitted(o)) => o,
                Ok(PanelOutcome::Cancelled) => {
                    // Defensive: panel always submits Cancelled with a chip
                    // attached, but fall back to the snapshot if not.
                    break;
                }
                Err(_) => break,
            };
            // Remember the chip the user ended on — whether they applied an
            // edit, reset, opened a sub-editor, or cancelled out. This keeps
            // them on the same chip on the next panel re-open.
            last_category = outcome.active_category();

            match outcome {
                SettingsOutcome::Applied { key, value, .. } => {
                    let Some(k) = Self::resolve_setting_key(&key) else {
                        continue;
                    };
                    last_key = Some(key);
                    self.apply_or_queue_error(k, &value, &mut restart_changes, &mut pending_error);
                }
                SettingsOutcome::Reset { key, .. } => {
                    let Some(k) = Self::resolve_setting_key(&key) else {
                        continue;
                    };
                    let default_val = settings_panel::default_raw_of(k);
                    self.apply_or_queue_error(
                        k,
                        &default_val,
                        &mut restart_changes,
                        &mut pending_error,
                    );
                    last_key = Some(key);
                }
                SettingsOutcome::RequestExternalEdit { key, .. } => {
                    let Some(k) = Self::resolve_setting_key(&key) else {
                        continue;
                    };
                    last_key = Some(key.clone());

                    // SkillRegistries gets a custom interactive dialog
                    // instead of the plain text editor.
                    if k == crate::settings_panel::SettingKey::SkillRegistries {
                        self.handle_skill_registry_panel(&mut restart_changes);
                        continue;
                    }

                    let def = settings_panel::find(k);
                    let label = setting_label(def);
                    let desc = setting_desc(def);
                    let cur_raw = crate::settings_panel::raw_value(
                        &self.config,
                        self.security_manager.policy(),
                        k,
                    );
                    let secret = matches!(def.kind, SettingKind::Secret);
                    let submitted = prompt_edit_value(&label, &desc, &cur_raw, secret);
                    let skip = secret && submitted.as_deref().is_some_and(|v| v.is_empty());
                    if let Some(v) = submitted {
                        if !skip {
                            self.apply_or_queue_error(
                                k,
                                &v,
                                &mut restart_changes,
                                &mut pending_error,
                            );
                        }
                    }
                }
                SettingsOutcome::RequestChoiceSelect { key, .. } => {
                    let Some(k) = Self::resolve_setting_key(&key) else {
                        continue;
                    };
                    last_key = Some(key);
                    // Pop a one-shot choice list (shows every option with the
                    // current value tagged). Returns to the panel after.
                    if let Some(v) = self.prompt_choice_value(k) {
                        self.apply_or_queue_error(k, &v, &mut restart_changes, &mut pending_error);
                    }
                }
                SettingsOutcome::Cancelled { .. } => break,
            }
        }

        // Exit summary: surface how many changes need a restart.
        if restart_changes > 0 {
            println!(
                "{}",
                theme::warning(&t_with_args("shell.setting.restart_summary", &{
                    let mut a = std::collections::HashMap::new();
                    a.insert("count".to_string(), restart_changes.to_string());
                    a
                }))
            );
        }
    }

    /// Interactive skill registry management dialog, opened from `/setting`.
    ///
    /// Shows a selection list of configured registries with add/remove/
    /// enable/disable/edit actions. Changes are persisted to config.yaml.
    pub(super) fn handle_skill_registry_panel(&mut self, restart_changes: &mut usize) {
        use crate::tui::{show_selection_dialog, DialogOption, DialogResult};
        use std::collections::HashMap;

        // Cache connection test results: registry name → (ok, detail).
        let mut test_cache: HashMap<String, (bool, String)> = HashMap::new();

        loop {
            // Build the main selection list.
            let mut options: Vec<DialogOption> = Vec::new();
            options.push(DialogOption::new(
                "__test_all__",
                t("shell.setting.registry_test_all"),
            ));
            options.push(DialogOption::new(
                "__add__",
                t("shell.setting.registry_add_new"),
            ));

            for r in &self.config.skills.registries {
                let status_icon = match test_cache.get(&r.name) {
                    Some((true, detail)) => format!("[OK] {}", detail),
                    Some((false, detail)) => format!("[FAIL] {}", detail),
                    None => t("shell.setting.registry_not_tested").to_string(),
                };
                let enabled_tag = if r.enabled {
                    ""
                } else {
                    &format!(" ({})", t("shell.setting.registry_manage_status_off"))
                };
                let default_tag = if r.name == "skills_sh" || r.name == "skillhub_cn" {
                    " default"
                } else {
                    ""
                };
                options.push(
                    DialogOption::new(
                        &r.name,
                        format!(
                            "{} [{}]{}{}",
                            r.name, r.registry_type, default_tag, enabled_tag
                        ),
                    )
                    .with_description(format!("{} — {}", status_icon, r.url)),
                );
            }

            let title = t("shell.setting.registry_title");
            let question = t("shell.setting.registry_question");
            let result = show_selection_dialog(&title, &question, &options, false, true);

            match result {
                DialogResult::Selected(ref v) if v == "__test_all__" => {
                    let names: Vec<String> = self
                        .config
                        .skills
                        .registries
                        .iter()
                        .map(|r| r.name.clone())
                        .collect();
                    println!("\n  Testing {} registries...", names.len());
                    for name in &names {
                        let configs: Vec<_> = self
                            .config
                            .skills
                            .registries
                            .iter()
                            .filter(|r| &r.name == name)
                            .map(|r| aish_skills::registry::RegistryConfig {
                                name: r.name.clone(),
                                registry_type: r.registry_type.clone(),
                                enabled: true,
                                url: r.url.clone(),
                            })
                            .collect();
                        let mgr = aish_skills::registry::RegistryManager::from_config(&configs);
                        match mgr.test_connection(name) {
                            Ok((count, ms)) => {
                                println!("  [OK] {} -- {} skills, {}ms", name, count, ms);
                                test_cache.insert(
                                    name.clone(),
                                    (true, format!("{} skills, {}ms", count, ms)),
                                );
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                let short: String = msg.chars().take(60).collect();
                                println!("  [FAIL] {} -- {}", name, short);
                                test_cache.insert(name.clone(), (false, short));
                            }
                        }
                    }
                    println!();
                }
                DialogResult::Selected(ref v) if v == "__add__" => {
                    if self.prompt_add_registry() {
                        *restart_changes += 1;
                    }
                }
                DialogResult::Selected(ref name) => {
                    // Manage dialog loops internally until user cancels.
                    self.prompt_manage_registry(name, restart_changes);
                }
                _ => break, // Esc / Cancel — return to settings panel
            }
        }
    }

    /// Prompt the user to add a new registry source with connection validation.
    /// Returns `true` if a registry was added.
    pub(super) fn prompt_add_registry(&mut self) -> bool {
        use crate::tui::{show_selection_dialog, DialogOption, DialogResult};

        // Step 1: Name
        let name = match prompt_edit_value(
            "New Registry",
            "Enter a name for this registry (e.g. my-skillhub)",
            "",
            false,
        ) {
            Some(n) if !n.is_empty() => n,
            _ => return false,
        };

        // Check for duplicate.
        if self.config.skills.registries.iter().any(|r| r.name == name) {
            eprintln!("Registry '{}' already exists.", name);
            return false;
        }

        // Step 2: Type
        let type_options = vec![
            DialogOption::new("skills_sh", "skills.sh")
                .with_description("GitHub-based skill registry"),
            DialogOption::new("skillhub", "skillhub.cn")
                .with_description("Chinese skill marketplace"),
            DialogOption::new("clawhub", "clawhub.ai")
                .with_description("Claude-compatible registry"),
        ];
        let reg_type = match show_selection_dialog(
            "Registry Type",
            "Select the registry type",
            &type_options,
            false,
            true,
        ) {
            DialogResult::Selected(t) => t,
            _ => return false,
        };

        // Step 3: URL
        let default_url = match reg_type.as_str() {
            "skills_sh" => "https://skills.sh",
            "skillhub" => "https://api.skillhub.cn",
            "clawhub" => "https://api.clawhub.ai",
            _ => "",
        };
        let url = match prompt_edit_value(
            "Registry URL",
            "Enter the base URL for this registry",
            default_url,
            false,
        ) {
            Some(u) if !u.is_empty() => u,
            _ => return false,
        };

        // Step 4: Connection test — mandatory, must pass to save.
        println!("\n  Testing connection to {}...", url);
        let configs = vec![aish_skills::registry::RegistryConfig {
            name: name.clone(),
            registry_type: reg_type.clone(),
            enabled: true,
            url: url.clone(),
        }];
        let mgr = aish_skills::registry::RegistryManager::from_config(&configs);

        match mgr.test_connection(&name) {
            Ok((count, latency)) => {
                println!(
                    "  [OK] Connection OK -- {} skills found, {}ms latency",
                    count, latency
                );
            }
            Err(e) => {
                eprintln!("  [FAIL] Connection failed: {}", e);
                // Ask whether to retry or cancel.
                let retry_opts = vec![
                    DialogOption::new("retry", "Retry with different URL"),
                    DialogOption::new("save_anyway", "Save anyway"),
                    DialogOption::new("cancel", "Cancel"),
                ];
                match show_selection_dialog(
                    "Connection Failed",
                    &format!("Error: {}", e),
                    &retry_opts,
                    false,
                    true,
                ) {
                    DialogResult::Selected(ref v) if v == "save_anyway" => {}
                    DialogResult::Selected(ref v) if v == "retry" => {
                        // Re-enter URL and retest.
                        let new_url = match prompt_edit_value(
                            "Registry URL",
                            "Enter a different URL",
                            &url,
                            false,
                        ) {
                            Some(u) if !u.is_empty() => u,
                            _ => return false,
                        };
                        // Quick retest.
                        let configs2 = vec![aish_skills::registry::RegistryConfig {
                            name: name.clone(),
                            registry_type: reg_type.clone(),
                            enabled: true,
                            url: new_url.clone(),
                        }];
                        let mgr2 = aish_skills::registry::RegistryManager::from_config(&configs2);
                        match mgr2.test_connection(&name) {
                            Ok((c, l)) => println!("  [OK] Connection OK -- {} skills, {}ms", c, l),
                            Err(e2) => {
                                eprintln!("  [FAIL] Still failing: {}", e2);
                                eprintln!("  Saving with current URL.");
                            }
                        };
                        // Use the new URL.
                        self.config
                            .skills
                            .registries
                            .push(aish_config::RegistrySource {
                                name: name.clone(),
                                registry_type: reg_type,
                                enabled: true,
                                url: new_url,
                            });
                        self.save_config_and_print();
                        return true;
                    }
                    _ => return false,
                }
            }
        }

        // All checks passed (or user chose to save anyway) — add and save.
        self.config
            .skills
            .registries
            .push(aish_config::RegistrySource {
                name: name.clone(),
                registry_type: reg_type,
                enabled: true,
                url,
            });
        self.save_config_and_print();
        true
    }

    /// Show the management dialog for an existing registry.
    /// Loops internally so the user can perform multiple actions (test →
    /// enable → edit) before returning to the main list.
    pub(super) fn prompt_manage_registry(&mut self, name: &str, restart_changes: &mut usize) {
        use crate::tui::{show_selection_dialog, DialogOption, DialogResult};

        loop {
            // Re-read registry state each iteration (may have changed).
            let idx = match self
                .config
                .skills
                .registries
                .iter()
                .position(|r| r.name == name)
            {
                Some(i) => i,
                None => return, // Registry was removed.
            };
            let reg = &self.config.skills.registries[idx];
            let is_enabled = reg.enabled;
            let current_url = reg.url.clone();
            let reg_type = reg.registry_type.clone();

            let toggle_label = if is_enabled {
                t("shell.setting.registry_manage_disable").to_string()
            } else {
                t("shell.setting.registry_manage_enable").to_string()
            };
            let toggle_val = if is_enabled { "disable" } else { "enable" };
            let status_str = if is_enabled {
                t("shell.setting.registry_manage_status_on")
            } else {
                t("shell.setting.registry_manage_status_off")
            };

            let options = vec![
                DialogOption::new("test", t("shell.setting.registry_manage_test")),
                DialogOption::new(toggle_val, toggle_label),
                DialogOption::new("edit_url", t("shell.setting.registry_manage_edit_url")),
                DialogOption::new("remove", t("shell.setting.registry_manage_remove"))
                    .with_description(t("shell.setting.registry_manage_remove_desc")),
                DialogOption::new("__back__", t("shell.setting.registry_manage_back")),
            ];

            let result = show_selection_dialog(
                &format!("{} [{}] — {}", name, reg_type, status_str),
                &format!("URL: {}", current_url),
                &options,
                false,
                true,
            );

            let action = match result {
                DialogResult::Selected(a) => a,
                _ => return, // Esc / Cancel
            };

            if action == "__back__" {
                return;
            }

            let mut changed = false;
            match action.as_str() {
                "test" => {
                    let configs = vec![aish_skills::registry::RegistryConfig {
                        name: name.to_string(),
                        registry_type: reg_type.clone(),
                        enabled: true,
                        url: current_url.clone(),
                    }];
                    let mgr = aish_skills::registry::RegistryManager::from_config(&configs);
                    println!("\n  Testing connection to {}...", current_url);
                    match mgr.test_connection(name) {
                        Ok((count, latency)) => {
                            println!(
                                "  [OK] {} is reachable -- {} skills, {}ms\n",
                                name, count, latency
                            );
                        }
                        Err(e) => {
                            eprintln!("  [FAIL] {} connection failed: {}\n", name, e);
                        }
                    }
                }
                "enable" | "disable" => {
                    self.config.skills.registries[idx].enabled = !is_enabled;
                    changed = true;
                }
                "edit_url" => {
                    if let Some(new_url) = prompt_edit_value(
                        "Edit URL",
                        &format!("Current: {}", current_url),
                        &current_url,
                        false,
                    ) {
                        if !new_url.is_empty() && new_url != current_url {
                            println!("\n  Testing new URL...");
                            let configs = vec![aish_skills::registry::RegistryConfig {
                                name: name.to_string(),
                                registry_type: reg_type.clone(),
                                enabled: true,
                                url: new_url.clone(),
                            }];
                            let mgr = aish_skills::registry::RegistryManager::from_config(&configs);
                            match mgr.test_connection(name) {
                                Ok((c, l)) => {
                                    println!("  [OK] OK -- {} skills, {}ms\n", c, l);
                                    self.config.skills.registries[idx].url = new_url;
                                    changed = true;
                                }
                                Err(e) => {
                                    eprintln!("  [FAIL] Test failed: {}\n", e);
                                }
                            }
                        }
                    }
                }
                "remove" => {
                    self.config.skills.registries.retain(|r| r.name != name);
                    changed = true;
                    if changed {
                        self.save_config_and_print();
                        *restart_changes += 1;
                    }
                    return; // Registry gone — exit loop.
                }
                _ => {}
            }
            if changed {
                self.save_config_and_print();
                *restart_changes += 1;
            }
        }
    }

    /// Save config to disk and print a confirmation.
    pub(super) fn save_config_and_print(&self) {
        let path = self.config_save_path();
        match aish_config::ConfigLoader::save(&self.config, &path) {
            Ok(()) => {}
            Err(e) => eprintln!("Failed to save config: {}", e),
        }
    }

    /// Pop a one-shot selection list for a `Choice` setting so the user can
    /// see every option at a glance (instead of cycling blind with `<`/`>`).
    /// The current value is tagged. Returns `None` on Esc.
    pub(super) fn prompt_choice_value(
        &self,
        key: crate::settings_panel::SettingKey,
    ) -> Option<String> {
        use crate::settings_panel::{self, SettingKind};
        use crate::tui::{show_selection_dialog, DialogOption, DialogResult};

        let def = settings_panel::find(key);
        let opts = match def.kind {
            SettingKind::Choice(o) => o,
            _ => return None,
        };
        let cur =
            crate::settings_panel::raw_value(&self.config, self.security_manager.policy(), key);
        let label = setting_label(def);
        let desc = setting_desc(def);
        let options: Vec<DialogOption> = opts
            .iter()
            .map(|o| {
                let mut d = DialogOption::new(*o, *o);
                if o.eq_ignore_ascii_case(&cur) {
                    d = d.with_description(t("shell.setting.current_tag"));
                }
                d
            })
            .collect();
        match show_selection_dialog(&label, &desc, &options, false, true) {
            DialogResult::Selected(v) => Some(v),
            _ => None,
        }
    }

    /// Resolve a settings-panel item key back to its `SettingKey`.
    /// Returns `None` if the catalog was mutated out-of-band (defensive).
    pub(super) fn resolve_setting_key(name: &str) -> Option<crate::settings_panel::SettingKey> {
        use crate::settings_panel::SETTINGS;
        SETTINGS
            .iter()
            .find(|d| d.key.name() == name)
            .map(|d| d.key)
    }

    /// Apply `new_val` to `key` and either clear `pending_error` (on success)
    /// or replace it with the localized validation message (on failure).
    /// Centralizing this here guarantees the error shown always reflects the
    /// most recent edit's outcome — no stale messages can persist across
    /// edits, which was a real bug before this helper existed.
    pub(super) fn apply_or_queue_error(
        &mut self,
        key: crate::settings_panel::SettingKey,
        new_val: &str,
        restart_changes: &mut usize,
        pending_error: &mut Option<String>,
    ) {
        *pending_error = None;
        if let Err(e) = self.apply_setting_value(key, new_val, restart_changes) {
            *pending_error = Some(t_with_args("shell.setting.invalid", &{
                let mut a = std::collections::HashMap::new();
                a.insert("error".to_string(), e);
                a
            }));
        }
    }

    /// Apply `new_val` to `key`: validate, persist, run live side-effects,
    /// emit a confirmation line. On validation failure returns `Err(msg)`
    /// so the caller can surface it in the panel without losing the cursor.
    pub(super) fn apply_setting_value(
        &mut self,
        key: crate::settings_panel::SettingKey,
        new_val: &str,
        restart_changes: &mut usize,
    ) -> Result<(), String> {
        use crate::settings_panel::{self, LiveEffect, SettingKind};

        let mut persist_failed = false;
        if settings_panel::is_security_setting(key) {
            // Security SSOT is security_policy.yaml — never write these to
            // config.yaml. Validate on a policy clone, then commit live.
            let mut trial = self.security_manager.policy().clone();
            settings_panel::apply_security(&mut trial, key, new_val)?;
            self.security_manager.set_policy(trial.clone());
            aish_tools::bash::BashTool::publish_live_policy(&self.policy_slot, trial);
            self.input_guard
                .set_enabled(self.security_manager.policy().input_guard.enabled);
            self.sync_security_policy_file();
        } else {
            // Validate against a clone so a bad value can't partially mutate
            // the live config; only commit on success.
            let mut trial = self.config.clone();
            settings_panel::apply(&mut trial, key, new_val)?;
            self.config = trial;

            // A direct edit of the model identity keys in /setting is an
            // explicit new default: any pending session-only `/model`
            // override ends here, otherwise the swap-and-restore in persist
            // would resurrect the old override over the user's edit.
            if matches!(
                key,
                crate::settings_panel::SettingKey::Model
                    | crate::settings_panel::SettingKey::ApiBase
                    | crate::settings_panel::SettingKey::ApiKey
            ) {
                self.session_model_override = false;
                self.session_override_baseline = None;
            }
            // Persist to disk. `persist_config_and_rebuild_rotation` is used
            // instead of a raw save so a pending session-only override on
            // *other* keys (e.g. editing temperature) swaps the baseline
            // model back in for the write — the temporary values must never
            // leak into the config file (issue #592).
            if self.persist_config_and_rebuild_rotation().is_err() {
                persist_failed = true;
            }

            // Live side-effects so the change is felt without restart.
            match settings_panel::live_effect(key) {
                LiveEffect::ModelSession => {
                    self.ai_handler.update_model(
                        &self.config.model,
                        Some(&self.config.api_base),
                        Some(&self.config.api_key),
                    );
                    if let Some(ai) = &self.inline_ai {
                        ai.update_endpoint(
                            &self.config.model,
                            &self.config.api_base,
                            &self.config.api_key,
                        );
                        ai.set_supported(inline_completion_supported(&self.config));
                    }
                    self.refresh_config_dependent_tools();
                }
                LiveEffect::ToolsRefresh => self.refresh_config_dependent_tools(),
                LiveEffect::MaxTokens => {
                    // The running session keeps its own copy of the budget, so
                    // a new value only reaches the next request after it is
                    // pushed into the session.
                    self.ai_handler.set_max_tokens(self.config.max_tokens);
                    self.refresh_config_dependent_tools();
                }
                LiveEffect::ReasoningEffort => {
                    self.ai_handler
                        .set_reasoning_effort(self.config.reasoning_effort);
                }
                LiveEffect::None => {}
            }
        }

        // Confirmation line below the panel.
        let def = settings_panel::find(key);
        let label = setting_label(def);
        if persist_failed {
            // A save failure is already reported by persist_config_*; never
            // claim the change was saved or print a restart hint that would
            // silently discard it. Restart-required keys are not live in this
            // session, so do not claim they were applied for the session.
            let key_name = if settings_panel::requires_restart(key) {
                "shell.setting.save_failed_needs_restart"
            } else {
                "shell.setting.applied_session_only"
            };
            println!(
                "{}",
                theme::warning(&t_with_args(key_name, &{
                    let mut a = std::collections::HashMap::new();
                    a.insert("label".to_string(), label);
                    a
                }))
            );
            return Ok(());
        }
        if new_val.is_empty() {
            println!(
                "{}",
                theme::success(&t_with_args("shell.setting.applied_clear", &{
                    let mut a = std::collections::HashMap::new();
                    a.insert("label".to_string(), label);
                    a
                }))
            );
        } else {
            let shown = if matches!(def.kind, SettingKind::Secret) {
                mask_secret(new_val)
            } else {
                new_val.to_string()
            };
            println!(
                "{}",
                theme::success(&t_with_args("shell.setting.applied", &{
                    let mut a = std::collections::HashMap::new();
                    a.insert("label".to_string(), label);
                    a.insert("value".to_string(), shown);
                    a
                }))
            );
        }
        if settings_panel::requires_restart(key) {
            let hint = match key {
                crate::settings_panel::SettingKey::SupervisorProactiveMode
                | crate::settings_panel::SettingKey::SupervisorProactiveSlowJudge
                | crate::settings_panel::SettingKey::SupervisorProactiveWatch
                | crate::settings_panel::SettingKey::SupervisorProactivePreset => {
                    "shell.setting.restart_supervisor_daemon_hint"
                }
                _ => "shell.setting.restart_hint",
            };
            println!("{}", theme::faint(&t(hint)));
            *restart_changes += 1;
        }
        Ok(())
    }

    /// Persist the live SecurityManager globals to
    /// `~/.config/aish/security_policy.yaml` (SSOT for `/setting`). Missing
    /// files are seeded from the shipped template. A write failure is logged
    /// but does not revert the live update.
    pub(super) fn sync_security_policy_file(&self) {
        let Some(path) = aish_security::writable_security_policy_path() else {
            return;
        };
        let policy = self.security_manager.policy();
        let timeout_str = policy.sandbox_timeout_seconds.to_string();
        let updates: &[(&str, &str)] = &[
            (
                "enable_sandbox",
                if policy.enable_sandbox {
                    "true"
                } else {
                    "false"
                },
            ),
            ("default_risk_level", policy.default_risk_level.as_str()),
            ("sandbox_off_action", policy.sandbox_off_action.as_str()),
            ("sandbox_timeout_seconds", &timeout_str),
        ];
        if let Err(e) =
            aish_security::save_policy_ui_fields(&path, updates, Some(policy.input_guard.enabled))
        {
            eprintln!(
                "{}",
                theme::warning(&format!("could not write {}: {e}", path.display()))
            );
        }
    }

    /// Build the panel data from the live config. Pure function so it stays
    /// easy to test and avoids borrow conflicts against `self`.
    pub(super) fn build_settings_items(
        config: &ConfigModel,
        policy: &aish_security::SecurityPolicy,
    ) -> (
        Vec<aish_ui::SettingsCategoryInfo>,
        Vec<aish_ui::SettingsItem>,
    ) {
        use crate::settings_panel::{self, SettingCategory, SettingKind, SETTINGS};
        use aish_ui::{SettingsCategoryInfo, SettingsItem, SettingsValueKind};

        let cats: Vec<SettingsCategoryInfo> = SettingCategory::ALL
            .iter()
            .map(|&c| SettingsCategoryInfo {
                label: t(&format!("shell.setting.cat.{}", c.name())).to_string(),
                icon: c.icon().to_string(),
                color: category_color_for(c),
            })
            .collect();

        let cat_index_of = |c: SettingCategory| {
            SettingCategory::ALL
                .iter()
                .position(|&x| x == c)
                .unwrap_or(0)
        };

        let items: Vec<SettingsItem> = SETTINGS
            .iter()
            .map(|def| {
                let cur_raw = settings_panel::raw_value(config, policy, def.key);
                let display = setting_display_current(config, def, &cur_raw);
                let (kind, options) = match def.kind {
                    SettingKind::Bool => (SettingsValueKind::Bool, Vec::new()),
                    SettingKind::Choice(opts) => (
                        SettingsValueKind::Choice,
                        opts.iter().map(|s| s.to_string()).collect(),
                    ),
                    SettingKind::Text => (SettingsValueKind::Text, Vec::new()),
                    SettingKind::Float => (SettingsValueKind::Float, Vec::new()),
                    SettingKind::Int => (SettingsValueKind::Int, Vec::new()),
                    SettingKind::Secret => (SettingsValueKind::Secret, Vec::new()),
                    SettingKind::StringList => (SettingsValueKind::StringList, Vec::new()),
                };
                SettingsItem {
                    key: def.key.name().to_string(),
                    label: setting_label(def),
                    desc: setting_desc(def),
                    current_raw: cur_raw.clone(),
                    display_value: display,
                    default_raw: settings_panel::default_raw_of(def.key).to_string(),
                    category_index: cat_index_of(def.category),
                    kind,
                    options,
                    changed: settings_panel::is_changed(def.key, &cur_raw),
                    restart_required: settings_panel::requires_restart(def.key),
                }
            })
            .collect();

        (cats, items)
    }
}

/// Session-only `/model` overrides must never leak into the config file, and
/// the picker's account display must survive the promote/demote round-trip
/// (issue #592).
#[cfg(test)]
mod model_switch_tests {
    use super::*;

    /// Process-global env vars repointed for the duration of one test.
    /// `AishShell::new` resolves config/data/cache dirs lazily, so the guard
    /// must outlive the shell.
    struct EnvGuard {
        saved: Vec<(&'static str, Option<std::path::PathBuf>)>,
    }

    impl EnvGuard {
        fn apply(vars: &[(&'static str, std::path::PathBuf)]) -> Self {
            let mut saved: Vec<(&'static str, Option<std::path::PathBuf>)> = Vec::new();
            for (key, value) in vars {
                saved.push((*key, std::env::var_os(key).map(std::path::PathBuf::from)));
                std::env::set_var(key, value);
            }
            Self { saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, prev) in &self.saved {
                match prev {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    /// Shell whose config and policy paths stay inside `tmp`. Caller must
    /// hold `env_test_lock` and drop `shell` before `_env`.
    fn open_override_shell() -> (tempfile::TempDir, EnvGuard, AishShell) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let config_dir = tmp.path().join("config");
        let data_dir = tmp.path().join("data");
        let cache_dir = tmp.path().join("cache");
        for dir in [&home, &config_dir, &data_dir, &cache_dir] {
            std::fs::create_dir_all(dir).expect("create temp dir");
        }

        let env = EnvGuard::apply(&[
            ("HOME", home.clone()),
            ("XDG_CONFIG_HOME", config_dir.clone()),
            ("XDG_DATA_HOME", data_dir),
            ("XDG_CACHE_HOME", cache_dir.clone()),
            ("AISH_CONFIG_DIR", config_dir.join("aish")),
            (
                "AISH_BUILTIN_SKILLS_CACHE",
                cache_dir.join("builtin-skills"),
            ),
            (
                "AISH_SYSTEM_POLICY_PATH",
                tmp.path().join("absent-system-policy.yaml"),
            ),
        ]);
        let shell = AishShell::new(
            ConfigModel {
                model: "test-model".into(),
                api_base: "https://api.example.com/v1".into(),
                api_key: "test-key".into(),
                ..Default::default()
            },
            None,
        )
        .expect("shell construction");
        (tmp, env, shell)
    }

    #[test]
    fn session_override_never_leaks_into_unrelated_persist() {
        let _lock = crate::env_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (tmp, _env, mut shell) = open_override_shell();
        let config_path = tmp.path().join("config/aish/config.yaml");

        // Session-only switch to another account's model.
        shell.switch_endpoint_model_session("https://other.example/v1", "key-2", "model-b");
        assert_eq!(shell.config.model, "model-b");
        assert!(shell.session_model_override);

        // An unrelated persist (e.g. /accounts add) must write the baseline.
        shell.config.fallback_models.push("fallback-x".to_string());
        let saved = shell.persist_config_and_rebuild_rotation();
        assert!(saved.is_ok(), "save should succeed on a writable path");
        let on_disk = std::fs::read_to_string(&config_path).expect("read config");
        assert!(
            on_disk.contains("model: test-model"),
            "baseline model must be on disk, got: {}",
            on_disk
                .lines()
                .find(|l| l.starts_with("model:"))
                .unwrap_or("")
        );
        assert!(!on_disk.contains("model: model-b"));
        // The override stays live in memory.
        assert_eq!(shell.config.model, "model-b");
        assert!(shell.session_model_override);

        // A second unrelated persist must still write the baseline: the
        // stored baseline survives every persist, or this save would write
        // the temporary values as defaults (regression guard).
        shell.config.fallback_models.push("fallback-y".to_string());
        let saved = shell.persist_config_and_rebuild_rotation();
        assert!(saved.is_ok(), "second save should succeed too");
        let on_disk = std::fs::read_to_string(&config_path).expect("read config");
        assert!(
            on_disk.contains("model: test-model"),
            "baseline must still be on disk after the second save, got: {}",
            on_disk
                .lines()
                .find(|l| l.starts_with("model:"))
                .unwrap_or("")
        );
        assert!(
            !on_disk.contains("model: model-b"),
            "the second save leaked the session-only model into the file"
        );
        assert_eq!(shell.config.model, "model-b");
        assert!(shell.session_model_override);
    }

    #[test]
    fn direct_model_command_commits_the_override_as_default() {
        let _lock = crate::env_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_tmp, _env, mut shell) = open_override_shell();

        shell.switch_endpoint_model_session("https://other.example/v1", "key-2", "model-b");
        assert!(shell.session_model_override);

        // A direct `/model <name>` is an explicit new default: the override
        // ends and the new model is what gets saved.
        shell.handle_model_command(&["/model", "model-c"]);
        assert!(!shell.session_model_override);
        assert_eq!(shell.config.model, "model-c");
    }

    #[test]
    fn display_name_prefers_the_named_account_sharing_the_credential() {
        let _lock = crate::env_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_tmp, _env, mut shell) = open_override_shell();

        shell
            .config
            .api_accounts
            .push(aish_config::ApiAccountConfig {
                name: "backup".into(),
                api_key: shell.config.api_key.clone(),
                api_base: None, // inherits the primary base
                model: Some("model-b".into()),
                weight: 1,
                disabled: false,
            });
        assert_eq!(shell.primary_display_name(), "backup");

        // A disabled account must not be picked up as the display name.
        shell.config.api_accounts[0].disabled = true;
        assert_eq!(shell.primary_display_name(), "primary");
    }

    #[test]
    fn readonly_command_enters_and_exits_manual_mode() {
        let _lock = crate::env_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_tmp, _env, mut shell) = open_override_shell();
        assert_eq!(
            shell.ai_handler.write_policy(),
            aish_llm::WritePolicy::Allow
        );
        shell.handle_special_command("/readonly");
        assert_eq!(
            shell.ai_handler.write_policy(),
            aish_llm::WritePolicy::ReadOnly
        );
        shell.handle_special_command("/readonly exit");
        assert_eq!(
            shell.ai_handler.write_policy(),
            aish_llm::WritePolicy::Allow
        );
        shell.handle_special_command("/readonly");
        assert_eq!(
            shell.ai_handler.write_policy(),
            aish_llm::WritePolicy::ReadOnly
        );
        shell.handle_special_command("/readonly quit");
        assert_eq!(
            shell.ai_handler.write_policy(),
            aish_llm::WritePolicy::Allow
        );
        shell.handle_special_command("/readonly");
        shell.handle_special_command("/readonly off");
        assert_eq!(
            shell.ai_handler.write_policy(),
            aish_llm::WritePolicy::Allow
        );
        shell.handle_special_command("/readonly");
        shell.handle_special_command("/readonly bogus");
        assert_eq!(
            shell.ai_handler.write_policy(),
            aish_llm::WritePolicy::ReadOnly
        );
        assert!(matches!(
            parse_readonly_command(&["/readonly", "--help"]),
            ReadOnlyCommandAction::Help
        ));
    }

    #[test]
    fn picker_value_round_trip_through_recent_models() {
        // recent_models only stores model\0base; the picker resolves the
        // account from the endpoint snapshot at render time. A legacy entry
        // must keep resolving instead of being dropped.
        let legacy = "model-a\u{0}https://api.x.com/v1";
        assert_eq!(
            parse_picker_value(legacy),
            Some(("model-a", "https://api.x.com/v1", PRIMARY_ACCOUNT_NAME))
        );
    }
}
