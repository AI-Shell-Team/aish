//! The one-shot executor must run commands with the user's `$SHELL`, and fall
//! back to bash when that variable is unset or blank.
//!
//! These are behavioral tests: a real command runs through a real PTY and
//! records what the interpreter did through the filesystem plus the exit
//! status. They do not depend on PTY output capture, which is best-effort.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aish_pty::{CancelToken, PtyExecutor};

static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

/// A scratch directory removed when the test guard drops.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::SeqCst);
        let name = format!("aish-executor-{tag}-{}-{seq}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Write an executable stand-in interpreter that records its argv.
fn write_recording_interpreter(dir: &Path) -> PathBuf {
    let path = dir.join("recording-shell");
    std::fs::write(
        &path,
        "#!/bin/sh\nprintf '%s|%s' \"$1\" \"$2\" > \"$AISH_TEST_ARGV\"\n",
    )
    .expect("write interpreter");
    let mut perms = std::fs::metadata(&path)
        .expect("stat interpreter")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).expect("chmod interpreter");
    path
}

/// Run `command` with `SHELL=shell` and `extra` environment, returning its
/// exit code. A hung PTY is cancelled instead of blocking the test binary.
fn run(command: &str, shell: &str, extra: &[(&str, &Path)]) -> i32 {
    let executor = PtyExecutor::new_silent(1 << 20);
    let mut env_vars: HashMap<String, String> = HashMap::new();
    env_vars.insert("SHELL".to_string(), shell.to_string());
    for (key, value) in extra {
        env_vars.insert((*key).to_string(), value.display().to_string());
    }
    let token = Arc::new(CancelToken::new());
    let finished = Arc::new(AtomicBool::new(false));
    // Detached watchdog: cancels the execution if the PTY never finishes.
    let _watchdog = {
        let token = Arc::clone(&token);
        let finished = Arc::clone(&finished);
        std::thread::spawn(move || {
            for _ in 0..100 {
                if finished.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            token.cancel();
        })
    };
    let result = executor
        .execute_blocking(command, env_vars, &token)
        .expect("execute");
    finished.store(true, Ordering::SeqCst);
    result.exit_code
}

fn read_file(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn dash() -> Option<&'static str> {
    ["/bin/dash", "/usr/bin/dash"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
}

#[test]
fn executor_runs_the_command_with_the_shell_named_by_shell_env() {
    let dir = ScratchDir::new("shell-env");
    let interpreter = write_recording_interpreter(dir.path());
    let recorded = dir.path().join("argv.txt");

    // A noexec /tmp cannot launch the stand-in interpreter; the direct probe
    // below would fail for that reason, not because of the executor.
    let probe = std::process::Command::new(&interpreter)
        .arg("probe")
        .arg("probe")
        .env("AISH_TEST_ARGV", dir.path().join("probe.txt"))
        .status();
    if probe.is_err() {
        return;
    }

    let exit_code = run(
        "echo from-test",
        interpreter.to_str().expect("utf-8 path"),
        &[("AISH_TEST_ARGV", recorded.as_path())],
    );

    assert_eq!(exit_code, 0, "recording interpreter should exit 0");
    assert_eq!(
        read_file(&recorded),
        "-c|echo from-test",
        "interpreter should receive `-c` and the command text"
    );
}

#[test]
fn executor_falls_back_to_bash_when_shell_is_unset_or_blank() {
    if !Path::new("/bin/bash").is_file() {
        // The documented fallback path does not exist on this machine.
        return;
    }
    let dir = ScratchDir::new("fallback");
    let out = dir.path().join("expanded.txt");
    // Bash-only brace expansion: a POSIX shell would keep the braces literal.
    let command = "printf '%s\\n' {alpha,beta} > \"$AISH_TEST_OUT\"";

    for shell in ["", "   "] {
        let _ = std::fs::remove_file(&out);
        let exit_code = run(command, shell, &[("AISH_TEST_OUT", out.as_path())]);
        assert_eq!(exit_code, 0, "blank SHELL={shell:?} run failed");
        assert_eq!(
            read_file(&out).trim_end(),
            "alpha\nbeta",
            "blank SHELL={shell:?} must fall back to bash"
        );
    }
}

#[test]
fn executor_honors_a_non_bash_shell_instead_of_always_using_bash() {
    let Some(shell) = dash() else {
        return;
    };
    let dir = ScratchDir::new("non-bash");
    let out = dir.path().join("expanded.txt");
    let command = "printf '%s\\n' {alpha,beta} > \"$AISH_TEST_OUT\"";

    let exit_code = run(command, shell, &[("AISH_TEST_OUT", out.as_path())]);

    assert_eq!(exit_code, 0);
    assert_eq!(
        read_file(&out).trim_end(),
        "{alpha,beta}",
        "dash must see the command literally, proving $SHELL was used"
    );
}

/// The tool description tells the model to wrap Bash-only syntax in
/// `bash -c '...'` when `$SHELL` is not bash. That advice has to be true of the
/// executor, otherwise the model follows a rule the runtime punishes.
#[test]
fn bash_only_syntax_needs_an_explicit_bash_wrapper_under_a_posix_shell() {
    if !Path::new("/bin/bash").is_file() {
        return;
    }
    let Some(shell) = dash() else {
        return;
    };
    let dir = ScratchDir::new("wrapper");
    let out = dir.path().join("wrapped.txt");

    let bare_code = run(
        "[[ 1 == 1 ]] && echo bare-ok > \"$AISH_TEST_OUT\"",
        shell,
        &[("AISH_TEST_OUT", out.as_path())],
    );
    assert_ne!(bare_code, 0, "dash must reject bare [[ ]]");
    assert!(
        read_file(&out).is_empty(),
        "bare form must not write output"
    );

    let wrapped_code = run(
        "/bin/bash -c '[[ 1 == 1 ]] && echo wrapped-ok > \"$AISH_TEST_OUT\"'",
        shell,
        &[("AISH_TEST_OUT", out.as_path())],
    );
    assert_eq!(
        wrapped_code, 0,
        "an explicit bash wrapper must work under dash"
    );
    assert_eq!(read_file(&out), "wrapped-ok\n");
}
