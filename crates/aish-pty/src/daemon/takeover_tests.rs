use std::os::fd::RawFd;
use std::time::Duration;

use crate::daemon_protocol::{
    ClientRole, Frame, RoleNotify, TakeoverConfirm, TakeoverRequest, TYPE_CLAIM_INPUT,
    TYPE_RELEASE_INPUT, TYPE_ROLE_NOTIFY, TYPE_TAKEOVER_CONFIRM, TYPE_TAKEOVER_REQUEST,
};

const FD_A: RawFd = 10;
const FD_B: RawFd = 11;

use super::role::{
    ClaimDecision, ClientRoleState, ConfirmDecision, DisconnectDecision, RoleArbiter,
};

#[test]
fn first_live_client_becomes_controller() {
    let mut a = RoleArbiter::new();
    assert!(a.on_client_live(FD_A));
    assert_eq!(a.role_of(FD_A), ClientRoleState::Controller);
}

#[test]
fn second_live_client_becomes_observer() {
    let mut a = RoleArbiter::new();
    assert!(a.on_client_live(FD_A));
    assert!(!a.on_client_live(FD_B));
    assert_eq!(a.role_of(FD_B), ClientRoleState::Observer);
}

#[test]
fn claim_with_live_controller_is_forwarded() {
    let mut a = RoleArbiter::new();
    a.on_client_live(FD_A);
    a.on_client_live(FD_B);
    match a.handle_claim(FD_B) {
        ClaimDecision::Forwarded { request_id } => {
            // Confirm from the controller approves the transfer.
            match a.handle_confirm(FD_A, &request_id, true) {
                ConfirmDecision::Approved { requester } => {
                    assert_eq!(requester, FD_B);
                    assert_eq!(a.role_of(FD_B), ClientRoleState::Controller);
                    assert_eq!(a.role_of(FD_A), ClientRoleState::Observer);
                }
                other => panic!("expected approved, got {other:?}"),
            }
        }
        other => panic!("expected forwarded, got {other:?}"),
    }
}

#[test]
fn claim_denied_keeps_roles() {
    let mut a = RoleArbiter::new();
    a.on_client_live(FD_A);
    a.on_client_live(FD_B);
    let ClaimDecision::Forwarded { request_id } = a.handle_claim(FD_B) else {
        panic!("expected forwarded");
    };
    assert_eq!(
        a.handle_confirm(FD_A, &request_id, false),
        ConfirmDecision::Denied { requester: FD_B }
    );
    assert_eq!(a.role_of(FD_A), ClientRoleState::Controller);
    assert_eq!(a.role_of(FD_B), ClientRoleState::Observer);
}

#[test]
fn controller_claim_is_ignored() {
    let mut a = RoleArbiter::new();
    a.on_client_live(FD_A);
    assert_eq!(a.handle_claim(FD_A), ClaimDecision::Ignore);
}

#[test]
fn controller_disconnect_marks_stale_and_next_claim_takes_over() {
    let mut a = RoleArbiter::new();
    a.on_client_live(FD_A);
    a.on_client_live(FD_B);
    assert_eq!(a.on_disconnect(FD_A), DisconnectDecision::ControllerStale);
    // Stale slot blocks auto-promotion for a new client.
    const FD_C: RawFd = 12;
    assert!(!a.on_client_live(FD_C));
    // An explicit claim transfers immediately: the stale slot is
    // consumed (Granted, no takeover handshake needed).
    assert_eq!(a.handle_claim(FD_C), ClaimDecision::Granted);
    assert_eq!(a.role_of(FD_C), ClientRoleState::Controller);
    // The stale slot is demoted so it no longer blocks anything.
    assert_eq!(a.role_of(FD_A), ClientRoleState::Observer);
}

#[test]
fn stale_controller_marker_survives_fd_reuse_until_claimed() {
    let mut a = RoleArbiter::new();
    a.on_client_live(FD_A);
    a.on_client_live(FD_B);
    assert_eq!(a.on_disconnect(FD_A), DisconnectDecision::ControllerStale);
    assert!(a.has_stale());

    // The next accepted connection can reuse the disconnected controller's
    // fd number; it must still start as an observer and leave the stale
    // marker intact until it explicitly claims input.
    assert!(!a.on_client_live(FD_A));
    assert_eq!(a.role_of(FD_A), ClientRoleState::Observer);
    assert!(
        a.has_stale(),
        "fd reuse must not clear the stale-controller marker"
    );

    assert_eq!(a.handle_claim(FD_A), ClaimDecision::Granted);
    assert_eq!(a.role_of(FD_A), ClientRoleState::Controller);
    assert!(!a.has_stale());
}

#[test]
fn observer_disconnect_cleans_up() {
    let mut a = RoleArbiter::new();
    a.on_client_live(FD_A);
    a.on_client_live(FD_B);
    assert_eq!(a.on_disconnect(FD_B), DisconnectDecision::None);
    assert_eq!(a.role_of(FD_A), ClientRoleState::Controller);
}

#[test]
fn pending_requester_disconnect_drops_request() {
    let mut a = RoleArbiter::new();
    a.on_client_live(FD_A);
    a.on_client_live(FD_B);
    let _ = a.handle_claim(FD_B);
    assert_eq!(a.on_disconnect(FD_B), DisconnectDecision::DropPending);
    // The dropped request can no longer be confirmed.
    assert_eq!(
        a.handle_confirm(FD_A, "takeover-1", true),
        ConfirmDecision::Ignore
    );
}

#[test]
fn pending_request_expires_after_timeout() {
    let mut a = RoleArbiter::new();
    a.on_client_live(FD_A);
    a.on_client_live(FD_B);
    let _ = a.handle_claim(FD_B);
    let before = std::time::Instant::now();
    assert_eq!(a.pending_expired(before), None);
    let after = std::time::Instant::now() + Duration::from_secs(11);
    assert_eq!(a.pending_expired(after), Some(FD_B));
    // After expiry the confirm no longer matches.
    assert_eq!(
        a.handle_confirm(FD_A, "takeover-1", true),
        ConfirmDecision::Ignore
    );
}

#[test]
fn release_input_demotes_controller() {
    let mut a = RoleArbiter::new();
    a.on_client_live(FD_A);
    assert!(a.handle_release(FD_A));
    assert_eq!(a.role_of(FD_A), ClientRoleState::Observer);
    // Next client can now claim/auto-promote.
    assert!(a.on_client_live(FD_B));
}

#[test]
fn takeover_confirm_frame_roundtrip() {
    let confirm = TakeoverConfirm {
        request_id: "takeover-7".to_string(),
        approved: true,
    };
    let frame = Frame::takeover_confirm(&confirm);
    assert_eq!(frame.frame_type, TYPE_TAKEOVER_CONFIRM);
    assert_eq!(frame.as_takeover_confirm().unwrap(), confirm);
}

#[test]
fn role_notify_frame_roundtrip() {
    let notify = RoleNotify {
        role: ClientRole::Observer,
        message: "takeover denied".to_string(),
    };
    let frame = Frame::role_notify(&notify);
    assert_eq!(frame.frame_type, TYPE_ROLE_NOTIFY);
    assert_eq!(frame.as_role_notify().unwrap(), notify);
}

#[test]
fn takeover_request_frame_roundtrip() {
    let req = TakeoverRequest {
        request_id: "takeover-1".to_string(),
        client_description: "new client".to_string(),
    };
    let frame = Frame::takeover_request(&req);
    assert_eq!(frame.frame_type, TYPE_TAKEOVER_REQUEST);
    assert_eq!(frame.as_takeover_request().unwrap(), req);
}

#[test]
fn claim_and_release_frames_are_empty() {
    let claim = Frame::claim_input();
    assert_eq!(claim.frame_type, TYPE_CLAIM_INPUT);
    assert!(claim.payload.is_empty());
    let release = Frame::release_input();
    assert_eq!(release.frame_type, TYPE_RELEASE_INPUT);
    assert!(release.payload.is_empty());
}
