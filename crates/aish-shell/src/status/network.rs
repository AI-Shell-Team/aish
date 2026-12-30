use aish_pty::PersistentPty;
use std::time::Duration;

pub fn collect_ip(pty: &mut PersistentPty) -> Option<String> {
    let result = pty.execute_command(
        "ip -4 addr show 2>/dev/null",
        Duration::from_secs(3),
        None,
        false,
    );
    let output = result.ok()?.0;
    super::parse_ip(&output)
}
