use super::*;

use aish_config::McpConfig;

use crate::config::ExposeMode;
use crate::types::{SideEffects, TransportKind, TrustLevel};

fn parse(args: &[&str]) -> McpCommand {
    parse_command(args).expect("the command must parse")
}

fn parse_error(args: &[&str]) -> String {
    parse_command(args).expect_err("the command must be rejected")
}

fn add_args(args: &[&str]) -> AddArgs {
    match parse_command(args).expect("the command must parse") {
        McpCommand::Add(args) => args,
        other => panic!("expected `add`, got {other:?}"),
    }
}

fn blank_config() -> McpConfig {
    McpConfig {
        enabled: true,
        request_timeout_ms: 30_000,
        max_output_bytes: 4096,
        servers: Vec::new(),
    }
}

fn stdio_args(name: &str) -> AddArgs {
    AddArgs {
        name: Some(name.to_string()),
        command: vec!["srv".to_string(), "--flag".to_string()],
        ..AddArgs::default()
    }
}

#[test]
fn parses_every_subcommand() {
    assert_eq!(parse(&[]), McpCommand::Status);
    assert_eq!(parse(&["status"]), McpCommand::Status);
    assert_eq!(parse(&["list"]), McpCommand::Status);
    assert_eq!(parse(&["STATUS"]), McpCommand::Status);
    assert_eq!(parse(&["help"]), McpCommand::Help);
    assert_eq!(parse(&["tools"]), McpCommand::Tools { server: None });
    assert_eq!(
        parse(&["tools", "fs"]),
        McpCommand::Tools {
            server: Some("fs".to_string())
        }
    );
    assert_eq!(
        parse(&["tool", "fs", "read_file"]),
        McpCommand::Tool {
            server: "fs".to_string(),
            tool: "read_file".to_string(),
        }
    );
    assert_eq!(
        parse(&["remove", "fs"]),
        McpCommand::Remove {
            name: "fs".to_string()
        }
    );
    assert_eq!(
        parse(&["rm", "fs"]),
        McpCommand::Remove {
            name: "fs".to_string()
        }
    );
    assert_eq!(
        parse(&["enable", "fs"]),
        McpCommand::Enable {
            name: "fs".to_string()
        }
    );
    assert_eq!(
        parse(&["disable", "fs"]),
        McpCommand::Disable {
            name: "fs".to_string()
        }
    );
    assert_eq!(
        parse(&["test", "fs"]),
        McpCommand::Test {
            name: "fs".to_string()
        }
    );
    assert_eq!(parse(&["reload"]), McpCommand::Reload);
    assert_eq!(
        parse(&["reconnect", "fs"]),
        McpCommand::Reconnect {
            name: "fs".to_string()
        }
    );
    assert_eq!(
        parse(&["trust", "fs", "*", "allow"]),
        McpCommand::Trust {
            server: "fs".to_string(),
            tool: "*".to_string(),
            level: TrustLevel::Allow,
        }
    );
    assert_eq!(
        parse(&["trust", "fs", "write_file", "block"]),
        McpCommand::Trust {
            server: "fs".to_string(),
            tool: "write_file".to_string(),
            level: TrustLevel::Block,
        }
    );
    assert_eq!(
        parse(&["nonsense"]),
        McpCommand::Unknown("nonsense".to_string())
    );
}

#[test]
fn rejects_missing_arguments_and_unknown_options() {
    assert!(parse_error(&["tool", "fs"]).contains("requires a server name and a tool name"));
    assert!(parse_error(&["tools", "a", "b"]).contains("at most one server name"));
    assert!(parse_error(&["remove"]).contains("requires a server name"));
    assert!(parse_error(&["rm", "a", "b"]).contains("exactly one server name"));
    assert!(parse_error(&["enable"]).contains("requires a server name"));
    assert!(parse_error(&["disable"]).contains("requires a server name"));
    assert!(parse_error(&["test"]).contains("requires a server name"));
    assert!(parse_error(&["reconnect"]).contains("requires a server name"));
    assert!(parse_error(&["trust", "fs", "*"]).contains("requires a server name"));
    assert!(parse_error(&["trust", "fs", "*", "maybe"]).contains("unknown trust level"));
    assert_eq!(parse_error(&["add", "--foo"]), "unknown option: --foo");
    assert!(parse_error(&["add", "--url"]).contains("requires a value"));
    assert!(parse_error(&["add", "--timeout", "fast"]).contains("milliseconds"));
    assert!(parse_error(&["add", "--max-output", "-1"]).contains("number of bytes"));
    assert!(parse_error(&["add", "--expose", "both"]).contains("invalid --expose value: both"));
    assert!(parse_error(&["add", "--transport", "sse"]).contains("unknown transport"));
    assert!(parse_error(&["add", "--side-effects", "everything"]).contains("unknown side effects"));
    assert!(parse_error(&["add", "--env", "TOKEN"]).contains("expects KEY=VALUE"));
    assert!(parse_error(&["add", "--header", "=1"]).contains("empty key"));
    assert!(parse_error(&["add", "fs", "extra"]).contains("unexpected argument: extra"));
}

#[test]
fn parses_a_stdio_quick_add() {
    let args = add_args(&[
        "add",
        "fs",
        "--transport",
        "stdio",
        "--trust",
        "allow",
        "--side-effects",
        "read",
        "--timeout",
        "1500",
        "--max-output",
        "2048",
        "--env",
        "TOKEN=abc",
        "--header",
        "X-Trace=1",
        "--",
        "npx",
        "-y",
        "@modelcontextprotocol/server-filesystem",
        "/tmp",
    ]);

    assert_eq!(args.name.as_deref(), Some("fs"));
    assert_eq!(args.transport, Some(TransportKind::Stdio));
    assert_eq!(args.trust, Some(TrustLevel::Allow));
    assert_eq!(args.side_effects, Some(SideEffects::Read));
    assert_eq!(args.timeout_ms, Some(1500));
    assert_eq!(args.max_output_bytes, Some(2048));
    assert_eq!(args.env, vec![("TOKEN".to_string(), "abc".to_string())]);
    assert_eq!(args.headers, vec![("X-Trace".to_string(), "1".to_string())]);
    assert_eq!(
        args.command,
        vec![
            "npx".to_string(),
            "-y".to_string(),
            "@modelcontextprotocol/server-filesystem".to_string(),
            "/tmp".to_string()
        ]
    );
    assert_eq!(args.url, None);
    assert_eq!(args.token, None);
}

#[test]
fn expose_flag_parses_and_reaches_the_config() {
    // `--expose` is what closes the quick-add gap over the `expose` field.
    for (value, expected) in [
        ("gateway", ExposeMode::Gateway),
        ("tools", ExposeMode::Tools),
    ] {
        let args = add_args(&["add", "fs", "--expose", value, "--", "srv"]);
        assert_eq!(args.expose, Some(expected));
        let mut config = blank_config();
        let server = add_to_config(&mut config, &args).expect("add");
        assert_eq!(server.expose, expected.as_str());
    }

    let error = parse_error(&["add", "fs", "--expose", "eager"]);
    assert_eq!(
        error,
        "invalid --expose value: eager (expected gateway or tools)"
    );

    // Without the flag the field stays empty, which the resolver reads as
    // the default `gateway` exposure.
    let args = add_args(&["add", "fs", "--", "srv"]);
    assert_eq!(args.expose, None);
    let mut config = blank_config();
    let server = add_to_config(&mut config, &args).expect("add");
    assert_eq!(server.expose, "");
}

#[test]
fn parses_an_http_quick_add_and_carries_the_token() {
    let args = add_args(&[
        "add",
        "github",
        "--url=api.example.com/mcp",
        "--token",
        "s3cret",
        "--transport=http",
    ]);

    assert_eq!(args.name.as_deref(), Some("github"));
    assert_eq!(args.url.as_deref(), Some("https://api.example.com/mcp"));
    assert_eq!(args.transport, Some(TransportKind::Http));
    assert_eq!(args.token.as_deref(), Some("s3cret"));
    assert!(
        args.headers.is_empty(),
        "`--token` must stay a token; `add_to_config` builds the header once: {:?}",
        args.headers
    );
    assert!(args.command.is_empty());
}

#[test]
fn a_token_never_duplicates_an_explicit_authorization_header() {
    // Regression: `parse_add` used to push its own `Authorization` header
    // *and* keep the token, so input mixing `--token` with an explicitly
    // spelled (any casing) authorization header persisted two of them, or
    // let the token shadow the user's real header.
    for argv in [
        vec![
            "add",
            "srv",
            "--url",
            "https://x/mcp",
            "--token",
            "t",
            "--header",
            "authorization=Basic abc",
        ],
        vec![
            "add",
            "srv",
            "--url",
            "https://x/mcp",
            "--header",
            "AUTHORIZATION=Basic abc",
            "--token",
            "t",
        ],
    ] {
        let args = add_args(&argv);
        assert_eq!(args.token.as_deref(), Some("t"));
        assert_eq!(
            args.headers.len(),
            1,
            "the token must not pre-build a header: {:?}",
            args.headers
        );
        assert!(
            args.headers[0].0.eq_ignore_ascii_case("authorization"),
            "the user's own header must be the only one: {:?}",
            args.headers
        );

        let mut config = blank_config();
        let server = add_to_config(&mut config, &args).expect("add");
        assert_eq!(
            server.headers.len(),
            1,
            "exactly one header must be persisted: {:?}",
            server.headers
        );
        let (key, value) = server.headers.iter().next().expect("the explicit header");
        assert!(key.eq_ignore_ascii_case("authorization"), "{key}");
        assert_eq!(value, "Basic abc", "the explicit header wins over --token");
    }
}

#[test]
fn a_bare_add_is_the_wizard() {
    assert_eq!(add_args(&["add"]), AddArgs::default());
    // An empty name is not a name.
    assert_eq!(add_args(&["add", "  "]), AddArgs::default());
}

#[test]
fn an_absolute_url_keeps_its_scheme_and_url_excludes_a_command() {
    let args = add_args(&["add", "--url", "http://127.0.0.1:8931/mcp"]);
    assert_eq!(args.url.as_deref(), Some("http://127.0.0.1:8931/mcp"));
    assert_eq!(args.name, None);

    let error = parse_error(&["add", "fs", "--url", "https://x/mcp", "--", "npx", "server"]);
    assert!(error.contains("mutually exclusive"), "{error}");
}

#[test]
fn add_writes_a_stdio_server_and_refuses_a_duplicate() {
    let mut config = blank_config();
    let server = add_to_config(&mut config, &stdio_args("fs")).expect("add");
    assert_eq!(server.name, "fs");
    assert_eq!(server.transport, "stdio");
    assert_eq!(server.command.as_deref(), Some("srv"));
    assert_eq!(server.args, vec!["--flag".to_string()]);
    assert_eq!(server.url, None);
    assert_eq!(server.trust, "");
    assert_eq!(server.side_effects, "");
    assert!(server.enabled);
    assert_eq!(config.servers.len(), 1);

    let error = add_to_config(&mut config, &stdio_args("fs")).expect_err("duplicate");
    assert!(error.contains("already configured"), "{error}");
    assert_eq!(config.servers.len(), 1, "a duplicate must not be appended");
}

#[test]
fn add_infers_the_transport_and_validates_its_requirements() {
    let mut config = blank_config();
    let server = add_to_config(
        &mut config,
        &AddArgs {
            name: Some("gh".to_string()),
            url: Some("https://example.com/mcp".to_string()),
            trust: Some(TrustLevel::Ask),
            side_effects: Some(SideEffects::Network),
            ..AddArgs::default()
        },
    )
    .expect("add");
    assert_eq!(server.transport, "http");
    assert_eq!(server.url.as_deref(), Some("https://example.com/mcp"));
    assert_eq!(server.command, None);
    assert_eq!(server.trust, "ask");
    assert_eq!(server.side_effects, "network");

    let http_without_url = add_to_config(
        &mut config,
        &AddArgs {
            name: Some("nourl".to_string()),
            transport: Some(TransportKind::Http),
            ..AddArgs::default()
        },
    )
    .expect_err("http without a url");
    assert!(
        http_without_url.contains("needs `--url"),
        "{http_without_url}"
    );

    let unnamed = add_to_config(
        &mut config,
        &AddArgs {
            transport: Some(TransportKind::Stdio),
            command: vec!["srv".to_string()],
            ..AddArgs::default()
        },
    )
    .expect_err("an unnamed server");
    assert!(unnamed.contains("server name"), "{unnamed}");

    let stdio_without_command = add_to_config(
        &mut config,
        &AddArgs {
            name: Some("bad".to_string()),
            ..AddArgs::default()
        },
    )
    .expect_err("stdio without a command");
    assert!(
        stdio_without_command.contains("needs a command"),
        "{stdio_without_command}"
    );

    let both = add_to_config(
        &mut config,
        &AddArgs {
            name: Some("both".to_string()),
            url: Some("https://example.com/mcp".to_string()),
            command: vec!["srv".to_string()],
            ..AddArgs::default()
        },
    )
    .expect_err("url and command");
    assert!(both.contains("mutually exclusive"), "{both}");

    assert_eq!(config.servers.len(), 1, "only the valid entry was written");
}

#[test]
fn add_carries_a_token_into_the_authorization_header() {
    let mut config = blank_config();
    let server = add_to_config(
        &mut config,
        &AddArgs {
            name: Some("wizard".to_string()),
            url: Some("https://example.com/mcp".to_string()),
            token: Some("s3cret".to_string()),
            ..AddArgs::default()
        },
    )
    .expect("add");
    assert_eq!(
        server.headers.get("Authorization").map(String::as_str),
        Some("Bearer s3cret")
    );

    // A header the user already wrote wins over the token.
    let mut explicit = blank_config();
    let server = add_to_config(
        &mut explicit,
        &AddArgs {
            name: Some("explicit".to_string()),
            url: Some("https://example.com/mcp".to_string()),
            token: Some("s3cret".to_string()),
            headers: vec![("authorization".to_string(), "Basic abc".to_string())],
            ..AddArgs::default()
        },
    )
    .expect("add");
    assert_eq!(server.headers.len(), 1);
    assert_eq!(
        server.headers.get("authorization").map(String::as_str),
        Some("Basic abc")
    );
}

#[test]
fn remove_and_enable_only_touch_an_existing_entry() {
    let mut config = blank_config();
    add_to_config(&mut config, &stdio_args("fs")).expect("add");

    set_enabled_in_config(&mut config, "fs", false).expect("disable");
    assert!(!config.servers[0].enabled);
    set_enabled_in_config(&mut config, "fs", false).expect("disable again is idempotent");
    assert!(!config.servers[0].enabled);
    set_enabled_in_config(&mut config, "fs", true).expect("enable");
    assert!(config.servers[0].enabled);

    let missing = set_enabled_in_config(&mut config, "ghost", true).expect_err("unknown server");
    assert!(missing.contains("no MCP server named `ghost`"), "{missing}");
    let missing = remove_from_config(&mut config, "ghost").expect_err("unknown server");
    assert!(missing.contains("no MCP server named `ghost`"), "{missing}");

    remove_from_config(&mut config, "fs").expect("remove");
    assert!(config.servers.is_empty());
    let missing = remove_from_config(&mut config, "fs").expect_err("removed twice");
    assert!(missing.contains("no MCP server named `fs`"), "{missing}");
}

#[test]
fn trust_edits_the_server_or_one_tool() {
    let mut config = blank_config();
    add_to_config(&mut config, &stdio_args("fs")).expect("add");

    set_trust_in_config(&mut config, "fs", "*", TrustLevel::Allow).expect("server trust");
    assert_eq!(config.servers[0].trust, "allow");
    assert!(config.servers[0].tools.is_empty());

    set_trust_in_config(&mut config, "fs", "write_file", TrustLevel::Block).expect("tool trust");
    assert_eq!(
        config.servers[0]
            .tools
            .get("write_file")
            .map(String::as_str),
        Some("block")
    );
    assert_eq!(config.servers[0].trust, "allow", "the server level stays");

    set_trust_in_config(&mut config, "fs", "write_file", TrustLevel::Block)
        .expect("the same level again is idempotent");
    assert_eq!(config.servers[0].tools.len(), 1);

    let missing =
        set_trust_in_config(&mut config, "ghost", "*", TrustLevel::Ask).expect_err("unknown");
    assert!(missing.contains("no MCP server named `ghost`"), "{missing}");
    let empty =
        set_trust_in_config(&mut config, "fs", "", TrustLevel::Ask).expect_err("empty tool");
    assert!(empty.contains("tool name"), "{empty}");

    assert_eq!(server_names(&config), vec!["fs".to_string()]);
}

/// A raw `config.yaml` document with unknown keys at every level: an
/// extension key inside `mcp:`, a hand-added key on each of the two
/// servers, and a section outside `mcp:` that must stay byte-identical.
const RAW_DOCUMENT: &str = "\
model: glm-4.7
mcp:
  enabled: true
  request_timeout_ms: 30000
  my_notes: hand-written note
  servers:
  - name: fs
    transport: stdio
    command: npx
    startup_grace_ms: 1500
  - name: gh
    transport: http
    url: https://example.com/mcp
    note: leave me alone
other_section:
  weight: 3
";

fn raw_document() -> serde_yaml::Value {
    serde_yaml::from_str(RAW_DOCUMENT).expect("the fixture must parse")
}

/// The typed config as the shell holds it in memory: the `mcp:` section,
/// deserialized (unknown keys are ignored, exactly like `ConfigModel`).
fn typed_from(document: &serde_yaml::Value) -> McpConfig {
    serde_yaml::from_value(
        document
            .get("mcp")
            .cloned()
            .expect("the fixture must have an `mcp` section"),
    )
    .expect("the fixture must hold an mcp config")
}

fn mcp_mapping(document: &serde_yaml::Value) -> &serde_yaml::Mapping {
    document
        .get("mcp")
        .and_then(serde_yaml::Value::as_mapping)
        .expect("`mcp` is a mapping")
}

fn root_mapping(document: &serde_yaml::Value) -> &serde_yaml::Mapping {
    document
        .as_mapping()
        .expect("the document root is a mapping")
}

fn mapping_keys(value: &serde_yaml::Mapping) -> Vec<String> {
    value
        .keys()
        .map(|key| key.as_str().unwrap_or_default().to_string())
        .collect()
}

fn server_names_in(document: &serde_yaml::Value) -> Vec<String> {
    mcp_mapping(document)
        .get("servers")
        .and_then(serde_yaml::Value::as_sequence)
        .expect("`servers` is a sequence")
        .iter()
        .map(|entry| {
            entry
                .get("name")
                .and_then(serde_yaml::Value::as_str)
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

fn server_in(document: &serde_yaml::Value, name: &str) -> serde_yaml::Value {
    mcp_mapping(document)
        .get("servers")
        .and_then(serde_yaml::Value::as_sequence)
        .expect("`servers` is a sequence")
        .iter()
        .find(|entry| entry.get("name").and_then(serde_yaml::Value::as_str) == Some(name))
        .unwrap_or_else(|| panic!("server `{name}` is missing from the document"))
        .clone()
}

fn field<'a>(entry: &'a serde_yaml::Value, key: &str) -> &'a serde_yaml::Value {
    entry
        .get(key)
        .unwrap_or_else(|| panic!("key `{key}` is missing"))
}

#[test]
fn disable_keeps_unknown_keys_and_key_order() {
    // `/mcp disable fs` must rewrite the file without touching a single key
    // the typed model does not own: `mcp.my_notes`, the hand-added
    // `startup_grace_ms` on `fs`, the `note` on the untouched server `gh`,
    // and everything outside `mcp:`.
    let mut document = raw_document();
    let mut config = typed_from(&document);
    set_enabled_in_config(&mut config, "fs", false).expect("disable");

    merge_into_document(&mut document, &config).expect("merge");

    assert_eq!(
        mcp_mapping(&document)
            .get("my_notes")
            .and_then(serde_yaml::Value::as_str),
        Some("hand-written note"),
        "an unknown key inside `mcp:` must survive"
    );
    assert_eq!(
        mcp_mapping(&document)
            .get("enabled")
            .and_then(serde_yaml::Value::as_bool),
        Some(true),
        "disabling one server must not flip the master switch"
    );
    assert_eq!(
        server_in(&document, "fs")
            .get("startup_grace_ms")
            .and_then(serde_yaml::Value::as_u64),
        Some(1500),
        "an unknown key inside an edited server entry must survive"
    );
    assert_eq!(
        server_in(&document, "fs")
            .get("enabled")
            .and_then(serde_yaml::Value::as_bool),
        Some(false),
        "the edit itself must land"
    );
    let gh = server_in(&document, "gh");
    assert_eq!(
        gh.get("note").and_then(serde_yaml::Value::as_str),
        Some("leave me alone"),
        "a server that was not edited keeps its unknown key"
    );
    assert_eq!(field(&gh, "url").as_str(), Some("https://example.com/mcp"));

    // Key order: untouched parts keep theirs, edited entries keep theirs
    // too (the typed keys that already existed are overwritten in place).
    assert_eq!(
        mapping_keys(root_mapping(&document)),
        vec!["model", "mcp", "other_section"]
    );
    assert_eq!(
        mapping_keys(mcp_mapping(&document)),
        vec!["enabled", "request_timeout_ms", "my_notes", "servers"]
    );
    let fs_keys = mapping_keys(
        server_in(&document, "fs")
            .as_mapping()
            .expect("a server entry is a mapping"),
    );
    assert_eq!(
        fs_keys[..4].to_vec(),
        vec!["name", "transport", "command", "startup_grace_ms"],
        "the existing keys keep their order in an edited entry; got {fs_keys:?}"
    );

    // The keys outside `mcp:` are byte-identical after re-serialization.
    let text = serde_yaml::to_string(&document).expect("serialize");
    assert!(
        text.contains("model: glm-4.7\n"),
        "the root document must survive; got:\n{text}"
    );
    assert!(
        text.contains("other_section:\n  weight: 3\n"),
        "keys outside `mcp:` must stay byte-identical; got:\n{text}"
    );

    // And the document still loads as a typed config with the change.
    let reloaded = typed_from(&document);
    assert!(!reloaded.servers[0].enabled);
    assert_eq!(reloaded.servers[1].name, "gh");
}

#[test]
fn trust_remove_and_add_round_trip_keeps_every_unknown_key() {
    let mut document = raw_document();
    let mut config = typed_from(&document);

    // `trust gh search allow`: a new key inside an entry that has unknown
    // keys of its own.
    set_trust_in_config(&mut config, "gh", "search", TrustLevel::Allow).expect("trust");
    merge_into_document(&mut document, &config).expect("merge");
    let gh = server_in(&document, "gh");
    assert_eq!(
        field(field(&gh, "tools"), "search").as_str(),
        Some("allow"),
        "the trust edit must land"
    );
    assert_eq!(
        gh.get("note").and_then(serde_yaml::Value::as_str),
        Some("leave me alone")
    );
    assert_eq!(
        server_in(&document, "fs")
            .get("startup_grace_ms")
            .and_then(serde_yaml::Value::as_u64),
        Some(1500)
    );
    assert_eq!(
        mcp_mapping(&document)
            .get("my_notes")
            .and_then(serde_yaml::Value::as_str),
        Some("hand-written note")
    );

    // `remove fs` + `add sqlite`: the removed entry is gone, the survivor
    // (unknown keys included) is intact, the new server is appended.
    remove_from_config(&mut config, "fs").expect("remove");
    add_to_config(&mut config, &stdio_args("sqlite")).expect("add");
    merge_into_document(&mut document, &config).expect("merge");

    assert_eq!(server_names_in(&document), vec!["gh", "sqlite"]);
    assert!(
        !serde_yaml::to_string(&document)
            .expect("serialize")
            .contains("startup_grace_ms"),
        "the removed server's unknown key must go with it"
    );
    let gh = server_in(&document, "gh");
    assert_eq!(
        gh.get("note").and_then(serde_yaml::Value::as_str),
        Some("leave me alone")
    );
    assert_eq!(
        field(field(&gh, "tools"), "search").as_str(),
        Some("allow"),
        "the earlier trust edit survives the later ones"
    );
    assert_eq!(
        field(&server_in(&document, "sqlite"), "command").as_str(),
        Some("srv"),
        "a newly added server is appended with its fields"
    );
    assert_eq!(
        mcp_mapping(&document)
            .get("my_notes")
            .and_then(serde_yaml::Value::as_str),
        Some("hand-written note"),
        "each edit must preserve the mcp-level extension key"
    );
    assert_eq!(
        mapping_keys(mcp_mapping(&document)),
        vec!["enabled", "request_timeout_ms", "my_notes", "servers"]
    );

    let reloaded = typed_from(&document);
    assert_eq!(reloaded.servers.len(), 2);
    assert_eq!(reloaded.servers[1].name, "sqlite");
}

#[test]
fn merge_updates_the_switches_and_appends_new_servers() {
    let mut document = raw_document();
    let mut config = typed_from(&document);
    config.enabled = false;
    config.request_timeout_ms = 1234;
    add_to_config(&mut config, &stdio_args("added")).expect("add");

    merge_into_document(&mut document, &config).expect("merge");

    assert_eq!(
        mcp_mapping(&document)
            .get("enabled")
            .and_then(serde_yaml::Value::as_bool),
        Some(false)
    );
    assert_eq!(
        mcp_mapping(&document)
            .get("request_timeout_ms")
            .and_then(serde_yaml::Value::as_u64),
        Some(1234)
    );
    assert_eq!(
        server_names_in(&document),
        vec!["fs", "gh", "added"],
        "existing order is kept and genuinely new entries are appended"
    );
}

#[test]
fn merge_creates_or_normalizes_the_mcp_section() {
    let mut config = blank_config();
    add_to_config(&mut config, &stdio_args("fs")).expect("add");

    // No `mcp:` key at all: it is appended, the rest of the file is kept.
    let mut document: serde_yaml::Value =
        serde_yaml::from_str("model: glm-4.7\nother: 1\n").expect("parse");
    merge_into_document(&mut document, &config).expect("merge");
    assert_eq!(server_names_in(&document), vec!["fs"]);
    assert_eq!(
        mapping_keys(root_mapping(&document)),
        vec!["model", "other", "mcp"],
        "an absent section is appended, existing keys keep their order"
    );

    // `mcp:` with no value parses as null and is normalized, not rejected.
    let mut document: serde_yaml::Value = serde_yaml::from_str("mcp:\n").expect("parse");
    merge_into_document(&mut document, &config).expect("merge");
    assert_eq!(server_names_in(&document), vec!["fs"]);
    assert_eq!(
        mcp_mapping(&document)
            .get("servers")
            .and_then(serde_yaml::Value::as_sequence)
            .map(Vec::len),
        Some(1)
    );
}

#[test]
fn the_shells_write_path_preserves_unknown_keys_on_disk() {
    // End-to-end over the exact call the shell makes: `update_raw` handing
    // the document to `merge_into_document`, then the file read back.
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, RAW_DOCUMENT).expect("write the fixture");

    let mut config = typed_from(&raw_document());
    set_enabled_in_config(&mut config, "gh", false).expect("disable");
    add_to_config(&mut config, &stdio_args("sqlite")).expect("add");

    aish_config::ConfigLoader::update_raw(&path, |document| {
        merge_into_document(document, &config).map_err(aish_core::AishError::Config)
    })
    .expect("write");

    let text = std::fs::read_to_string(&path).expect("read back");
    assert!(text.contains("my_notes: hand-written note"), "{text}");
    assert!(text.contains("startup_grace_ms: 1500"), "{text}");
    assert!(text.contains("note: leave me alone"), "{text}");
    assert!(text.contains("other_section:"), "{text}");
    assert!(text.contains("sqlite"), "{text}");

    // The typed config still loads, with the edit applied.
    let loaded = aish_config::ConfigLoader::load(Some(&path)).expect("reload");
    let names: Vec<String> = loaded
        .mcp
        .servers
        .iter()
        .map(|server| server.name.clone())
        .collect();
    assert_eq!(names, vec!["fs", "gh", "sqlite"]);
    assert!(!loaded.mcp.servers[1].enabled);
    assert_eq!(
        loaded.mcp.servers[0].max_output_bytes, None,
        "an unmodelled field keeps the file's value (absent here)"
    );
}

#[test]
fn merge_refuses_to_clobber_a_non_mapping_document() {
    let mut document: serde_yaml::Value = serde_yaml::from_str("- a\n- b\n").expect("parse");
    let error = merge_into_document(&mut document, &blank_config()).expect_err("not a mapping");
    assert!(error.contains("not a mapping"), "{error}");
    assert!(
        document.is_sequence(),
        "a rejected merge must leave the document alone"
    );

    let mut document: serde_yaml::Value = serde_yaml::from_str("mcp: [1, 2]\n").expect("parse");
    let error = merge_into_document(&mut document, &blank_config()).expect_err("bad mcp");
    assert!(error.contains("`mcp`"), "{error}");
}
