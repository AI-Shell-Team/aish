use super::daemon_loop::shell_exec_args;
use super::signal::strip_osc_5151;

#[test]
fn shell_exec_args_forward_selected_config_path() {
    let args = shell_exec_args("/usr/bin/aish", Some("/tmp/aish-config/custom.yaml")).unwrap();
    let args: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        vec![
            "/usr/bin/aish".to_string(),
            "--config".to_string(),
            "/tmp/aish-config/custom.yaml".to_string()
        ]
    );
}

#[test]
fn shell_exec_args_leave_default_config_selection_unchanged() {
    let args = shell_exec_args("/usr/bin/aish", None).unwrap();
    assert_eq!(args.len(), 1);
    assert_eq!(args[0].to_string_lossy(), "/usr/bin/aish");
}

#[test]
fn strip_osc_5151_no_sequence_returns_unchanged() {
    let data = b"hello world\n";
    assert_eq!(strip_osc_5151(data), data.to_vec());
}

#[test]
fn strip_osc_5151_empty_input() {
    assert_eq!(strip_osc_5151(b""), Vec::<u8>::new());
}

#[test]
fn strip_osc_5151_strips_bell_terminated() {
    let data = b"before\x1b]5151;switch:abc123\x07after";
    let result = strip_osc_5151(data);
    assert_eq!(result, b"beforeafter");
}

#[test]
fn strip_osc_5151_strips_st_terminated() {
    let data = b"before\x1b]5151;new\x1b\\after";
    let result = strip_osc_5151(data);
    assert_eq!(result, b"beforeafter");
}

#[test]
fn strip_osc_5151_strips_multiple_sequences() {
    let data = b"a\x1b]5151;switch:x\x07b\x1b]5151;new\x07c";
    let result = strip_osc_5151(data);
    assert_eq!(result, b"abc");
}

#[test]
fn strip_osc_5151_preserves_other_osc_sequences() {
    // OSC 0 (set title) should NOT be stripped.
    let data = b"\x1b]0;my title\x07";
    let result = strip_osc_5151(data);
    assert_eq!(result, data.to_vec());
}

#[test]
fn strip_osc_5151_incomplete_keeps_remaining() {
    // OSC prefix without terminator — bytes kept verbatim (chunk boundary).
    let data = b"text\x1b]5151;swi";
    let result = strip_osc_5151(data);
    assert_eq!(result, data.to_vec());
}

#[test]
fn strip_osc_5151_standalone_sequence() {
    let data = b"\x1b]5151;switch:deadbeef\x07";
    let result = strip_osc_5151(data);
    assert_eq!(result, b"");
}

#[test]
fn strip_osc_5151_real_world_switch_command() {
    // Exactly what emit_osc produces in aish-shell/src/app.rs.
    let data = format!("prompt$ \x1b]5151;switch:{}\x07", "abc12345").into_bytes();
    let result = strip_osc_5151(&data);
    assert_eq!(result, b"prompt$ ");
}
