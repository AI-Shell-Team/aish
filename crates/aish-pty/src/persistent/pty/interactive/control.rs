//! Control-pipe and deferred-control-event handling for interactive commands.

use std::sync::atomic::Ordering;
use std::time::Instant;

use tracing::debug;

use crate::control::{decode_control_chunk, BackendControlEvent};

use super::super::super::ssh_output::strip_ansi_escapes;
use super::super::PersistentPty;
use super::DEFERRED_MAX_DELAY;

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_control_pipe(
    pty: &mut PersistentPty,
    output_buf: &[u8],
    deferred_control_events: &mut Vec<BackendControlEvent>,
    deferred_since: &mut Option<Instant>,
    result_exit_code: &mut i32,
    result_cwd: &mut String,
    write_buf: &mut Vec<u8>,
    draining: &mut bool,
    done: &mut bool,
) {
    let mut tmp = [0u8; 4096];
    match unsafe {
        libc::read(
            pty.control_fd,
            tmp.as_mut_ptr() as *mut libc::c_void,
            tmp.len(),
        )
    } {
        n if n > 0 => {
            debug!("control_fd read {} bytes", n);
            let events = decode_control_chunk(&mut pty.control_buffer, &tmp[..n as usize]);
            debug!("control_fd decoded {} events", events.len());
            for event in &events {
                debug!("control_fd event: {:?}", event);
                if let BackendControlEvent::ShellExiting { .. } = event {
                    // Bash is shutting down -- mark as not running so
                    // the caller can restart the PTY before the next
                    // command.
                    pty.running.store(false, Ordering::SeqCst);
                }
                if let BackendControlEvent::PromptReady { .. } = event {
                    let output_so_far = strip_ansi_escapes(&String::from_utf8_lossy(output_buf));
                    let over_budget =
                        deferred_since.is_some_and(|since| since.elapsed() >= DEFERRED_MAX_DELAY);
                    if !over_budget && crate::exit_code::polkit_auth_in_progress(&output_so_far) {
                        deferred_since.get_or_insert_with(std::time::Instant::now);
                        deferred_control_events.push(event.clone());
                        continue;
                    }
                }
                if let Some(r) = pty.command_state.handle_event(event) {
                    debug!(
                        "command_state.handle_event returned Some({:?}), entering drain phase",
                        r
                    );
                    *result_exit_code = crate::exit_code::infer_exit_code_from_output(
                        r.exit_code,
                        &strip_ansi_escapes(&String::from_utf8_lossy(output_buf)),
                    );
                    // Discard any stdin bytes captured in the same
                    // poll cycle.  Without this, a buffered newline
                    // could execute a stale line before the next
                    // command's Ctrl-U gets a chance to clear it.
                    write_buf.clear();
                    // Enter drain phase instead of exiting immediately.
                    // The control pipe may deliver PromptReady before
                    // all PTY output has been flushed to master_fd.
                    (*draining) = true;
                }
                if let BackendControlEvent::PromptReady { cwd, .. } = event {
                    *result_cwd = cwd.clone();
                }
            }
        }
        0 => {
            // Control pipe closed -- bash exited.
            pty.running.store(false, Ordering::SeqCst);
            (*done) = true;
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn flush_deferred_control_events(
    pty: &mut PersistentPty,
    output_buf: &[u8],
    deferred_control_events: &mut Vec<BackendControlEvent>,
    deferred_since: &mut Option<Instant>,
    result_exit_code: &mut i32,
    result_cwd: &mut String,
    write_buf: &mut Vec<u8>,
    draining: &mut bool,
) {
    if deferred_control_events.is_empty() {
        return;
    }
    let budget_exhausted =
        deferred_since.is_some_and(|since| since.elapsed() >= DEFERRED_MAX_DELAY);
    if budget_exhausted {
        debug!(
            "deferred events exceeded {:?}; flushing regardless of polkit heuristic",
            DEFERRED_MAX_DELAY
        );
    }
    let output_so_far = strip_ansi_escapes(&String::from_utf8_lossy(output_buf));
    let mut still_deferred = Vec::new();
    for event in deferred_control_events.drain(..) {
        if !budget_exhausted {
            if let BackendControlEvent::PromptReady { .. } = &event {
                if crate::exit_code::polkit_auth_in_progress(&output_so_far) {
                    still_deferred.push(event);
                    continue;
                }
            }
        }
        if let Some(r) = pty.command_state.handle_event(&event) {
            *result_exit_code =
                crate::exit_code::infer_exit_code_from_output(r.exit_code, &output_so_far);
            write_buf.clear();
            (*draining) = true;
        }
        if let BackendControlEvent::PromptReady { cwd, .. } = &event {
            *result_cwd = cwd.clone();
        }
    }
    *deferred_control_events = still_deferred;
    if deferred_control_events.is_empty() {
        *deferred_since = None;
    }
}
